//! GP102 (GTX 1080 Ti / Tesla P40) and GP104 (Tesla P4) GPU Boost 3.0 EMA-damped power-cap
//! governor, PMGR INA3221 20 ms telemetry RPC builders, policy resolvers, and atomic telemetry
//! table (`gp10x_boost3_governor`).
//!
//! Standalone `no_std` core module decoupled from the `gp107_clock_*` VF ladder so the
//! power-cap governor and PMGR 20 ms telemetry framing can land and be verified independently
//! before runtime wiring (see `docs/STOCK_DIVERGENCES.md`).
//!
//! Evidence classes:
//! - Open source:
//!   - Linux v6.8 / v7.3 Nouveau (MIT): `nvkm/subdev/bios/{extdev,i2c,iccsense}.c`
//!     (DCB 4.1 I2C port mapping, EXTDEV v4.0 INA3221 `0x4e`, ICCSENSE v2.0)
//! - Stock 580.178.04 GP102 (`10de:1b06`, VBIOS `86.02.39.00.90`) PMU RPC wire formats verified
//!   against the `reports/original-mmiotrace-gp102-mclk-p0/mmiotrace.txt` capture; host-side 40 Hz
//!   EMA regulation and `samplingPeriodms = 20` are explicit stock divergences (`SD-3973`):
//!   - `CLK_LOAD` (`unit 0x0d fn 0x0a`) `sub=4, a1=0x4` (FLL LUT load, L800878)
//!   - `PERF` `VFE_EQU_MONITOR_SET` (`unit 0x13 fn 0x0d`, 0x214B, L808915-L809173)
//!   - `PERF` `VFE_EQU_MONITOR_GET` (`unit 0x13 fn 0x0e`, 0x54B, L809356-L809692;
//!     slot 0 returns `0x00104ece` = 1,068,750 uV for `VoltRail[0].rel_vfe` = eq 0)
//!   - `PMGR_2A` / `PMGR_27` / `PMGR_28` (L753760-L761790): INA3221 at port 2, 7-bit addr `0x40`,
//!     3 channels at `0x0500` UFXP8.8 = 5.0 mOhm each
//! - Live Tesla P40 (`10de:1b38`) verification under Stage B v3.6.1 (25 ms tick, 20 ms PMGR
//!   sampling, 15/16 EMA damping): 0/53 and 0/51 loaded samples > 250 W (peak 243/248 W,
//!   avg 189/194 W vs stock 189 W, core >= 1468 MHz, 70.5/69.3 tok/s, 8/8 matching answers).

use super::chip_arch::BootId;
use super::hbm_clock::{find_byte, parse_dec_u32 as parse_dec_u32_strict, rfind_byte};
use super::thermal_power::{DIE_TEMP_MAX_C, DIE_TEMP_MIN_C};
use crate::le;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use nv_rs_abi::NvStatus;

/// PCI `(device << 16) | vendor` ID for GTX 1080 Ti (`10de:1b06`).
pub const PCI_ID_GTX_1080_TI: u32 = 0x1b06_10de;
/// PCI `(device << 16) | vendor` ID for Tesla P40 (`10de:1b38`).
pub const PCI_ID_TESLA_P40: u32 = 0x1b38_10de;
/// PCI `(device << 16) | vendor` ID for Tesla P4 (`10de:1bb3`, GP104).
pub const PCI_ID_TESLA_P4: u32 = 0x1bb3_10de;

pub const UNIT_CLK: u8 = 0x0d;
pub const FUNC_CLK_LOAD: u8 = 0x0a;
pub const CLK_LOAD_RPC_BYTES: usize = 0x20;

pub const UNIT_PERF: u8 = 0x13;
pub const FUNC_VFE_MONITOR_SET: u8 = 0x0d;
pub const FUNC_VFE_MONITOR_GET: u8 = 0x0e;
pub const VFE_MONITOR_SET_BYTES: usize = 0x214;
pub const VFE_MONITOR_GET_BYTES: usize = 0x54;
const VFE_OUTPUT_TYPE_VOLT_UV: u8 = 0x02;

/// GP102 PMU `PMGR` (`unit 0x18`) BOARDOBJGRP constants for INA3221 power telemetry.
/// Observed verbatim in stock 580.178.04 mmiotrace (L754551, L759629, L761790,
/// L871022, L1053701, L1108993). Required on GP102 because `NV_PMGR_I2C2_PRIV_LEVEL_MASK`
/// (`0x0000d7a8 = 0xcf`) restricts I2C port 2 writes to the signed LS PMU falcon.
pub const UNIT_PMGR: u8 = 0x18;
pub const FUNC_PMGR_LOAD: u8 = 0x02;
pub const FUNC_PMGR_UNLOAD: u8 = 0x03;
pub const PMGR_RPC_BYTES: usize = 0x14;

pub const PMGR_CLASS_I2C_DEVICE: u8 = 0x2a;
pub const PMGR_I2C_DEVICE_OFFSET: u32 = 0x01_b6e0;
pub const PMGR_I2C_DEVICE_BYTES: usize = 0x0610;
pub const PMGR_I2C_DEVICE_SCRATCH: usize = 0x10;

pub const PMGR_CLASS_PWR_DEVICE: u8 = 0x27;
pub const PMGR_PWR_DEVICE_OFFSET: u32 = 0x01_32b0;
pub const PMGR_PWR_DEVICE_BYTES: usize = 0x7e20;
pub const PMGR_PWR_DEVICE_SCRATCH: usize = 0x03f0;

pub const PMGR_CLASS_PWR_CHANNEL: u8 = 0x28;
pub const PMGR_PWR_CHANNEL_OFFSET: u32 = 0x02_03b0;
pub const PMGR_PWR_CHANNEL_BYTES: usize = 0x3240;
pub const PMGR_PWR_CHANNEL_SCRATCH: usize = 0x0150;

pub const PMGR_PWR_CHANNEL_STATUS_OFFSET: u32 = 0x03_8690;
pub const PMGR_PWR_CHANNEL_STATUS_BYTES: usize = 0x0e20;
pub const PMGR_PWR_CHANNEL_STATUS_SCRATCH: usize = 0x60;

/// Hard ceiling matching stock `VoltRail[0].rel_vfe` (VBIOS `eq[0]` upper clamp,
/// observed in mmiotrace L809692 as `0x00104ece` = 1,068,750 uV).
pub const MAX_BOOST3_VOLTAGE_UV: u32 = 1_068_750;
/// Highest allowed user voltage ceiling in whole millivolts (`<= MAX_BOOST3_VOLTAGE_UV`).
pub const MAX_BOOST3_VOLTAGE_MV: u32 = MAX_BOOST3_VOLTAGE_UV / 1000;
pub const MIN_BOOST3_VREL_UV: u32 = 900_000;
/// Hard ceiling matching stock `nvidia-smi` Max Clocks (1987 MHz SM = 3974 MHz GPC2CLK).
pub const MAX_BOOST3_GPC2_MHZ: u16 = 3_974;
pub const MIN_SUBRATED_GPC2_MHZ: u16 = 1_013;
pub const MAX_FACTORY_DELTA_KHZ: i32 = 200_000;

pub const MIN_POWER_LIMIT_MW: u32 = 125_000;
pub const MAX_RATED_POWER_MW: u32 = 250_000;
pub const MAX_POWER_LIMIT_MW: u32 = 350_000;
/// Tesla P4 (`10de:1bb3`, VBIOS `86.04.55.00.01`, Power Policy v3.0 `tgpPolicyIdx = 2`)
/// power-limit envelope (`60 W` min, `75 W` rated/max), fixed 3.3 V PCIe slot estimate (`ch[4]`),
/// and VBIOS max Boost 3.0 GPC2CLK (`1531 MHz` SM).
pub const GP104_TESLA_P4_MIN_POWER_LIMIT_MW: u32 = 60_000;
pub const GP104_TESLA_P4_RATED_POWER_MW: u32 = 75_000;
pub const GP104_TESLA_P4_MAX_POWER_LIMIT_MW: u32 = 75_000;
pub const GP104_TESLA_P4_FIXED_PEX3V3_MW: u32 = 3_000;
pub const GP104_TESLA_P4_MAX_BOOST3_GPC2_MHZ: u16 = 3_062;
/// Tesla P4 (`10de:1bb3`, VBIOS `86.04.55.00.01`) additive INA3221 sensor coordinates:
/// `DCB+0x12 dev[0] = 4e 80 00 00` selects `DCB+0x04` primary I2C port `2` (`i2c_ports[2] =
/// 0x300003e2`) at 7-bit addr `0x40`, and `PWR_TOPO v2.0 ch[0]` (`TOTAL_GPU`, `pol[2]` 60..75 W)
/// sums only INA3221 CH0 (`ch[3]` `INPUT_PEX12V`, 5 mOhm) plus fixed `3,000 mW` 3.3 V (`ch[4]`).
/// INA3221 CH1 (`INPUT_NVVDD`) and CH2 (`INPUT_FBVDDQ`) are downstream sub-rails inside CH0
/// (`ch[7] = ch[3] - ch[1] - ch[2]`) and must remain disabled (`0`) here so
/// [`parse_pmgr_channel_status_mw`] never double-counts board power.
pub const GP104_TESLA_P4_INA3221: Ina3221Config = Ina3221Config {
    port: 2,
    addr_7bit: 0x40,
    shunt_mohm: [5, 0, 0],
};
pub const DEFAULT_THERMAL_TARGET_C: u32 = 84;
pub const MIN_THERMAL_TARGET_C: u32 = 65;
/// Lowest allowed user-specified thermal target override (`gp10x_thermal_target_c`).
pub const MIN_USER_THERMAL_TARGET_C: u32 = 60;

/// Governor tick cadence while Boost 3.0 is active (25 ms / 40 Hz; stock divergence SD-3973).
pub const BOOST3_TICK_INTERVAL_NS: u64 = 25_000_000;
/// Holdoff ticks (1.2 s at 25 ms/tick) after an over-cap trim before stepping clocks back up.
const BOOST3_CAP_HOLDOFF_TICKS: u8 = 48;
/// Soft-brake holdoff ticks (800 ms at 25 ms/tick) when proactively trimming near the power limit.
const BOOST3_SOFT_HOLDOFF_TICKS: u8 = 32;
/// Deadband holdoff ticks (300 ms at 25 ms/tick) when hovering within the board's deadband margin.
const BOOST3_DEADBAND_HOLDOFF_TICKS: u8 = 12;
/// Periodic PMU VFE `V_rel(T)` + VF curve refresh interval.
pub const BOOST3_CURVE_REFRESH_NS: u64 = 1_000_000_000;
/// Consecutive telemetry/RPC failures before latching at rated for the rest of the context.
pub const BOOST3_MAX_CONSECUTIVE_FAILURES: u32 = 3;
/// Total telemetry/RPC failures in a single context before latching at rated until context close.
pub const BOOST3_MAX_SESSION_FAILURES: u32 = 5;
/// Consecutive valid samples required to resume boosting after a transient failure.
pub const BOOST3_RECOVERY_GOOD_SAMPLES: u32 = 2;
/// Consecutive ticks held at ladder floor (index 0) while power still exceeds the enforced
/// power limit before reporting that the limit cannot be met at the rated operating point.
pub const BOOST3_FLOOR_LIMIT_UNMET_TICKS: u32 = 5;

/// Resolve the enforced GP102 Boost 3.0 power limit in milliwatts.
///
/// `stored_user_limit_mw == 0` means no user `-pl` override has been stored (returns VBIOS rated).
/// Values outside `[min_power_mw, max_power_mw]` are rejected (`Err`) so callers can log and
/// fall back to VBIOS rated. Valid values are enforced as stored (may exceed rated up to max).
pub const fn resolve_power_limit_mw(
    min_power_mw: u32,
    rated_power_mw: u32,
    max_power_mw: u32,
    stored_user_limit_mw: u32,
) -> Result<u32, u32> {
    if stored_user_limit_mw == 0 {
        return Ok(rated_power_mw);
    }
    if stored_user_limit_mw < min_power_mw || stored_user_limit_mw > max_power_mw {
        return Err(stored_user_limit_mw);
    }
    Ok(stored_user_limit_mw)
}

/// Validation failure reason for `gp10x_thermal_target_c`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum ThermalTargetError {
    BelowFloor = 1,
    AboveVbios = 2,
}

/// Resolve an optional user thermal target override (`gp10x_thermal_target_c`) against the
/// VBIOS thermal target.
///
/// - `0`: default off (returns `vbios_target_c`, identical to stock behavior).
/// - `MIN_USER_THERMAL_TARGET_C..=vbios_target_c` (`60..=vbios_target_c`): accepted.
/// - `< MIN_USER_THERMAL_TARGET_C` or `> vbios_target_c`: rejected so the caller logs a
///   clear warning and falls back to `vbios_target_c`.
pub const fn resolve_thermal_target_c(
    vbios_target_c: u32,
    requested_c: u32,
) -> Result<u32, ThermalTargetError> {
    if requested_c == 0 {
        return Ok(vbios_target_c);
    }
    if requested_c < MIN_USER_THERMAL_TARGET_C {
        return Err(ThermalTargetError::BelowFloor);
    }
    if requested_c > vbios_target_c {
        return Err(ThermalTargetError::AboveVbios);
    }
    Ok(requested_c)
}

/// Validation failure reason for `gp10x_boost3_max_mv`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum VoltageCapError {
    BelowRated = 1,
    AboveStock = 2,
}

/// Resolve an optional user voltage ceiling (`gp10x_boost3_max_mv`) against the live VFE
/// voltage ceiling (`vrel_uv`) and the rated operating point voltage (`rated_uv`).
///
/// - `0`: default off (returns `min(vrel_uv, MAX_BOOST3_VOLTAGE_UV)`, identical to stock).
/// - `< rated_uv`: rejected (`BelowRated`, never below the rated point).
/// - `> MAX_BOOST3_VOLTAGE_UV`: rejected (`AboveStock`, only ever lower than stock).
/// - Valid: returns `min(vrel_uv, MAX_BOOST3_VOLTAGE_UV, requested_mv * 1000)`.
pub const fn resolve_voltage_cap_uv(
    vrel_uv: u32,
    rated_uv: u32,
    requested_mv: u32,
) -> Result<u32, VoltageCapError> {
    let stock_uv = if vrel_uv < MAX_BOOST3_VOLTAGE_UV {
        vrel_uv
    } else {
        MAX_BOOST3_VOLTAGE_UV
    };
    if requested_mv == 0 {
        return Ok(stock_uv);
    }
    let Some(req_uv) = requested_mv.checked_mul(1000) else {
        return Err(VoltageCapError::AboveStock);
    };
    if req_uv > MAX_BOOST3_VOLTAGE_UV {
        return Err(VoltageCapError::AboveStock);
    }
    if req_uv < rated_uv {
        return Err(VoltageCapError::BelowRated);
    }
    if req_uv < stock_uv {
        Ok(req_uv)
    } else {
        Ok(stock_uv)
    }
}

/// Strict resolution outcome for a `<BDF>=<decimal_u32>,...` GP10x override map.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BdfU32Resolution<'a> {
    Value { value: u32, from_map: bool },
    InvalidMapValue(&'a [u8]),
}

impl<'a> BdfU32Resolution<'a> {
    /// What to warn about, given the first malformed entry of the map: the text, and
    /// whether this GPU falls back to the stock default because of it. Only an invalid
    /// value for this GPU falls back; a malformed entry elsewhere is skipped and the
    /// resolved value still applies.
    pub fn warning(self, bad_entry: Option<&'a [u8]>) -> Option<(&'a [u8], bool)> {
        match self {
            Self::InvalidMapValue(bad_value) => Some((bad_value, true)),
            Self::Value { .. } => bad_entry.map(|bad| (bad, false)),
        }
    }
}

fn parse_hex_u16_strict(s: &[u8]) -> Option<u16> {
    if s.is_empty() || s.len() > 4 {
        return None;
    }
    let mut val = 0u16;
    for &b in s {
        let d = match b {
            b'0'..=b'9' => u16::from(b - b'0'),
            b'a'..=b'f' => u16::from(b - b'a' + 10),
            b'A'..=b'F' => u16::from(b - b'A' + 10),
            _ => return None,
        };
        val = (val << 4) | d;
    }
    Some(val)
}

fn parse_bdf_prefix_strict(bdf: &[u8]) -> Option<(Option<u16>, u8, u8, u8)> {
    let dot_pos = rfind_byte(bdf, b'.')?;
    let func = parse_hex_u16_strict(&bdf[dot_pos + 1..]).and_then(|v| u8::try_from(v).ok())?;
    if func > 7 {
        return None;
    }
    let dev_part = &bdf[..dot_pos];
    let c1 = find_byte(dev_part, b':')?;
    let after_c1 = &dev_part[c1 + 1..];
    let (dom_opt, b_bytes, d_bytes) = match find_byte(after_c1, b':') {
        Some(c2) => {
            let d_tail = &after_c1[c2 + 1..];
            if find_byte(d_tail, b':').is_some() {
                return None;
            }
            let dom = parse_hex_u16_strict(&dev_part[..c1])?;
            (Some(dom), &after_c1[..c2], d_tail)
        }
        None => (None, &dev_part[..c1], after_c1),
    };
    let bus = parse_hex_u16_strict(b_bytes).and_then(|v| u8::try_from(v).ok())?;
    let dev = parse_hex_u16_strict(d_bytes).and_then(|v| u8::try_from(v).ok())?;
    if dev > 31 {
        return None;
    }
    Some((dom_opt, bus, dev, func))
}

/// Strictly resolve a comma-separated per-PCI-BDF `u32` override map over a global parameter.
///
/// Last matching BDF entry wins. If a matching entry has a non-numeric value, returns
/// `BdfU32Resolution::InvalidMapValue` so the caller fails closed to default instead of falling
/// through to the global override. Also returns the first malformed map entry (if any).
#[inline(never)]
pub fn resolve_bdf_u32_param<'a>(
    global_raw: u32,
    map_spec: &'a [u8],
    domain: u16,
    bus: u8,
    dev: u8,
    func: u8,
) -> (BdfU32Resolution<'a>, Option<&'a [u8]>) {
    let mut matched: Option<BdfU32Resolution<'a>> = None;
    let mut bad_entry: Option<&'a [u8]> = None;
    let mut rest = map_spec;
    while !rest.is_empty() {
        let (seg_raw, next) = match find_byte(rest, b',') {
            Some(pos) => (&rest[..pos], &rest[pos + 1..]),
            None => (rest, &[][..]),
        };
        rest = next;
        let seg = seg_raw.trim_ascii();
        if seg.is_empty() {
            continue;
        }
        let Some(eq_pos) = find_byte(seg, b'=') else {
            if bad_entry.is_none() {
                bad_entry = Some(seg);
            }
            continue;
        };
        let bdf = &seg[..eq_pos].trim_ascii();
        let rhs = &seg[eq_pos + 1..].trim_ascii();
        let Some((dom_opt, b, d, f)) = parse_bdf_prefix_strict(bdf) else {
            if bad_entry.is_none() {
                bad_entry = Some(seg);
            }
            continue;
        };
        let value = parse_dec_u32_strict(rhs);
        if value.is_none() && bad_entry.is_none() {
            bad_entry = Some(seg);
        }
        if dom_opt.is_none_or(|dom| dom == domain) && b == bus && d == dev && f == func {
            matched = Some(match value {
                Some(value) => BdfU32Resolution::Value {
                    value,
                    from_map: true,
                },
                None => BdfU32Resolution::InvalidMapValue(rhs),
            });
        }
    }
    (
        matched.unwrap_or(BdfU32Resolution::Value {
            value: global_raw,
            from_map: false,
        }),
        bad_entry,
    )
}

pub const MAX_LADDER_POINTS: usize = 80;

pub const fn effective_floor_idx(
    rated_idx: usize,
    rated_power_mw: u32,
    eff_power_limit_mw: u32,
    vbios_thermal_target_c: u32,
    eff_thermal_target_c: u32,
) -> usize {
    if eff_power_limit_mw < rated_power_mw || eff_thermal_target_c < vbios_thermal_target_c {
        0
    } else {
        rated_idx
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Boost3Mode {
    Off,
    Enable,
}

impl Boost3Mode {
    pub const fn from_param(value: u32) -> Self {
        if value == 1 {
            Self::Enable
        } else {
            Self::Off
        }
    }
}

/// Test-only fault injection selector (`gp10x_boost3_inject_fault` module param).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Boost3InjectFault {
    Off = 0,
    PowerRpcOnce = 1,
    PowerRpcRepeat = 2,
    PowerImplausible = 3,
    TransitionNotSupportedOnce = 4,
    PowerRpcAndTransitionNotSupportedOnce = 5,
}

impl Boost3InjectFault {
    pub const fn from_param(value: u32) -> Self {
        match value {
            1 => Self::PowerRpcOnce,
            2 => Self::PowerRpcRepeat,
            3 => Self::PowerImplausible,
            4 => Self::TransitionNotSupportedOnce,
            5 => Self::PowerRpcAndTransitionNotSupportedOnce,
            _ => Self::Off,
        }
    }
}

pub const MAX_GP10X_TELEMETRY_GPUS: usize = 32;

/// How long a cached board-power sample stays current. The governor publishes one every
/// tick, at least once per `BOOST3_CURVE_REFRESH_NS` while idle; three missed periods mean
/// sampling has stopped (latch, dead transport, parked runtime) and the value is history.
pub const POWER_SAMPLE_MAX_AGE_NS: u64 = 3 * BOOST3_CURVE_REFRESH_NS;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Gp10xTelemetrySnapshot {
    pub power_mw: u32,
    pub volt_uv: u32,
    pub boost3_active: bool,
    pub vid_period: u32,
    pub vid_base_uv: u32,
    pub vid_scale_uv: u32,
}

struct Gp10xTelemetrySlot {
    gpu_id: AtomicU32,
    /// Even while slot ownership is stable, odd while `clear` is resetting fields.
    slot_gen: AtomicU32,
    /// Even while the power word is stable, odd while `commit_power` is between its stores.
    power_seq: AtomicU32,
    power_mw: AtomicU32,
    power_ns: AtomicU64,
    volt_uv: AtomicU32,
    boost3_active: AtomicBool,
    /// Even while VID calibration is stable, odd while `publish_vid_calibration` updates fields.
    vid_seq: AtomicU32,
    vid_period: AtomicU32,
    vid_base_uv: AtomicU32,
    vid_scale_uv: AtomicU32,
}

impl Gp10xTelemetrySlot {
    const fn empty() -> Self {
        Self {
            gpu_id: AtomicU32::new(u32::MAX),
            slot_gen: AtomicU32::new(0),
            power_seq: AtomicU32::new(0),
            power_mw: AtomicU32::new(0),
            power_ns: AtomicU64::new(0),
            volt_uv: AtomicU32::new(0),
            boost3_active: AtomicBool::new(false),
            vid_seq: AtomicU32::new(0),
            vid_period: AtomicU32::new(0),
            vid_base_uv: AtomicU32::new(0),
            vid_scale_uv: AtomicU32::new(0),
        }
    }
}

struct TelemetryWriteGuard<'a>(&'a AtomicBool);

impl Drop for TelemetryWriteGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Per-GPU live Boost 3.0 and VID calibration telemetry cache (isolated by `gpu_id`).
///
/// Writers (`publish_*` and `clear`) serialize slot lookup, allocation, and mutation under
/// `write_lock`, guaranteeing unique per-GPU slots and eliminating writer/clear/reclaim ABA
/// races by construction, while `snapshot()` stays lock-free via `slot_gen`, `vid_seq`, and
/// `power_seq`.
pub struct Gp10xTelemetryTable {
    write_lock: AtomicBool,
    slots: [Gp10xTelemetrySlot; MAX_GP10X_TELEMETRY_GPUS],
}

impl Default for Gp10xTelemetryTable {
    fn default() -> Self {
        Self::new()
    }
}

impl Gp10xTelemetryTable {
    pub const fn new() -> Self {
        Self {
            write_lock: AtomicBool::new(false),
            slots: [const { Gp10xTelemetrySlot::empty() }; MAX_GP10X_TELEMETRY_GPUS],
        }
    }

    /// Non-blocking writer exclusion guard (zero spin-wait; safe under preemptible kernels).
    /// Kernel callers serialize writers under their sleepable mutex; if unserialized contention
    /// ever occurs, this returns `None` immediately rather than spinning or corrupting slots.
    fn try_lock_writers(&self) -> Option<TelemetryWriteGuard<'_>> {
        self.write_lock
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| TelemetryWriteGuard(&self.write_lock))
    }

    /// Brackets a writer critical section with an odd/even seqlock generation counter.
    fn with_seqlock(seq: &AtomicU32, write: impl FnOnce()) {
        let prev = seq.load(Ordering::Relaxed);
        seq.store(prev.wrapping_add(1), Ordering::Relaxed);
        core::sync::atomic::fence(Ordering::SeqCst);
        write();
        seq.store(prev.wrapping_add(2), Ordering::Release);
    }

    fn with_slot_gen(slot: &Gp10xTelemetrySlot, write: impl FnOnce()) {
        Self::with_seqlock(&slot.slot_gen, write);
    }

    fn find(&self, gpu_id: u32) -> Option<&Gp10xTelemetrySlot> {
        if gpu_id == u32::MAX {
            return None;
        }
        self.slots
            .iter()
            .find(|slot| slot.gpu_id.load(Ordering::Acquire) == gpu_id)
    }

    /// Caller must hold `try_lock_writers()`.
    fn find_or_claim_locked(&self, gpu_id: u32) -> Option<&Gp10xTelemetrySlot> {
        if gpu_id == u32::MAX {
            return None;
        }
        if let Some(slot) = self.find(gpu_id) {
            return Some(slot);
        }
        for slot in &self.slots {
            if slot.gpu_id.load(Ordering::Relaxed) == u32::MAX {
                Self::with_slot_gen(slot, || {
                    slot.gpu_id.store(gpu_id, Ordering::Release);
                });
                return Some(slot);
            }
        }
        None
    }

    /// Brackets the slot mutation with `slot_gen` odd/even seqlock so lock-free `snapshot()`
    /// observes `(power_mw, volt_uv, boost3_active, vid_*)` as one atomic publication.
    fn with_claimed_slot(&self, gpu_id: u32, write: impl FnOnce(&Gp10xTelemetrySlot)) -> bool {
        let Some(_guard) = self.try_lock_writers() else {
            return false;
        };
        let Some(slot) = self.find_or_claim_locked(gpu_id) else {
            return false;
        };
        Self::with_slot_gen(slot, || write(slot));
        true
    }

    pub fn publish_vid_calibration(
        &self,
        gpu_id: u32,
        period: u32,
        base_uv: u32,
        scale_uv: u32,
    ) -> bool {
        self.publish_vid_calibration_between(gpu_id, period, base_uv, scale_uv, |_| {})
    }

    fn publish_vid_calibration_between(
        &self,
        gpu_id: u32,
        period: u32,
        base_uv: u32,
        scale_uv: u32,
        between: impl FnOnce(&Gp10xTelemetrySlot),
    ) -> bool {
        self.with_claimed_slot(gpu_id, |slot| {
            // Odd `vid_seq` brackets the calibration update so concurrent readers reject
            // torn base/scale pairs even when `period` is unchanged across publications.
            Self::with_seqlock(&slot.vid_seq, || {
                slot.vid_period.store(period, Ordering::Relaxed);
                slot.vid_base_uv.store(base_uv, Ordering::Relaxed);
                between(slot);
                slot.vid_scale_uv.store(scale_uv, Ordering::Relaxed);
            });
        })
    }

    fn read_vid(slot: &Gp10xTelemetrySlot) -> (u32, u32, u32) {
        let seq = slot.vid_seq.load(Ordering::Acquire);
        if (seq & 1) != 0 {
            return (0, 0, 0);
        }
        let period = slot.vid_period.load(Ordering::Relaxed);
        if period == 0 {
            return (0, 0, 0);
        }
        let base = slot.vid_base_uv.load(Ordering::Relaxed);
        let scale = slot.vid_scale_uv.load(Ordering::Relaxed);
        core::sync::atomic::fence(Ordering::SeqCst);
        if slot.vid_seq.load(Ordering::Relaxed) != seq {
            return (0, 0, 0);
        }
        (period, base, scale)
    }

    pub fn publish_power_volt(
        &self,
        gpu_id: u32,
        volt_uv: u32,
        power_mw: u32,
        power_cap_mw: u32,
        now_ns: u64,
    ) -> bool {
        self.with_claimed_slot(gpu_id, |slot| {
            Self::commit_power(slot, power_mw, now_ns, |_| {});
            Self::store_rail(slot, volt_uv, power_cap_mw);
        })
    }

    /// Clock/voltage publication after a transition. The board-power sample was
    /// acquired before the transition, so this does not touch it or its timestamp.
    pub fn publish_transition_volt(&self, gpu_id: u32, volt_uv: u32, power_cap_mw: u32) -> bool {
        self.with_claimed_slot(gpu_id, |slot| {
            Self::store_rail(slot, volt_uv, power_cap_mw);
        })
    }

    /// Host model of a publication whose stores are split around `between`.
    #[cfg(test)]
    fn publish_power_volt_between(
        &self,
        gpu_id: u32,
        volt_uv: u32,
        power_mw: u32,
        power_cap_mw: u32,
        now_ns: u64,
        between: impl FnOnce(u32),
    ) -> bool {
        self.with_claimed_slot(gpu_id, |slot| {
            Self::commit_power(slot, power_mw, now_ns, |gap| {
                between(Self::read_power(gap, now_ns));
            });
            Self::store_rail(slot, volt_uv, power_cap_mw);
        })
    }

    #[cfg(test)]
    fn publish_power_volt_split_rail(
        &self,
        gpu_id: u32,
        volt_uv: u32,
        power_mw: u32,
        power_cap_mw: u32,
        now_ns: u64,
        between_power_and_rail: impl FnOnce(),
    ) -> bool {
        self.with_claimed_slot(gpu_id, |slot| {
            Self::commit_power(slot, power_mw, now_ns, |_| {});
            between_power_and_rail();
            Self::store_rail(slot, volt_uv, power_cap_mw);
        })
    }

    /// Updates rail voltage and records whether Boost 3.0 has been activated for this session.
    /// `boost3_active` is a session latch (cleared only on `clear()`) because transient 0-cap
    /// telemetry calls (e.g. post-transition voltage updates) do not deactivate Boost 3.0.
    fn store_rail(slot: &Gp10xTelemetrySlot, volt_uv: u32, power_cap_mw: u32) {
        slot.volt_uv.store(volt_uv, Ordering::Relaxed);
        if power_cap_mw != 0 {
            slot.boost3_active.store(true, Ordering::Release);
        }
    }

    /// One publisher at a time (the runtime tick). The odd `power_seq` covers both
    /// stores, so a reader in between rejects the pair instead of keeping the new
    /// timestamp with the previous power.
    fn commit_power(
        slot: &Gp10xTelemetrySlot,
        power_mw: u32,
        now_ns: u64,
        between: impl FnOnce(&Gp10xTelemetrySlot),
    ) {
        Self::with_seqlock(&slot.power_seq, || {
            slot.power_ns.store(now_ns, Ordering::Relaxed);
            between(slot);
            slot.power_mw.store(power_mw, Ordering::Relaxed);
        });
    }

    fn read_power(slot: &Gp10xTelemetrySlot, now_ns: u64) -> u32 {
        let seq = slot.power_seq.load(Ordering::Acquire);
        if (seq & 1) != 0 {
            return 0;
        }
        let ns = slot.power_ns.load(Ordering::Relaxed);
        let mw = slot.power_mw.load(Ordering::Relaxed);
        core::sync::atomic::fence(Ordering::SeqCst);
        if slot.power_seq.load(Ordering::Relaxed) != seq {
            return 0;
        }
        let power_age_ns = now_ns.wrapping_sub(ns);
        if power_age_ns <= POWER_SAMPLE_MAX_AGE_NS {
            mw
        } else {
            0
        }
    }

    /// Runtime stop for `gpu_id`: drops its samples and calibration and frees its slot.
    /// Returns `true` when `gpu_id` was cleared or absent, or `false` if contended.
    pub fn clear(&self, gpu_id: u32) -> bool {
        let Some(_guard) = self.try_lock_writers() else {
            return false;
        };
        let Some(slot) = self.find(gpu_id) else {
            return true;
        };
        Self::with_slot_gen(slot, || {
            slot.vid_period.store(0, Ordering::Release);
            slot.vid_base_uv.store(0, Ordering::Relaxed);
            slot.vid_scale_uv.store(0, Ordering::Relaxed);
            slot.power_mw.store(0, Ordering::Relaxed);
            slot.power_ns.store(0, Ordering::Relaxed);
            slot.volt_uv.store(0, Ordering::Relaxed);
            slot.boost3_active.store(false, Ordering::Release);
            slot.gpu_id.store(u32::MAX, Ordering::Release);
        });
        true
    }

    /// `now_ns` ages the power sample: one older than `POWER_SAMPLE_MAX_AGE_NS` reads as 0
    /// (no sample), as does a sample whose publication is still in progress or whose slot
    /// was cleared/reclaimed concurrently.
    pub fn snapshot(&self, gpu_id: u32, now_ns: u64) -> Gp10xTelemetrySnapshot {
        self.snapshot_between(gpu_id, now_ns, || {})
    }

    fn snapshot_between(
        &self,
        gpu_id: u32,
        now_ns: u64,
        between: impl FnOnce(),
    ) -> Gp10xTelemetrySnapshot {
        let Some(slot) = self.find(gpu_id) else {
            return Gp10xTelemetrySnapshot::default();
        };
        let gen_before = slot.slot_gen.load(Ordering::Acquire);
        if (gen_before & 1) != 0 || slot.gpu_id.load(Ordering::Acquire) != gpu_id {
            return Gp10xTelemetrySnapshot::default();
        }
        between();
        let (vid_period, vid_base_uv, vid_scale_uv) = Self::read_vid(slot);
        let power_mw = Self::read_power(slot, now_ns);
        let volt_uv = slot.volt_uv.load(Ordering::Relaxed);
        let boost3_active = slot.boost3_active.load(Ordering::Acquire);
        core::sync::atomic::fence(Ordering::SeqCst);
        if slot.slot_gen.load(Ordering::Acquire) != gen_before
            || slot.gpu_id.load(Ordering::Acquire) != gpu_id
        {
            return Gp10xTelemetrySnapshot::default();
        }
        Gp10xTelemetrySnapshot {
            power_mw,
            volt_uv,
            boost3_active,
            vid_period,
            vid_base_uv,
            vid_scale_uv,
        }
    }
}

/// Fault classification recorded by the Boost 3.0 fail-closed policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Boost3FaultKind {
    None = 0,
    PowerRpcError = 1,
    PowerImplausible = 2,
    TempUnavailable = 3,
    CurveRefreshError = 4,
    TransitionError = 6,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Boost3StepOutcome {
    pub target_idx: usize,
    pub fail_closed: bool,
    pub latched: bool,
    pub newly_latched: bool,
    pub recovered: bool,
    pub power_limit_unmet: bool,
    pub power_limit_unmet_entered: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailClosedOutcome {
    AlreadyAtRated,
    SteppedToRated,
    SteppedToRatedTwoPhase(NvStatus),
    RestoredToBaseline(NvStatus),
    Failed { err: NvStatus, clocks_lowered: bool },
}

impl FailClosedOutcome {
    /// The error of a step-down that could not be confirmed. The card may then still be
    /// above the rated point with nothing left on the tick that can lower it (rejected
    /// requests, or a dead PMU transport), so the runtime must be retired: teardown is
    /// the only path that still restores, and it verifies what it restores.
    pub fn unconfirmed(self) -> Option<NvStatus> {
        match self {
            Self::Failed { err, .. } => Some(err),
            _ => None,
        }
    }
}

/// Supported GP10x Boost 3.0 board families, centralizing PCI-ID classification,
/// power-envelope bounds, and governor power bands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Boost3Board {
    Gp102,
    TeslaP4,
}

impl Boost3Board {
    pub const fn for_pci_id(pci_id: u32) -> Option<Self> {
        match pci_id {
            PCI_ID_GTX_1080_TI | PCI_ID_TESLA_P40 => Some(Self::Gp102),
            PCI_ID_TESLA_P4 => Some(Self::TeslaP4),
            _ => None,
        }
    }

    pub const fn power_envelope_bounds_mw(self) -> (u32, u32, u32) {
        match self {
            Self::Gp102 => (MIN_POWER_LIMIT_MW, MAX_RATED_POWER_MW, MAX_POWER_LIMIT_MW),
            Self::TeslaP4 => (
                GP104_TESLA_P4_MIN_POWER_LIMIT_MW,
                GP104_TESLA_P4_RATED_POWER_MW,
                GP104_TESLA_P4_MAX_POWER_LIMIT_MW,
            ),
        }
    }

    pub const fn power_bands(self) -> Boost3PowerBands {
        match self {
            Self::Gp102 => Boost3PowerBands::GP102,
            Self::TeslaP4 => Boost3PowerBands::TESLA_P4,
        }
    }

    pub fn validate_power_envelope_mw(
        self,
        min_mw: u32,
        rated_mw: u32,
        max_mw: u32,
    ) -> Option<(u32, u32, u32)> {
        let (min_floor, rated_cap, max_ceil) = self.power_envelope_bounds_mw();
        if min_mw < min_floor
            || min_mw > rated_mw
            || rated_mw > max_mw
            || max_mw > max_ceil
            || min_mw > rated_cap
        {
            return None;
        }
        Some((min_mw, rated_mw.min(rated_cap), max_mw))
    }
}

/// Converts a Tesla P4 INA3221 CH0 (`INPUT_PEX12V`) milliwatt reading into total board
/// power (`VBIOS PWR_TOPO ch[0] TOTAL_GPU = ch[3] + ch[4]`) by adding the fixed 3 W
/// `PEX3V3` slot estimate (`GP104_TESLA_P4_FIXED_PEX3V3_MW`).
pub const fn tesla_p4_total_power_mw(ch0_pex12v_mw: u32) -> u32 {
    ch0_pex12v_mw.saturating_add(GP104_TESLA_P4_FIXED_PEX3V3_MW)
}

/// The `(min, default, max)` power-limit envelope in mW of a VBIOS TOTAL_GPU policy entry,
/// or `None` for one this driver does not accept. The default is the VBIOS rated power
/// capped at `MAX_RATED_POWER_MW`. An entry whose minimum is above that cap is refused
/// rather than clamped: a clamped minimum would advertise and accept limits the table
/// itself excludes.
pub fn power_envelope_mw(min_mw: u32, rated_mw: u32, max_mw: u32) -> Option<(u32, u32, u32)> {
    Boost3Board::Gp102.validate_power_envelope_mw(min_mw, rated_mw, max_mw)
}

/// Board-scoped `(min, default, max)` power-limit envelope in mW for GP102 (`125..=350 W`)
/// and GP104 Tesla P4 (`60..=75 W`). Unknown PCI IDs fail closed (`None`).
pub fn power_envelope_mw_for_pci_id(
    pci_id: u32,
    min_mw: u32,
    rated_mw: u32,
    max_mw: u32,
) -> Option<(u32, u32, u32)> {
    Boost3Board::for_pci_id(pci_id)?.validate_power_envelope_mw(min_mw, rated_mw, max_mw)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ina3221Config {
    pub port: u32,
    pub addr_7bit: u8,
    pub shunt_mohm: [u32; 3],
}

impl Ina3221Config {
    /// Validate shunt resistors (`1..=255` mOhm for enabled channels, `0` for disabled) and
    /// return `(channel_mask, slot_count)`. Rejects unrepresentable `> 255` mOhm values (the
    /// PMGR UFXP8.8 high byte is `u8`) and empty masks so all serializers and status parsers
    /// agree on the active channel set.
    pub fn validated_channels(self) -> Result<(u32, u32), NvStatus> {
        let mut mask = 0u32;
        let mut slots = 0u32;
        for (ch, &mohm) in self.shunt_mohm.iter().enumerate() {
            if mohm > u32::from(u8::MAX) {
                return Err(NvStatus::INVALID_ARGUMENT);
            }
            if mohm > 0 {
                mask |= 1 << ch;
                slots = (ch as u32) + 1;
            }
        }
        if mask == 0 {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        Ok((mask, slots))
    }
}

/// Scope check for GP102 GTX 1080 Ti (`10de:1b06`) and Tesla P40 (`10de:1b38`), `arch == 0x130 && impl == 0x2`.
pub const fn gp102_boost3_in_scope(boot0: u32, pci_id: u32) -> bool {
    if !matches!(pci_id, PCI_ID_GTX_1080_TI | PCI_ID_TESLA_P40) {
        return false;
    }
    let id = BootId::decode(boot0, 0);
    id.boot0_arch == 0x130 && id.boot0_impl == 0x2
}

/// Scope check for GP104 Tesla P4 (`10de:1bb3`), `arch == 0x130 && impl == 0x4`.
pub const fn gp104_boost3_in_scope(boot0: u32, pci_id: u32) -> bool {
    if pci_id != PCI_ID_TESLA_P4 {
        return false;
    }
    let id = BootId::decode(boot0, 0);
    id.boot0_arch == 0x130 && id.boot0_impl == 0x4
}

/// Combined GP10x Boost 3.0 scope check covering GP102 (`1080 Ti` / `P40`) and GP104 (`Tesla P4`).
pub const fn gp10x_boost3_in_scope(boot0: u32, pci_id: u32) -> bool {
    gp102_boost3_in_scope(boot0, pci_id) || gp104_boost3_in_scope(boot0, pci_id)
}

/// Build stock `CLK_LOAD` (`unit 0x0d fn 0x0a`) subtype 4 (FLL LUT load, mmiotrace L800878).
pub fn build_clk_load_fll_rpc() -> [u8; CLK_LOAD_RPC_BYTES] {
    let mut rpc = [0u8; CLK_LOAD_RPC_BYTES];
    rpc[1] = UNIT_CLK;
    rpc[2] = FUNC_CLK_LOAD;
    rpc[0x10] = 4;
    rpc[0x14] = 4;
    rpc
}

/// Initialize stock `PERF` `VFE_EQU_MONITOR_SET` (`unit 0x13 fn 0x0d`, mmiotrace L808915-L809173).
/// Registers `rel_vfe_idx` in monitor slot 0 (output type `2` = voltage uV).
pub fn init_vfe_monitor_set_rpc(out: &mut [u8; VFE_MONITOR_SET_BYTES], rel_vfe_idx: u8) {
    le::idx::zero(out);
    out[1] = UNIT_PERF;
    out[2] = FUNC_VFE_MONITOR_SET;
    out[0x10] = 0x01; // Monitor slot 0 mask.
    out[0x14] = rel_vfe_idx;
    out[0x17] = VFE_OUTPUT_TYPE_VOLT_UV;
}

/// Initialize stock `PERF` `VFE_EQU_MONITOR_GET` (`unit 0x13 fn 0x0e`, mmiotrace L809356-L809692).
pub fn init_vfe_monitor_get_rpc(out: &mut [u8; VFE_MONITOR_GET_BYTES]) {
    le::idx::zero(out);
    out[1] = UNIT_PERF;
    out[2] = FUNC_VFE_MONITOR_GET;
    out[0x50] = 0x01; // Query slot 0 mask.
}

/// Parse slot 0 voltage in microvolts from a completed `VFE_EQU_MONITOR_GET` reply.
pub fn parse_vfe_monitor_get_uv(reply: &[u8; VFE_MONITOR_GET_BYTES]) -> Option<u32> {
    let uv = le::idx::u32(reply, 0x10);
    if (MIN_BOOST3_VREL_UV..=MAX_BOOST3_VOLTAGE_UV).contains(&uv) {
        Some(uv)
    } else if uv > MAX_BOOST3_VOLTAGE_UV && uv <= 1_200_000 {
        // Never allow a higher-than-stock voltage even if a VBIOS eq[0] allows it.
        Some(MAX_BOOST3_VOLTAGE_UV)
    } else {
        None
    }
}

/// Serialize `PMGR` class `0x2a` (`I2C_DEVICE`) with a single INA3221 at slot 0.
pub fn serialize_pmgr_i2c_device_group(cfg: Ina3221Config, out: &mut [u8]) -> Result<(), NvStatus> {
    if out.len() != PMGR_I2C_DEVICE_BYTES || cfg.addr_7bit > 0x7f {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    le::idx::zero(out);
    // BOARDOBJGRP_E32 header: type=1, class=0x2a, objSlots=1, mask=0x1.
    le::idx::copy(&mut out[..4], &[0x01, 0xff, PMGR_CLASS_I2C_DEVICE, 0x00]);
    le::idx::put_u32(out, 0x04, 1);
    le::idx::put_u32(out, 0x08, 1);
    // Entry 0 (+0x10): INA3221 (0x4e), 8-bit addr (addr_7bit << 1), flags 0x0c28, logical port.
    out[0x10] = 0x4e;
    let addr8 = u16::from(cfg.addr_7bit) << 1;
    le::idx::put_u16(out, 0x16, addr8);
    le::idx::put_u32(out, 0x18, 0x0000_0c28);
    le::idx::put_u32(out, 0x1c, cfg.port);
    Ok(())
}

/// Serialize `PMGR` class `0x27` (`PWR_DEVICE`) with a single INA3221 at slot 0.
pub fn serialize_pmgr_pwr_device_group(cfg: Ina3221Config, out: &mut [u8]) -> Result<(), NvStatus> {
    if out.len() != PMGR_PWR_DEVICE_BYTES {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let _ = cfg.validated_channels()?;
    le::idx::zero(out);
    // BOARDOBJGRP_E32 header: type=1, class=0x27, objSlots=1, mask=0x1.
    le::idx::copy(&mut out[..4], &[0x01, 0xff, PMGR_CLASS_PWR_DEVICE, 0x00]);
    le::idx::put_u32(out, 0x04, 1);
    le::idx::put_u32(out, 0x08, 1);
    // Entry 0 (+0x20): RM_PMU_PMGR_PWR_DEVICE_INA3221_BOARDOBJ_SET (mmiotrace L759629).
    let base = 0x20;
    out[base] = 0x4e;
    le::idx::put_u32(out, base + 0x04, 0x0000_1000); // powerCorrFactor = 1.0 (UFXP20.12)
    out[base + 0x0c] = 0; // i2cDevIdx = 0
    for (ch, &mohm) in cfg.shunt_mohm.iter().enumerate() {
        if mohm > 0 && mohm <= 255 {
            let off = base + 0x0e + ch * 4;
            out[off] = 1; // rShunt type = mOhm
            let ufxp8_8 = (mohm as u16) << 8;
            le::idx::put_u16(out, off + 2, ufxp8_8);
        }
    }
    le::idx::put_u16(out, base + 0x1a, 0x7407); // INA3221 config: 3ch continuous, 16-avg
    le::idx::put_u32(out, base + 0x20, 2); // maskEnable
    le::idx::put_u32(out, base + 0x24, 0x0000_1000); // currCorrectM = 1.0
    Ok(())
}

fn init_pmgr_channel_header(
    cfg: Ina3221Config,
    out: &mut [u8],
    expected_len: usize,
) -> Result<(u32, u32), NvStatus> {
    if out.len() != expected_len {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let (mask, slots) = cfg.validated_channels()?;
    le::idx::zero(out);
    le::idx::copy(&mut out[..4], &[0x01, 0xff, PMGR_CLASS_PWR_CHANNEL, 0x00]);
    le::idx::put_u32(out, 0x04, slots);
    le::idx::put_u32(out, 0x08, mask);
    Ok((mask, slots))
}

/// Serialize `PMGR` class `0x28` (`PWR_CHANNEL`) with 3 INA3221 sensor channels (slots 0..2).
pub fn serialize_pmgr_pwr_channel_group(
    cfg: Ina3221Config,
    out: &mut [u8],
) -> Result<(), NvStatus> {
    let (mask, _slots) = init_pmgr_channel_header(cfg, out, PMGR_PWR_CHANNEL_BYTES)?;
    // Header (+0x00..+0x30): type=1, class=0x28, PMGR_PWR_MONITOR_TYPE_2X (0x02),
    // samplingPeriodms=20 (INA3221 0x7407 16-avg x 140us x 6 = 13.44 ms/cycle; stock divergence
    // SD-3973), sampleCount=1.
    out[0x0c] = 0x02;
    le::idx::put_u16(out, 0x12, 20);
    le::idx::put_u32(out, 0x14, 1);
    le::idx::put_u32(out, 0x18, mask);
    le::idx::put_u32(out, 0x1c, mask);
    le::idx::copy(&mut out[0x20..0x25], &[0xff; 5]);

    const RAILS: [u8; 3] = [0xff, 0xfc, 0xfa];
    for (ch, &mohm) in cfg.shunt_mohm.iter().enumerate() {
        if mohm == 0 {
            continue;
        }
        let base = 0x30 + ch * 0x150;
        out[base] = 0x03; // PWR_CHANNEL_TYPE_SENSOR
        out[base + 0x04] = RAILS[ch];
        le::idx::put_u32(out, base + 0x0c, 0x0000_1000); // pwrCorrSlope = 1.0
        le::idx::put_u32(out, base + 0x18, 0x0000_1000); // currCorrSlope = 1.0
        out[base + 0x30] = 0; // pwrDevIdx = 0 (INA3221)
        out[base + 0x31] = ch as u8; // pwrDevProvIdx = 0/1/2
    }
    // Empty PWR_CHRELATIONSHIP E32 sub-group at +0x2a30.
    le::idx::copy(&mut out[0x2a30..0x2a34], &[0x01, 0xff, 0xff, 0x00]);
    Ok(())
}

fn build_pmgr_rpc(func: u8) -> [u8; PMGR_RPC_BYTES] {
    let mut rpc = [0u8; PMGR_RPC_BYTES];
    rpc[1] = UNIT_PMGR;
    rpc[2] = func;
    rpc
}

/// Build `PMGR_LOAD` (`unit 0x18 fn 0x02`, mmiotrace L871022).
pub fn build_pmgr_load_rpc() -> [u8; PMGR_RPC_BYTES] {
    super::pmu_pmgr::build_pmgr_load_rpc(0)
}

/// Build `PMGR_UNLOAD` (`unit 0x18 fn 0x03`, mmiotrace L1108993).
pub fn build_pmgr_unload_rpc() -> [u8; PMGR_RPC_BYTES] {
    build_pmgr_rpc(FUNC_PMGR_UNLOAD)
}

/// Tracks whether the PMU currently owns an active `PMGR` instance (and its INA3221 polling).
///
/// Ownership begins once `PMGR_LOAD` is acknowledged (or published without a negative reply) and
/// is cleared only on an acknowledged `PMGR_UNLOAD` or a verified PMU Falcon reset.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PmgrOwnership {
    #[default]
    Unloaded,
    Owned,
}

impl PmgrOwnership {
    /// True while the PMU may still own a loaded `PMGR` instance.
    pub const fn is_owned(self) -> bool {
        matches!(self, Self::Owned)
    }

    /// True when `Session::stop` must perform a verified Falcon reset rather than a clean detach
    /// so PMGR (and its INA3221 polling) cannot remain active across teardown.
    pub const fn requires_falcon_reset(self) -> bool {
        self.is_owned()
    }

    /// Record the outcome of executing `PMGR_LOAD`.
    ///
    /// Clean firmware rejection without transport failure leaves PMGR unloaded. An acknowledged
    /// load, or a load published to the PMU whose outcome cannot be confirmed (transport failure
    /// or unretired reply), marks PMGR owned so cleanup/teardown must unload or reset the Falcon.
    pub fn record_load(
        &mut self,
        result: Result<NvStatus, NvStatus>,
        published: bool,
        transport_unhealthy: bool,
    ) -> Result<(), NvStatus> {
        match result {
            Ok(NvStatus::OK) => {
                *self = Self::Owned;
                Ok(())
            }
            Ok(status) => {
                if published && transport_unhealthy {
                    *self = Self::Owned;
                }
                Err(status)
            }
            Err(err) => {
                if published {
                    *self = Self::Owned;
                }
                Err(err)
            }
        }
    }

    /// Record the outcome of attempting `PMGR_UNLOAD`.
    ///
    /// Ownership is released only on `Ok(())` (acknowledged unload). A rejected unload or dead
    /// transport leaves PMGR owned and returns `Err`.
    pub fn record_unload(&mut self, result: Result<(), NvStatus>) -> Result<(), NvStatus> {
        if !self.is_owned() {
            return Ok(());
        }
        match result {
            Ok(()) => {
                *self = Self::Unloaded;
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    /// Record a completed `Session::stop`.
    ///
    /// Only a verified Falcon reset (`falcon_reset_verified == true`) clears remaining ownership;
    /// a clean detach without reset never clears an owned PMGR state.
    pub fn record_stop_completed(&mut self, falcon_reset_verified: bool) {
        if falcon_reset_verified {
            *self = Self::Unloaded;
        }
    }

    /// Decide whether Boost 3.0 setup may fall back to the legacy runtime (`Ok(())`) or must
    /// fail setup (`Err(error)`) after a non-Boost-3.0 exit and cleanup attempt.
    ///
    /// Fallback is permitted only when PMGR is not owned and the PMU transport is healthy.
    pub const fn resolve_setup_fallback(
        self,
        transport_unhealthy: bool,
        error: NvStatus,
    ) -> Result<(), NvStatus> {
        if self.is_owned() || transport_unhealthy {
            Err(error)
        } else {
            Ok(())
        }
    }
}

/// Initialize the `PMGR` class `0x28` `GET_STATUS` super-surface request buffer (`0x038690`).
pub fn init_pmgr_channel_status_request(
    cfg: Ina3221Config,
    out: &mut [u8],
) -> Result<(), NvStatus> {
    let _ = init_pmgr_channel_header(cfg, out, PMGR_PWR_CHANNEL_STATUS_BYTES)?;
    le::idx::copy(&mut out[0x0c10..0x0c14], &[0x01, 0xff, 0xff, 0x00]);
    Ok(())
}

/// Parse total board power in milliwatts from a completed `PMGR` class `0x28` `GET_STATUS` buffer.
/// Requires every enabled INA3221 channel (`shunt_mohm[ch] > 0`) to report a sane 12 V bus voltage
/// (`9..=15 V`) so an uninitialized, dead, or partial I2C read cannot under-report board power.
pub fn parse_pmgr_channel_status_mw(cfg: Ina3221Config, status: &[u8]) -> Option<u32> {
    if status.len() != PMGR_PWR_CHANNEL_STATUS_BYTES || cfg.validated_channels().is_err() {
        return None;
    }
    let mut total_mw = 0u32;
    for (ch, &mohm) in cfg.shunt_mohm.iter().enumerate() {
        if mohm == 0 {
            continue;
        }
        let base = 0x10 + ch * 0x60;
        let pwrmw = le::idx::u32(status, base + 0x0c);
        let volt_uv = le::idx::u32(status, base + 0x14);
        if !(9_000_000..=15_000_000).contains(&volt_uv) {
            return None;
        }
        total_mw = total_mw.saturating_add(pwrmw);
    }
    if (5_000..=500_000).contains(&total_mw) {
        Some(total_mw)
    } else {
        None
    }
}

/// Power-regulation thresholds for [`Boost3Governor`] scaled to the board's TDP envelope
/// (stock divergence SD-3973).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Boost3PowerBands {
    /// Instantaneous overshoot above `power_limit_mw` that triggers an immediate return to `rated`
    /// (or aggressive 4..=8-bin trim when already at/below `rated`).
    pub hard_overshoot_mw: u32,
    /// Overshoot milliwatts per dropped VF bin (`>= 1`).
    pub drop_step_mw: u32,
    /// Proactive 1-bin soft-brake margin below `power_limit_mw`.
    pub soft_brake_margin_mw: u32,
    /// Hysteresis deadband below `power_limit_mw` where clocks hold steady without stepping up.
    pub deadband_margin_mw: u32,
    /// Instantaneous and EMA headroom threshold for crisp +2-bin light-load ramp.
    pub fast_ramp_headroom_mw: u32,
    /// EMA headroom threshold below which heavy-load climb damps to +1 bin / 8 ticks (200 ms).
    pub heavy_ema_headroom_mw: u32,
}

impl Boost3PowerBands {
    /// Default 250 W GP102 (`GTX 1080 Ti` / `Tesla P40`) bands.
    pub const GP102: Self = Self {
        hard_overshoot_mw: 50_000,
        drop_step_mw: 3_000,
        soft_brake_margin_mw: 4_000,
        deadband_margin_mw: 18_000,
        fast_ramp_headroom_mw: 75_000,
        heavy_ema_headroom_mw: 65_000,
    };

    /// 75 W GP104 (`Tesla P4`, `60..=75 W` power cap) bands preserving the same relative
    /// overshoot/deadband/headroom fractions without locking out fast ramp on a 75 W cap.
    pub const TESLA_P4: Self = Self {
        hard_overshoot_mw: 15_000,
        drop_step_mw: 1_000,
        soft_brake_margin_mw: 2_000,
        deadband_margin_mw: 5_000,
        fast_ramp_headroom_mw: 20_000,
        heavy_ema_headroom_mw: 15_000,
    };

    pub const fn for_pci_id(pci_id: u32) -> Option<Self> {
        match Boost3Board::for_pci_id(pci_id) {
            Some(board) => Some(board.power_bands()),
            None => None,
        }
    }
}

/// Closed-loop Boost 3.0 index governor respecting VBIOS voltage, power, and thermal caps (stock divergence SD-3973).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Boost3Governor {
    current_idx: usize,
    consecutive_failures: u32,
    session_failures: u32,
    good_since_failure: u32,
    in_recovery: bool,
    latched_rated: bool,
    floor_over_limit_ticks: u32,
    power_limit_unmet: bool,
    cap_holdoff_ticks: u8,
    ramp_up_div: u8,
    ema_power_mw: u32,
}

impl Default for Boost3Governor {
    fn default() -> Self {
        Self::new()
    }
}

impl Boost3Governor {
    pub const fn new() -> Self {
        Self {
            current_idx: 0,
            consecutive_failures: 0,
            session_failures: 0,
            good_since_failure: 0,
            in_recovery: false,
            latched_rated: false,
            floor_over_limit_ticks: 0,
            power_limit_unmet: false,
            cap_holdoff_ticks: 0,
            ramp_up_div: 0,
            ema_power_mw: 0,
        }
    }

    pub const fn current_idx(&self) -> usize {
        self.current_idx
    }

    pub const fn is_latched(&self) -> bool {
        self.latched_rated
    }

    pub const fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }

    pub const fn session_failures(&self) -> u32 {
        self.session_failures
    }

    pub const fn is_power_limit_unmet(&self) -> bool {
        self.power_limit_unmet
    }

    pub const fn ema_power_mw(&self) -> u32 {
        self.ema_power_mw
    }

    pub fn reset(&mut self) {
        self.reset_at(0);
    }

    fn clear_unmet_and_ramp(&mut self) {
        self.floor_over_limit_ticks = 0;
        self.power_limit_unmet = false;
        self.ramp_up_div = 0;
        self.ema_power_mw = 0;
    }

    fn clear_damping_and_unmet(&mut self) {
        self.clear_unmet_and_ramp();
        self.cap_holdoff_ticks = 0;
    }

    fn record_fault_state(&mut self, safe_idx: usize, force_latch: bool) -> bool {
        self.current_idx = safe_idx;
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        self.session_failures = self.session_failures.saturating_add(1);
        self.good_since_failure = 0;
        self.in_recovery = true;
        // Preserve `cap_holdoff_ticks` across transient sensor/RPC faults so a single fault tick
        // cannot drop an active post-over-cap holdoff guard.
        self.clear_unmet_and_ramp();
        let newly_latched = !self.latched_rated
            && (force_latch
                || self.consecutive_failures >= BOOST3_MAX_CONSECUTIVE_FAILURES
                || self.session_failures >= BOOST3_MAX_SESSION_FAILURES);
        if force_latch || newly_latched {
            self.latched_rated = true;
        }
        newly_latched
    }

    fn update_power_limit_unmet(&mut self, at_floor_over_limit: bool) -> (bool, bool) {
        if at_floor_over_limit {
            self.floor_over_limit_ticks = self.floor_over_limit_ticks.saturating_add(1);
            let unmet = self.floor_over_limit_ticks >= BOOST3_FLOOR_LIMIT_UNMET_TICKS;
            let entered = unmet && !self.power_limit_unmet;
            self.power_limit_unmet = unmet;
            (unmet, entered)
        } else {
            self.floor_over_limit_ticks = 0;
            self.power_limit_unmet = false;
            (false, false)
        }
    }

    pub fn reset_at(&mut self, rated_idx: usize) {
        self.current_idx = rated_idx;
        self.consecutive_failures = 0;
        self.session_failures = 0;
        self.good_since_failure = 0;
        self.in_recovery = false;
        self.latched_rated = false;
        self.clear_damping_and_unmet();
    }

    /// Update the governor when hardware raises to the rated point (`rated_idx`).
    ///
    /// Aligns `current_idx` with `rated_idx` and resets transient EMA/holdoff state while
    /// preserving session fault and recovery history until the explicit release boundary
    /// (`reset_at`), so repeated re-raises cannot evade the session latch. Returns `true`
    /// when the fast governor tick should be enabled (unlatched session), or `false` when
    /// already latched.
    pub fn on_raise_at(&mut self, rated_idx: usize) -> bool {
        self.current_idx = rated_idx;
        self.clear_damping_and_unmet();
        !self.latched_rated
    }

    /// The ladder was rebuilt: `idx` is where the running point now sits. Indices are only
    /// meaningful within one ladder, so the governor's position has to follow a rebuild
    /// or its next step starts from a different point than the hardware is at. The fault
    /// and recovery history is kept.
    pub fn rebase(&mut self, idx: usize) {
        self.current_idx = idx;
    }

    /// Record a clock/voltage transition RPC error and latch the current context at rated.
    pub fn record_transition_failure(&mut self) {
        self.record_transition_failure_at(0, 0);
    }

    pub fn record_transition_failure_at(&mut self, rated_idx: usize, cap_idx: usize) {
        let safe_idx = self.current_idx.min(rated_idx).min(cap_idx);
        let _ = self.record_fault_state(safe_idx, true);
    }

    /// Advance one Boost 3.0 tick with explicit fail-closed fault tracking and bounded recovery,
    /// using the default GP102 (`250 W`) regulation bands.
    #[allow(clippy::too_many_arguments)]
    pub fn step_with_floor(
        &mut self,
        temp_c: Option<i32>,
        power_mw: Option<u32>,
        fault: Boost3FaultKind,
        ladder_len: usize,
        rated_idx: usize,
        floor_idx: usize,
        cap_idx: usize,
        power_limit_mw: u32,
        thermal_target_c: u32,
        thermal_denied: bool,
    ) -> Boost3StepOutcome {
        self.step_with_floor_and_bands(
            temp_c,
            power_mw,
            fault,
            ladder_len,
            rated_idx,
            floor_idx,
            cap_idx,
            power_limit_mw,
            thermal_target_c,
            thermal_denied,
            Boost3PowerBands::GP102,
        )
    }

    /// Advance one Boost 3.0 tick with explicit fail-closed fault tracking, bounded recovery,
    /// and board-scaled [`Boost3PowerBands`] (`GP102` 250 W or `TESLA_P4` 75 W).
    #[allow(clippy::too_many_arguments)]
    pub fn step_with_floor_and_bands(
        &mut self,
        temp_c: Option<i32>,
        power_mw: Option<u32>,
        fault: Boost3FaultKind,
        ladder_len: usize,
        rated_idx: usize,
        floor_idx: usize,
        cap_idx: usize,
        power_limit_mw: u32,
        thermal_target_c: u32,
        thermal_denied: bool,
        bands: Boost3PowerBands,
    ) -> Boost3StepOutcome {
        let max_idx = ladder_len.saturating_sub(1);
        let cap = cap_idx.min(max_idx);
        let rated = rated_idx.min(max_idx);
        let floor = floor_idx.min(rated).min(cap);
        let safe_idx = self.current_idx.min(rated).min(cap);
        if self.latched_rated {
            self.current_idx = safe_idx;
            self.floor_over_limit_ticks = 0;
            self.power_limit_unmet = false;
            return Boost3StepOutcome {
                target_idx: safe_idx,
                fail_closed: true,
                latched: true,
                newly_latched: false,
                recovered: false,
                power_limit_unmet: false,
                power_limit_unmet_entered: false,
            };
        }
        let (temp_c, power_mw) = match (fault, temp_c, power_mw) {
            (Boost3FaultKind::None, Some(t), Some(p))
                if (DIE_TEMP_MIN_C..=DIE_TEMP_MAX_C).contains(&t) =>
            {
                (t, p)
            }
            _ => {
                let newly_latched =
                    self.record_fault_state(safe_idx, fault == Boost3FaultKind::TransitionError);
                return Boost3StepOutcome {
                    target_idx: safe_idx,
                    fail_closed: true,
                    latched: self.latched_rated,
                    newly_latched,
                    recovered: false,
                    power_limit_unmet: false,
                    power_limit_unmet_entered: false,
                };
            }
        };
        // After the fault accounting above: a fault seen while the ladder has one point, or
        // while the thermal guard denies boost, still counts toward the latch. A clean tick
        // is not one of those faults, so it breaks the consecutive streak. The session
        // total and the denial are left as they are.
        if ladder_len <= 1 || thermal_denied {
            self.consecutive_failures = 0;
            self.current_idx = safe_idx;
            // Preserve `cap_holdoff_ticks` across thermal denials or single-point ticks so a
            // transient denial cannot strip an active post-over-cap holdoff guard.
            self.ramp_up_div = 0;
            self.ema_power_mw = 0;
            let over_on_single_point =
                !thermal_denied && ladder_len == 1 && power_mw > power_limit_mw;
            let (power_limit_unmet, power_limit_unmet_entered) =
                self.update_power_limit_unmet(over_on_single_point);
            return Boost3StepOutcome {
                target_idx: safe_idx,
                fail_closed: thermal_denied || ladder_len == 0,
                latched: self.latched_rated,
                newly_latched: false,
                recovered: false,
                power_limit_unmet,
                power_limit_unmet_entered,
            };
        }

        self.consecutive_failures = 0;
        let mut recovered = false;
        if self.in_recovery {
            self.good_since_failure = self.good_since_failure.saturating_add(1);
            if self.good_since_failure >= BOOST3_RECOVERY_GOOD_SAMPLES {
                self.in_recovery = false;
                recovered = true;
            }
        }

        let cur = if self.in_recovery {
            safe_idx
        } else {
            self.current_idx.min(max_idx)
        };
        // Never step clocks upward during an active power or thermal violation if `floor`
        // rose above `cur` (e.g., when a restrictive user override is removed while over cap).
        let backoff_floor = floor.min(cur);
        self.ema_power_mw = if self.ema_power_mw == 0 {
            power_mw
        } else {
            (((self.ema_power_mw as u64) * 15 + (power_mw as u64)) / 16) as u32
        };

        let drop_step = bands.drop_step_mw.max(1);
        let next = if power_mw > power_limit_mw.saturating_add(bands.hard_overshoot_mw) {
            self.cap_holdoff_ticks = BOOST3_CAP_HOLDOFF_TICKS;
            self.ramp_up_div = 0;
            if cur > rated {
                rated.min(cap)
            } else {
                let over_mw = power_mw - power_limit_mw;
                let drop_bins = ((over_mw / drop_step) as usize).clamp(4, 8);
                cur.saturating_sub(drop_bins).max(backoff_floor).min(cap)
            }
        } else if power_mw > power_limit_mw {
            self.cap_holdoff_ticks = BOOST3_CAP_HOLDOFF_TICKS;
            self.ramp_up_div = 0;
            let over_mw = power_mw - power_limit_mw;
            let drop_bins = ((over_mw / drop_step) as usize).clamp(2, 6);
            cur.saturating_sub(drop_bins).max(backoff_floor).min(cap)
        } else if temp_c >= thermal_target_c as i32 {
            self.cap_holdoff_ticks = self.cap_holdoff_ticks.max(BOOST3_SOFT_HOLDOFF_TICKS);
            self.ramp_up_div = 0;
            cur.saturating_sub(2).max(backoff_floor).min(cap)
        } else if power_mw > power_limit_mw.saturating_sub(bands.soft_brake_margin_mw)
            && cur > floor
        {
            // Proactive 1-bin soft brake near the power cap to catch rising prefill bursts.
            self.cap_holdoff_ticks = self.cap_holdoff_ticks.max(BOOST3_SOFT_HOLDOFF_TICKS);
            self.ramp_up_div = 0;
            cur.saturating_sub(1).max(backoff_floor).min(cap)
        } else if cur > cap {
            cap
        } else if power_mw > power_limit_mw.saturating_sub(bands.deadband_margin_mw) {
            // Hysteresis deadband near the cap: hold steady without stepping up
            // (including when `cur < floor`, so a below-floor point near the cap never jumps).
            self.cap_holdoff_ticks = self.cap_holdoff_ticks.max(BOOST3_DEADBAND_HOLDOFF_TICKS);
            self.ramp_up_div = 0;
            cur
        } else if !self.in_recovery
            && temp_c <= thermal_target_c.saturating_sub(2) as i32
            && cur < cap
        {
            if self.cap_holdoff_ticks > 0 {
                self.cap_holdoff_ticks -= 1;
                cur
            } else {
                let headroom = power_limit_mw - power_mw;
                let ema_headroom = power_limit_mw.saturating_sub(self.ema_power_mw);
                let step_up = if headroom >= bands.fast_ramp_headroom_mw
                    && ema_headroom >= bands.fast_ramp_headroom_mw
                {
                    // Decode / light load: crisp +2 bins per 25 ms tick.
                    self.ramp_up_div = 0;
                    2
                } else if ema_headroom < bands.heavy_ema_headroom_mw {
                    // Sustained heavy prefill: damped +1 bin every 8 ticks (200 ms)
                    // so clocks hold calmly across GEMM<->attention pauses instead of slamming back to peak.
                    self.ramp_up_div = self.ramp_up_div.wrapping_add(1);
                    if self.ramp_up_div & 7 == 1 {
                        1
                    } else {
                        0
                    }
                } else {
                    self.ramp_up_div = self.ramp_up_div.wrapping_add(1);
                    if self.ramp_up_div & 1 == 1 {
                        1
                    } else {
                        0
                    }
                };
                cur.saturating_add(step_up).min(cap)
            }
        } else {
            cur
        };

        let (power_limit_unmet, power_limit_unmet_entered) = self.update_power_limit_unmet(
            cur <= floor && next == backoff_floor && power_mw > power_limit_mw,
        );

        self.current_idx = next;
        Boost3StepOutcome {
            target_idx: next,
            fail_closed: false,
            latched: false,
            newly_latched: false,
            recovered,
            power_limit_unmet,
            power_limit_unmet_entered,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn step_checked(
        &mut self,
        temp_c: Option<i32>,
        power_mw: Option<u32>,
        fault: Boost3FaultKind,
        ladder_len: usize,
        cap_idx: usize,
        power_limit_mw: u32,
        thermal_target_c: u32,
        thermal_denied: bool,
    ) -> Boost3StepOutcome {
        self.step_with_floor(
            temp_c,
            power_mw,
            fault,
            ladder_len,
            0,
            0,
            cap_idx,
            power_limit_mw,
            thermal_target_c,
            thermal_denied,
        )
    }

    /// Advance one Boost 3.0 tick and return the target ladder index (`0` = rated boost).
    #[allow(clippy::too_many_arguments)]
    pub fn step(
        &mut self,
        temp_c: Option<i32>,
        power_mw: Option<u32>,
        ladder_len: usize,
        cap_idx: usize,
        power_limit_mw: u32,
        thermal_target_c: u32,
        thermal_denied: bool,
    ) -> usize {
        self.step_checked(
            temp_c,
            power_mw,
            Boost3FaultKind::None,
            ladder_len,
            cap_idx,
            power_limit_mw,
            thermal_target_c,
            thermal_denied,
        )
        .target_idx
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    #[test]
    fn faults_count_while_the_ladder_has_one_point_or_boost_is_thermally_denied() {
        for (ladder_len, thermal_denied) in [(1, false), (6, true)] {
            let mut gov = Boost3Governor::new();
            gov.reset_at(0);
            let step = |gov: &mut Boost3Governor, fault| {
                gov.step_with_floor(
                    Some(70),
                    Some(200_000),
                    fault,
                    ladder_len,
                    0,
                    0,
                    ladder_len - 1,
                    250_000,
                    84,
                    thermal_denied,
                )
            };
            // A clean tick in this state is not a fault and holds the safe index.
            let clean = step(&mut gov, Boost3FaultKind::None);
            assert_eq!((clean.target_idx, clean.latched), (0, false));
            assert_eq!(gov.consecutive_failures(), 0);
            for seen in 1..BOOST3_MAX_CONSECUTIVE_FAILURES {
                let out = step(&mut gov, Boost3FaultKind::PowerRpcError);
                assert!(out.fail_closed && !out.latched);
                assert_eq!(gov.consecutive_failures(), seen);
            }
            let out = step(&mut gov, Boost3FaultKind::PowerRpcError);
            assert!(out.newly_latched && out.latched && gov.is_latched());
            assert_eq!(out.target_idx, 0);
        }
    }

    #[test]
    fn thermal_denied_valid_ticks_break_the_consecutive_fault_streak() {
        // F, V(thermal_denied), F, V, F. Both valid ticks take the early return
        // (thermal denial, or a one-point ladder). They are not faults, so the
        // three faults are not consecutive and must not latch. The session total
        // and the denial stay.
        for (ladder_len, thermal_denied) in [(6usize, true), (1, false)] {
            let mut gov = Boost3Governor::new();
            gov.reset_at(0);
            let step = |gov: &mut Boost3Governor, fault, denied: bool| {
                gov.step_with_floor(
                    Some(70),
                    Some(200_000),
                    fault,
                    ladder_len,
                    0,
                    0,
                    ladder_len - 1,
                    250_000,
                    84,
                    denied,
                )
            };

            let f1 = step(&mut gov, Boost3FaultKind::PowerRpcError, false);
            assert!(f1.fail_closed && !f1.latched);
            assert_eq!(gov.consecutive_failures(), 1);
            assert_eq!(gov.session_failures(), 1);

            let v1 = step(&mut gov, Boost3FaultKind::None, thermal_denied);
            assert_eq!(v1.fail_closed, thermal_denied);
            assert!(!v1.latched && !v1.newly_latched && !v1.recovered);
            assert_eq!(v1.target_idx, 0);
            assert_eq!(gov.consecutive_failures(), 0);
            assert_eq!(gov.session_failures(), 1);

            let f2 = step(&mut gov, Boost3FaultKind::PowerRpcError, false);
            assert!(f2.fail_closed && !f2.latched);
            assert_eq!(gov.consecutive_failures(), 1);
            assert_eq!(gov.session_failures(), 2);

            let v2 = step(&mut gov, Boost3FaultKind::None, thermal_denied);
            assert_eq!(v2.fail_closed, thermal_denied);
            assert!(!v2.latched && !v2.newly_latched && !v2.recovered);
            assert_eq!(v2.target_idx, 0);
            assert_eq!(gov.consecutive_failures(), 0);
            assert_eq!(gov.session_failures(), 2);

            let f3 = step(&mut gov, Boost3FaultKind::PowerRpcError, false);
            assert!(f3.fail_closed && !f3.latched && !f3.newly_latched);
            assert!(!gov.is_latched());
            assert_eq!(f3.target_idx, 0);
            assert_eq!(gov.consecutive_failures(), 1);
            assert_eq!(gov.session_failures(), 3);
        }
    }

    #[test]
    fn power_envelope_refuses_a_minimum_above_the_rated_cap() {
        assert_eq!(
            power_envelope_mw(125_000, 250_000, 300_000),
            Some((125_000, 250_000, 300_000))
        );
        // Rated above the cap is capped; the minimum is still inside the envelope.
        assert_eq!(
            power_envelope_mw(250_000, 280_000, 300_000),
            Some((250_000, 250_000, 300_000))
        );
        // A minimum above the cap used to be lowered to 250 W, below the table's own minimum.
        assert_eq!(power_envelope_mw(260_000, 280_000, 300_000), None);
        assert_eq!(power_envelope_mw(100_000, 250_000, 300_000), None);
        assert_eq!(power_envelope_mw(125_000, 250_000, 400_000), None);
        assert_eq!(power_envelope_mw(260_000, 250_000, 300_000), None);
    }

    #[test]
    fn scope_guard_accepts_only_gp102_1080ti() {
        assert!(gp102_boost3_in_scope(0x1320_00a1, PCI_ID_GTX_1080_TI));
        assert!(gp102_boost3_in_scope(0x1320_00a1, PCI_ID_TESLA_P40));
        assert!(!gp102_boost3_in_scope(0x1370_00a1, PCI_ID_GTX_1080_TI));
        assert!(!gp102_boost3_in_scope(0x1320_00a1, 0x1b00_10de));
        assert!(!gp102_boost3_in_scope(0x1340_00a1, 0x1b80_10de));
        assert!(!gp102_boost3_in_scope(0x1340_00a1, PCI_ID_TESLA_P4));
    }

    #[test]
    fn gp104_tesla_p4_scope_envelope_ina3221_and_low_tdp_bands() {
        // Scope guards: GP104 Tesla P4 only on arch 0x130 / impl 0x4 + 10de:1bb3.
        assert!(gp104_boost3_in_scope(0x1340_00a1, PCI_ID_TESLA_P4));
        assert!(gp10x_boost3_in_scope(0x1340_00a1, PCI_ID_TESLA_P4));
        assert!(gp10x_boost3_in_scope(0x1320_00a1, PCI_ID_TESLA_P40));
        assert!(!gp104_boost3_in_scope(0x1320_00a1, PCI_ID_TESLA_P4));
        assert!(!gp104_boost3_in_scope(0x1340_00a1, 0x1b80_10de));
        assert!(!gp10x_boost3_in_scope(0x1340_00a1, 0x1b80_10de));
        assert!(!gp10x_boost3_in_scope(0x1400_00a1, 0x1db4_10de));

        // Board-scoped power envelope: Tesla P4 accepts 60..=75 W, refuses inverted/OOB/unknown IDs.
        assert_eq!(
            power_envelope_mw_for_pci_id(PCI_ID_TESLA_P4, 60_000, 75_000, 75_000),
            Some((60_000, 75_000, 75_000))
        );
        for (min, rated, max) in [
            (59_000, 75_000, 75_000),
            (60_000, 75_000, 80_000),
            (76_000, 76_000, 76_000),
            (70_000, 65_000, 75_000),
            (60_000, 75_000, 70_000),
        ] {
            assert_eq!(
                power_envelope_mw_for_pci_id(PCI_ID_TESLA_P4, min, rated, max),
                None
            );
        }
        assert_eq!(
            power_envelope_mw_for_pci_id(PCI_ID_GTX_1080_TI, 125_000, 250_000, 300_000),
            Some((125_000, 250_000, 300_000))
        );
        assert_eq!(
            power_envelope_mw_for_pci_id(PCI_ID_TESLA_P40, 125_000, 250_000, 250_000),
            Some((125_000, 250_000, 250_000))
        );
        assert_eq!(
            power_envelope_mw_for_pci_id(0x1b80_10de, 125_000, 180_000, 216_000),
            None
        );
        assert_eq!(
            resolve_power_limit_mw(
                GP104_TESLA_P4_MIN_POWER_LIMIT_MW,
                GP104_TESLA_P4_RATED_POWER_MW,
                GP104_TESLA_P4_MAX_POWER_LIMIT_MW,
                0,
            ),
            Ok(75_000)
        );
        assert_eq!(
            resolve_power_limit_mw(
                GP104_TESLA_P4_MIN_POWER_LIMIT_MW,
                GP104_TESLA_P4_RATED_POWER_MW,
                GP104_TESLA_P4_MAX_POWER_LIMIT_MW,
                65_000,
            ),
            Ok(65_000)
        );
        for bad_pl in [59_000u32, 80_000] {
            assert_eq!(
                resolve_power_limit_mw(
                    GP104_TESLA_P4_MIN_POWER_LIMIT_MW,
                    GP104_TESLA_P4_RATED_POWER_MW,
                    GP104_TESLA_P4_MAX_POWER_LIMIT_MW,
                    bad_pl,
                ),
                Err(bad_pl)
            );
        }

        // Tesla P4 INA3221: port 2 (DCB+0x04 primary), 7-bit addr 0x40, CH0-only (INPUT_PEX12V 5 mOhm)
        // so downstream CH1 (NVVDD) / CH2 (FBVDDQ) are never double-counted; +3 W fixed PEX3V3 rail.
        assert_eq!(GP104_TESLA_P4_INA3221.validated_channels(), Ok((0x1, 1)));
        let mut i2c_buf = std::vec![0u8; PMGR_I2C_DEVICE_BYTES];
        serialize_pmgr_i2c_device_group(GP104_TESLA_P4_INA3221, &mut i2c_buf).unwrap();
        assert_eq!(i2c_buf[0x10], 0x4e);
        assert_eq!(le::idx::u16(&i2c_buf, 0x16), 0x80); // 7-bit 0x40 << 1
        assert_eq!(le::idx::u32(&i2c_buf, 0x18), 0x0000_0c28);
        assert_eq!(le::idx::u32(&i2c_buf, 0x1c), 2); // physical PMGR I2C port 2
        let mut dev_buf = std::vec![0u8; PMGR_PWR_DEVICE_BYTES];
        serialize_pmgr_pwr_device_group(GP104_TESLA_P4_INA3221, &mut dev_buf).unwrap();
        assert_eq!(le::idx::u16(&dev_buf, 0x20 + 0x10), 0x0500); // CH0 = 5.0 mOhm
        assert_eq!(le::idx::u16(&dev_buf, 0x20 + 0x12), 0); // CH1 disabled
        assert_eq!(le::idx::u16(&dev_buf, 0x20 + 0x14), 0); // CH2 disabled
        let mut ch_buf = std::vec![0u8; PMGR_PWR_CHANNEL_BYTES];
        serialize_pmgr_pwr_channel_group(GP104_TESLA_P4_INA3221, &mut ch_buf).unwrap();
        assert_eq!(le::idx::u32(&ch_buf, 0x04), 1);
        assert_eq!(le::idx::u32(&ch_buf, 0x08), 0x1);
        let mut req_buf = std::vec![0u8; PMGR_PWR_CHANNEL_STATUS_BYTES];
        init_pmgr_channel_status_request(GP104_TESLA_P4_INA3221, &mut req_buf).unwrap();
        assert_eq!(le::idx::u32(&req_buf, 0x08), 0x1);
        let mut status = std::vec![0u8; PMGR_PWR_CHANNEL_STATUS_BYTES];
        // CH0 INPUT_PEX12V = 21.81 W @ 12.1 V; CH1/CH2 downstream rails are ignored.
        le::idx::put_u32(&mut status, 0x10 + 0x0c, 21_810);
        le::idx::put_u32(&mut status, 0x10 + 0x14, 12_100_000);
        le::idx::put_u32(&mut status, 0x10 + 0x60 + 0x0c, 18_000);
        let pex12v_mw = parse_pmgr_channel_status_mw(GP104_TESLA_P4_INA3221, &status).unwrap();
        assert_eq!(tesla_p4_total_power_mw(pex12v_mw), 24_810);
        assert_eq!(tesla_p4_total_power_mw(u32::MAX), u32::MAX);

        // Board classification, band selection, and 75 W / 60 W Tesla P4 governor dynamics.
        assert_eq!(
            Boost3Board::for_pci_id(PCI_ID_TESLA_P4),
            Some(Boost3Board::TeslaP4)
        );
        assert_eq!(
            Boost3Board::for_pci_id(PCI_ID_GTX_1080_TI),
            Some(Boost3Board::Gp102)
        );
        assert_eq!(
            Boost3Board::for_pci_id(PCI_ID_TESLA_P40),
            Some(Boost3Board::Gp102)
        );
        assert_eq!(Boost3Board::for_pci_id(0x1b80_10de), None);
        let p4_bands = Boost3PowerBands::for_pci_id(PCI_ID_TESLA_P4).unwrap();
        assert_eq!(p4_bands, Boost3PowerBands::TESLA_P4);
        assert_eq!(
            Boost3PowerBands::for_pci_id(PCI_ID_GTX_1080_TI),
            Some(Boost3PowerBands::GP102)
        );
        assert_eq!(
            Boost3PowerBands::for_pci_id(PCI_ID_TESLA_P40),
            Some(Boost3PowerBands::GP102)
        );
        assert_eq!(Boost3PowerBands::for_pci_id(0x1b80_10de), None);

        let mut gov = Boost3Governor::new();
        gov.reset_at(10);
        // Light load (25 W vs 75 W cap -> 50 W headroom >= 20 W): crisp +2 bins/tick.
        assert_eq!(
            gov.step_with_floor_and_bands(
                Some(55),
                Some(25_000),
                Boost3FaultKind::None,
                40,
                10,
                0,
                39,
                75_000,
                84,
                false,
                p4_bands,
            )
            .target_idx,
            12
        );
        // Deadband (71 W > 75 - 5 W): holds steady at 12 without stepping up.
        assert_eq!(
            gov.step_with_floor_and_bands(
                Some(65),
                Some(71_000),
                Boost3FaultKind::None,
                40,
                10,
                0,
                39,
                75_000,
                84,
                false,
                p4_bands,
            )
            .target_idx,
            12
        );
        // Soft brake (74 W > 75 - 2 W): proactive -1 bin to 11.
        assert_eq!(
            gov.step_with_floor_and_bands(
                Some(68),
                Some(74_000),
                Boost3FaultKind::None,
                40,
                10,
                0,
                39,
                75_000,
                84,
                false,
                p4_bands,
            )
            .target_idx,
            11
        );
        // Moderate overshoot (78 W -> +3 W / 1 W step = 3 bins): drops to 8.
        assert_eq!(
            gov.step_with_floor_and_bands(
                Some(70),
                Some(78_000),
                Boost3FaultKind::None,
                40,
                10,
                0,
                39,
                75_000,
                84,
                false,
                p4_bands,
            )
            .target_idx,
            8
        );
        // Severe overshoot (> 75 + 15 W) above rated snaps back to rated (10); at/below rated trims 4..=8 bins.
        gov.rebase(25);
        assert_eq!(
            gov.step_with_floor_and_bands(
                Some(72),
                Some(91_000),
                Boost3FaultKind::None,
                40,
                10,
                0,
                39,
                75_000,
                84,
                false,
                p4_bands,
            )
            .target_idx,
            10
        );
        assert_eq!(
            gov.step_with_floor_and_bands(
                Some(72),
                Some(91_000),
                Boost3FaultKind::None,
                40,
                10,
                0,
                39,
                75_000,
                84,
                false,
                p4_bands,
            )
            .target_idx,
            2
        );
        // Exact 20 W headroom boundary (55 W vs 75 W cap): still takes crisp +2 bins/tick.
        let mut exact20 = Boost3Governor::new();
        exact20.reset_at(10);
        assert_eq!(
            exact20
                .step_with_floor_and_bands(
                    Some(60),
                    Some(55_000),
                    Boost3FaultKind::None,
                    40,
                    10,
                    0,
                    39,
                    75_000,
                    84,
                    false,
                    p4_bands,
                )
                .target_idx,
            12
        );
        // Exact 15 W headroom boundary (60 W vs 75 W cap): medium +1 bin / 2 ticks (not heavy 1/8).
        let mut exact15 = Boost3Governor::new();
        exact15.reset_at(10);
        let e15_steps: std::vec::Vec<usize> = (0..3)
            .map(|_| {
                exact15
                    .step_with_floor_and_bands(
                        Some(60),
                        Some(60_000),
                        Boost3FaultKind::None,
                        40,
                        10,
                        0,
                        39,
                        75_000,
                        84,
                        false,
                        p4_bands,
                    )
                    .target_idx
            })
            .collect();
        assert_eq!(e15_steps, [11, 11, 12]);
        // Medium headroom (58 W vs 75 W cap -> 17 W headroom, EMA >= 15 W): +1 bin every 2 ticks.
        let mut med = Boost3Governor::new();
        med.reset_at(10);
        let t1 = med
            .step_with_floor_and_bands(
                Some(60),
                Some(58_000),
                Boost3FaultKind::None,
                40,
                10,
                0,
                39,
                75_000,
                84,
                false,
                p4_bands,
            )
            .target_idx;
        let t2 = med
            .step_with_floor_and_bands(
                Some(60),
                Some(58_000),
                Boost3FaultKind::None,
                40,
                10,
                0,
                39,
                75_000,
                84,
                false,
                p4_bands,
            )
            .target_idx;
        assert_eq!((t1, t2), (11, 11));
        // Heavy load EMA damping (65 W vs 75 W cap -> EMA headroom 10 W < 15 W): +1 bin / 8 ticks.
        let mut heavy = Boost3Governor::new();
        heavy.reset_at(10);
        let mut steps = std::vec::Vec::new();
        for _ in 0..9 {
            steps.push(
                heavy
                    .step_with_floor_and_bands(
                        Some(65),
                        Some(65_000),
                        Boost3FaultKind::None,
                        40,
                        10,
                        0,
                        39,
                        75_000,
                        84,
                        false,
                        p4_bands,
                    )
                    .target_idx,
            );
        }
        assert_eq!(steps, [11, 11, 11, 11, 11, 11, 11, 11, 12]);
        // 60 W user power-cap dynamics: 57 W inside 5 W deadband holds; 62 W trims by 2 bins.
        let mut pl60 = Boost3Governor::new();
        pl60.reset_at(10);
        assert_eq!(
            pl60.step_with_floor_and_bands(
                Some(60),
                Some(57_000),
                Boost3FaultKind::None,
                40,
                10,
                0,
                39,
                60_000,
                84,
                false,
                p4_bands,
            )
            .target_idx,
            10
        );
        assert_eq!(
            pl60.step_with_floor_and_bands(
                Some(60),
                Some(62_000),
                Boost3FaultKind::None,
                40,
                10,
                0,
                39,
                60_000,
                84,
                false,
                p4_bands,
            )
            .target_idx,
            8
        );
        // Defensive zero drop_step_mw must never divide by zero.
        let zero_step = Boost3PowerBands {
            drop_step_mw: 0,
            ..p4_bands
        };
        gov.reset_at(10);
        assert_eq!(
            gov.step_with_floor_and_bands(
                Some(72),
                Some(76_000),
                Boost3FaultKind::None,
                40,
                10,
                0,
                39,
                75_000,
                84,
                false,
                zero_step,
            )
            .target_idx,
            4
        );
    }

    #[test]
    fn clk_load_fll_and_vfe_monitor_rpcs_match_traced_layout() {
        let fll = build_clk_load_fll_rpc();
        assert_eq!(fll[1], 0x0d);
        assert_eq!(fll[2], 0x0a);
        assert_eq!(fll[0x10], 4);
        assert_eq!(fll[0x14], 4);

        let mut set_buf = [0xffu8; VFE_MONITOR_SET_BYTES];
        init_vfe_monitor_set_rpc(&mut set_buf, 0);
        assert_eq!(set_buf[1], 0x13);
        assert_eq!(set_buf[2], 0x0d);
        assert_eq!(
            u32::from_le_bytes(set_buf[0x10..0x14].try_into().unwrap()),
            1
        );
        assert_eq!(set_buf[0x14], 0);
        assert_eq!(set_buf[0x17], 2);

        let mut get_buf = [0xffu8; VFE_MONITOR_GET_BYTES];
        init_vfe_monitor_get_rpc(&mut get_buf);
        assert_eq!(get_buf[1], 0x13);
        assert_eq!(get_buf[2], 0x0e);
        assert_eq!(
            u32::from_le_bytes(get_buf[0x50..0x54].try_into().unwrap()),
            1
        );

        // Simulate mmiotrace L809692 reply: 0x00104ece = 1,068,750 uV.
        get_buf[0x10..0x14].copy_from_slice(&0x0010_4eceu32.to_le_bytes());
        assert_eq!(parse_vfe_monitor_get_uv(&get_buf), Some(1_068_750));

        // Higher-than-stock voltage is clamped to MAX_BOOST3_VOLTAGE_UV.
        get_buf[0x10..0x14].copy_from_slice(&1_093_750u32.to_le_bytes());
        assert_eq!(
            parse_vfe_monitor_get_uv(&get_buf),
            Some(MAX_BOOST3_VOLTAGE_UV)
        );

        // Out-of-range values fail closed.
        get_buf[0x10..0x14].copy_from_slice(&500_000u32.to_le_bytes());
        assert_eq!(parse_vfe_monitor_get_uv(&get_buf), None);
        get_buf[0x10..0x14].copy_from_slice(&1_500_000u32.to_le_bytes());
        assert_eq!(parse_vfe_monitor_get_uv(&get_buf), None);
    }

    #[test]
    fn governor_ramps_caps_power_thermal_and_fails_closed() {
        let mut gov = Boost3Governor::new();
        // Light compute (120 W, 48 C): ramps +2 bins per 25 ms tick up to cap 20.
        for step in 1..=10 {
            assert_eq!(
                gov.step(Some(48), Some(120_000), 25, 20, 250_000, 84, false),
                step * 2
            );
        }
        // Deadband (245 W, 60 C): holds 20.
        assert_eq!(
            gov.step(Some(60), Some(245_000), 25, 20, 250_000, 84, false),
            20
        );
        // Proactive soft brake (249 W, within 2 W of cap): trims 1 bin to 19.
        assert_eq!(
            gov.step(Some(60), Some(249_000), 25, 20, 250_000, 84, false),
            19
        );
        // Power overshoot (268 W = +18 W -> drop 18/3 = 6 bins -> 13).
        assert_eq!(
            gov.step(Some(60), Some(268_000), 25, 20, 250_000, 84, false),
            13
        );
        // V_rel(T) lowers cap from 20 to 12 -> clamps immediately to 12.
        assert_eq!(
            gov.step(Some(70), Some(200_000), 25, 12, 250_000, 84, false),
            12
        );
        // Thermal target reached (84 C) -> drops 2 bins.
        assert_eq!(
            gov.step(Some(84), Some(200_000), 25, 12, 250_000, 84, false),
            10
        );
        // Moderate power overshoot (274 W = +24 W -> drop 6 bins -> 4), no cliff to rated.
        assert_eq!(
            gov.step(Some(70), Some(274_000), 25, 12, 250_000, 84, false),
            4
        );
        // Severe emergency power spike (> 300 W) -> drops straight to rated boost (0).
        assert_eq!(
            gov.step(Some(70), Some(305_000), 25, 14, 250_000, 84, false),
            0
        );
        // Post-cap holdoff holds rated for BOOST3_CAP_HOLDOFF_TICKS, then resumes +2 bins/tick.
        for _ in 0..BOOST3_CAP_HOLDOFF_TICKS {
            assert_eq!(
                gov.step(Some(50), Some(120_000), 25, 20, 250_000, 84, false),
                0
            );
        }
        assert_eq!(
            gov.step(Some(50), Some(120_000), 25, 20, 250_000, 84, false),
            2
        );
        assert_eq!(
            gov.step(Some(50), Some(120_000), 25, 20, 250_000, 84, true),
            0
        );
        assert_eq!(
            gov.step(Some(50), Some(120_000), 25, 20, 250_000, 84, false),
            2
        );
        assert_eq!(gov.step(Some(50), None, 25, 20, 250_000, 84, false), 0);
        // Recovery requires BOOST3_RECOVERY_GOOD_SAMPLES consecutive valid readings before boosting again.
        assert_eq!(
            gov.step(Some(50), Some(120_000), 25, 20, 250_000, 84, false),
            0
        );
        assert_eq!(
            gov.step(Some(50), Some(120_000), 25, 20, 250_000, 84, false),
            2
        );
        assert_eq!(gov.step(None, Some(120_000), 25, 20, 250_000, 84, false), 0);
    }

    #[test]
    fn governor_fail_closed_power_rpc_implausible_repeated_and_recovery() {
        let mut gov = Boost3Governor::new();
        // Ramp to boosted bin 4.
        assert_eq!(
            gov.step_checked(
                Some(55),
                Some(140_000),
                Boost3FaultKind::None,
                25,
                20,
                250_000,
                84,
                false
            )
            .target_idx,
            2
        );
        assert_eq!(
            gov.step_checked(
                Some(55),
                Some(140_000),
                Boost3FaultKind::None,
                25,
                20,
                250_000,
                84,
                false
            )
            .target_idx,
            4
        );

        // Single PMGR RPC failure -> drops immediately to rated (0), not latched yet.
        let r1 = gov.step_checked(
            Some(55),
            None,
            Boost3FaultKind::PowerRpcError,
            25,
            20,
            250_000,
            84,
            false,
        );
        assert_eq!(r1.target_idx, 0);
        assert!(r1.fail_closed);
        assert!(!r1.latched);
        assert_eq!(gov.consecutive_failures(), 1);
        assert_eq!(gov.session_failures(), 1);

        // 1st valid reading holds rated while confirming recovery; 2nd resumes boosting.
        let rec1 = gov.step_checked(
            Some(55),
            Some(140_000),
            Boost3FaultKind::None,
            25,
            20,
            250_000,
            84,
            false,
        );
        assert_eq!(rec1.target_idx, 0);
        assert!(!rec1.fail_closed);
        assert!(!rec1.recovered);
        let rec2 = gov.step_checked(
            Some(55),
            Some(140_000),
            Boost3FaultKind::None,
            25,
            20,
            250_000,
            84,
            false,
        );
        assert_eq!(rec2.target_idx, 2);
        assert!(rec2.recovered);
        assert!(!rec2.latched);

        // Implausible power reading (None) -> immediate drop to rated (0).
        let imp = gov.step_checked(
            Some(58),
            None,
            Boost3FaultKind::PowerImplausible,
            25,
            20,
            250_000,
            84,
            false,
        );
        assert_eq!(imp.target_idx, 0);
        assert!(imp.fail_closed);
        assert!(!imp.latched);

        // Consecutive failures reach BOOST3_MAX_CONSECUTIVE_FAILURES -> latches context at rated.
        let f2 = gov.step_checked(
            Some(58),
            None,
            Boost3FaultKind::PowerRpcError,
            25,
            20,
            250_000,
            84,
            false,
        );
        assert!(!f2.latched);
        let f3 = gov.step_checked(
            Some(58),
            None,
            Boost3FaultKind::PowerRpcError,
            25,
            20,
            250_000,
            84,
            false,
        );
        assert_eq!(f3.target_idx, 0);
        assert!(f3.latched);
        assert!(f3.newly_latched);
        assert!(gov.is_latched());

        // Even with subsequent valid readings, stays strictly rated until context close (reset).
        for _ in 0..5 {
            let held = gov.step_checked(
                Some(50),
                Some(120_000),
                Boost3FaultKind::None,
                25,
                20,
                250_000,
                84,
                false,
            );
            assert_eq!(held.target_idx, 0);
            assert!(held.latched);
            assert!(!held.newly_latched);
        }

        // Context close resets the per-context latch.
        gov.reset();
        assert!(!gov.is_latched());
        assert_eq!(gov.session_failures(), 0);
        assert_eq!(
            gov.step_checked(
                Some(50),
                Some(120_000),
                Boost3FaultKind::None,
                25,
                20,
                250_000,
                84,
                false
            )
            .target_idx,
            2
        );
    }

    #[test]
    fn governor_latches_on_flapping_session_failures_and_transition_error() {
        let mut gov = Boost3Governor::new();
        // Alternating fail / good / good never hits 3 consecutive, but hits BOOST3_MAX_SESSION_FAILURES (5).
        for n in 1..=BOOST3_MAX_SESSION_FAILURES {
            let out = gov.step_checked(
                Some(55),
                None,
                Boost3FaultKind::PowerRpcError,
                25,
                20,
                250_000,
                84,
                false,
            );
            assert_eq!(out.target_idx, 0);
            if n < BOOST3_MAX_SESSION_FAILURES {
                assert!(!out.latched);
                // One good reading resets consecutive_failures, holds rated.
                let g = gov.step_checked(
                    Some(55),
                    Some(130_000),
                    Boost3FaultKind::None,
                    25,
                    20,
                    250_000,
                    84,
                    false,
                );
                assert_eq!(g.target_idx, 0);
            } else {
                assert!(out.latched);
                assert!(out.newly_latched);
            }
        }
        assert!(gov.is_latched());

        // Transition error (e.g. RPC 0x56) immediately latches context at rated.
        gov.reset();
        assert_eq!(
            gov.step(Some(50), Some(120_000), 25, 20, 250_000, 84, false),
            2
        );
        gov.record_transition_failure();
        assert!(gov.is_latched());
        assert_eq!(gov.current_idx(), 0);
        assert_eq!(
            gov.step(Some(50), Some(120_000), 25, 20, 250_000, 84, false),
            0
        );
    }

    #[test]
    fn parse_pmgr_channel_status_rejects_implausible_values() {
        let cfg = Ina3221Config {
            port: 2,
            addr_7bit: 0x40,
            shunt_mohm: [5, 5, 5],
        };
        let mut status = std::vec![0u8; PMGR_PWR_CHANNEL_STATUS_BYTES];
        init_pmgr_channel_status_request(cfg, &mut status).unwrap();
        // Zero power + zero voltage -> None.
        assert_eq!(parse_pmgr_channel_status_mw(cfg, &status), None);

        // Initialize all 3 enabled channels to valid 12 V so power-bound assertions test the
        // 5..=500 W bounds independently of bus-voltage validation.
        for ch in 0..3 {
            let base = 0x10 + ch * 0x60;
            status[base + 0x14..base + 0x18].copy_from_slice(&12_000_000u32.to_le_bytes());
        }
        // Valid bus voltages (12 V on all rails) but 0 W total -> None (below 5 W floor).
        assert_eq!(parse_pmgr_channel_status_mw(cfg, &status), None);

        // Implausibly high power (600 W) with valid 12 V on all rails -> None.
        status[0x10 + 0x0c..0x10 + 0x10].copy_from_slice(&600_000u32.to_le_bytes());
        assert_eq!(parse_pmgr_channel_status_mw(cfg, &status), None);

        // Plausible power (150 W) but bogus bus voltage (3 V on ch0) -> None.
        status[0x10 + 0x0c..0x10 + 0x10].copy_from_slice(&150_000u32.to_le_bytes());
        status[0x10 + 0x14..0x10 + 0x18].copy_from_slice(&3_000_000u32.to_le_bytes());
        assert_eq!(parse_pmgr_channel_status_mw(cfg, &status), None);

        // Only 1 of 3 enabled channels reporting 12 V (other two zeroed) -> None (incomplete telemetry).
        status[0x10 + 0x14..0x10 + 0x18].copy_from_slice(&12_000_000u32.to_le_bytes());
        for ch in 1..3 {
            let base = 0x10 + ch * 0x60;
            status[base + 0x14..base + 0x18].copy_from_slice(&0u32.to_le_bytes());
        }
        assert_eq!(parse_pmgr_channel_status_mw(cfg, &status), None);

        // All 3 enabled channels reporting valid 12 V bus voltage + plausible total power -> Some(150_000).
        for ch in 1..3 {
            let base = 0x10 + ch * 0x60;
            status[base + 0x14..base + 0x18].copy_from_slice(&12_000_000u32.to_le_bytes());
        }
        assert_eq!(parse_pmgr_channel_status_mw(cfg, &status), Some(150_000));
    }

    #[test]
    fn ina3221_rejects_unrepresentable_shunts_consistently() {
        let bad_hi = Ina3221Config {
            port: 2,
            addr_7bit: 0x40,
            shunt_mohm: [5, 256, 5],
        };
        let bad_empty = Ina3221Config {
            port: 2,
            addr_7bit: 0x40,
            shunt_mohm: [0, 0, 0],
        };
        let mut pdev = std::vec![0u8; PMGR_PWR_DEVICE_BYTES];
        let mut pch = std::vec![0u8; PMGR_PWR_CHANNEL_BYTES];
        let mut st = std::vec![0u8; PMGR_PWR_CHANNEL_STATUS_BYTES];
        for cfg in [bad_hi, bad_empty] {
            assert_eq!(cfg.validated_channels(), Err(NvStatus::INVALID_ARGUMENT));
            assert_eq!(
                serialize_pmgr_pwr_device_group(cfg, &mut pdev),
                Err(NvStatus::INVALID_ARGUMENT)
            );
            assert_eq!(
                serialize_pmgr_pwr_channel_group(cfg, &mut pch),
                Err(NvStatus::INVALID_ARGUMENT)
            );
            assert_eq!(
                init_pmgr_channel_status_request(cfg, &mut st),
                Err(NvStatus::INVALID_ARGUMENT)
            );
            assert_eq!(parse_pmgr_channel_status_mw(cfg, &st), None);
        }
    }

    #[test]
    fn interleaved_clear_and_reclaim_never_leaks_other_gpu_telemetry() {
        let table = Gp10xTelemetryTable::new();
        assert!(table.publish_power_volt(0x01, 950_000, 120_000, 250_000, 100));
        assert!(table.publish_vid_calibration(0x01, 113, 600_000, 450_000));

        let snap = table.snapshot_between(0x01, 200, || {
            table.clear(0x01);
            assert!(table.publish_power_volt(0x02, 1_050_000, 240_000, 250_000, 200));
            assert!(table.publish_vid_calibration(0x02, 113, 650_000, 500_000));
        });
        assert_eq!(snap, Gp10xTelemetrySnapshot::default());
        let b = table.snapshot(0x02, 200);
        assert_eq!(b.power_mw, 240_000);
        assert_eq!(b.vid_base_uv, 650_000);
    }

    #[test]
    fn interleaved_vid_republish_with_same_period_rejects_torn_calibration() {
        let table = Gp10xTelemetryTable::new();
        assert!(table.publish_vid_calibration(0x01, 113, 600_000, 450_000));

        let mut mid = (0u32, 0u32, 0u32);
        assert!(
            table.publish_vid_calibration_between(0x01, 113, 700_000, 520_000, |slot| {
                mid = Gp10xTelemetryTable::read_vid(slot);
            })
        );
        assert_eq!(mid, (0, 0, 0));

        let after = table.snapshot(0x01, 0);
        assert_eq!(
            (after.vid_period, after.vid_base_uv, after.vid_scale_uv),
            (113, 700_000, 520_000)
        );
    }

    #[test]
    fn pmgr_ina3221_serialization_and_status_parsing() {
        let cfg = Ina3221Config {
            port: 2,
            addr_7bit: 0x40,
            shunt_mohm: [5, 5, 5],
        };
        let mut i2c = std::vec![0u8; PMGR_I2C_DEVICE_BYTES];
        serialize_pmgr_i2c_device_group(cfg, &mut i2c).unwrap();
        // Exact match to stock mmiotrace L754551 (+0x00..+0x20).
        assert_eq!(
            &i2c[0x00..0x20],
            &[
                0x01, 0xff, 0x2a, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x00, 0x4e, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80, 0x00, 0x28, 0x0c, 0x00, 0x00,
                0x02, 0x00, 0x00, 0x00,
            ]
        );

        let mut pdev = std::vec![0u8; PMGR_PWR_DEVICE_BYTES];
        serialize_pmgr_pwr_device_group(cfg, &mut pdev).unwrap();
        // Entry 0 (+0x20..+0x48) matches stock mmiotrace L759629 INA3221 bytes.
        assert_eq!(
            &pdev[0x20..0x48],
            &[
                0x4e, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x01, 0x00, 0x00, 0x05, 0x01, 0x00, 0x00, 0x05, 0x01, 0x00, 0x00, 0x05, 0x07, 0x74,
                0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00,
            ]
        );

        let mut pch = std::vec![0u8; PMGR_PWR_CHANNEL_BYTES];
        serialize_pmgr_pwr_channel_group(cfg, &mut pch).unwrap();
        assert_eq!(pch[0x02], PMGR_CLASS_PWR_CHANNEL);
        assert_eq!(pch[0x08], 0x07);
        assert_eq!(le::get::u16(&pch, 0x12), Some(20));
        assert_eq!(pch[0x30], 0x03);
        assert_eq!(pch[0x30 + 0x31], 0);
        assert_eq!(pch[0x30 + 0x150 + 0x31], 1);
        assert_eq!(pch[0x30 + 2 * 0x150 + 0x31], 2);
        assert_eq!(&pch[0x2a30..0x2a34], &[0x01, 0xff, 0xff, 0x00]);

        let mut status = std::vec![0u8; PMGR_PWR_CHANNEL_STATUS_BYTES];
        init_pmgr_channel_status_request(cfg, &mut status).unwrap();
        assert_eq!(parse_pmgr_channel_status_mw(cfg, &status), None);
        for (ch, (mw, uv)) in [
            (4_889u32, 11_984_000u32),
            (4_314, 11_984_000),
            (12_734, 11_968_000),
        ]
        .into_iter()
        .enumerate()
        {
            let base = 0x10 + ch * 0x60;
            status[base + 0x0c..base + 0x10].copy_from_slice(&mw.to_le_bytes());
            status[base + 0x14..base + 0x18].copy_from_slice(&uv.to_le_bytes());
        }
        assert_eq!(parse_pmgr_channel_status_mw(cfg, &status), Some(21_937));
    }

    #[test]
    fn two_simulated_adapters_isolate_telemetry_and_vid_calibration() {
        const NOW: u64 = 50_000_000_000;
        let table = Gp10xTelemetryTable::new();
        let gpu0 = 0x0000_0100; // 0000:01:00.0
        let gpu1 = 0x0000_0200; // 0000:02:00.0

        assert!(table.publish_vid_calibration(gpu0, 113, 450_000, 625_000));
        assert!(table.publish_vid_calibration(gpu1, 120, 500_000, 700_000));
        assert!(table.publish_power_volt(gpu0, 1_062_500, 248_000, 250_000, NOW));
        assert!(table.publish_power_volt(gpu1, 843_750, 95_000, 0, NOW));

        let s0 = table.snapshot(gpu0, NOW);
        let s1 = table.snapshot(gpu1, NOW);
        assert_eq!(
            s0,
            Gp10xTelemetrySnapshot {
                power_mw: 248_000,
                volt_uv: 1_062_500,
                boost3_active: true,
                vid_period: 113,
                vid_base_uv: 450_000,
                vid_scale_uv: 625_000,
            }
        );
        assert_eq!(
            s1,
            Gp10xTelemetrySnapshot {
                power_mw: 95_000,
                volt_uv: 843_750,
                boost3_active: false,
                vid_period: 120,
                vid_base_uv: 500_000,
                vid_scale_uv: 700_000,
            }
        );

        // Clearing gpu0 (runtime stop/unbind) must not disturb gpu1.
        table.clear(gpu0);
        assert_eq!(table.snapshot(gpu0, NOW), Gp10xTelemetrySnapshot::default());
        assert_eq!(table.snapshot(gpu1, NOW), s1);

        // Updating gpu0 again after clear reuses its slot without disturbing gpu1.
        assert!(table.publish_power_volt(gpu0, 900_000, 120_000, 250_000, NOW));
        assert_eq!(table.snapshot(gpu0, NOW).power_mw, 120_000);
        assert_eq!(table.snapshot(gpu1, NOW), s1);
        assert_eq!(
            table.snapshot(u32::MAX, NOW),
            Gp10xTelemetrySnapshot::default()
        );
    }

    #[test]
    fn a_stopped_gpu_gives_its_telemetry_slot_back() {
        let table = Gp10xTelemetryTable::new();
        // More PCI locations than slots, one runtime at a time (hot-plug renumbering).
        for gpu in 0..(MAX_GP10X_TELEMETRY_GPUS as u32 + 8) {
            let gpu_id = (gpu + 1) << 8;
            assert!(table.publish_vid_calibration(gpu_id, 113, 450_000, 625_000));
            assert!(table.publish_power_volt(gpu_id, 843_750, 61_000, 250_000, 1));
            assert_eq!(table.snapshot(gpu_id, 1).power_mw, 61_000);
            table.clear(gpu_id);
            assert_eq!(table.snapshot(gpu_id, 1), Gp10xTelemetrySnapshot::default());
        }
        // Live GPUs still fill the table and the next one is refused, as before.
        for gpu in 0..MAX_GP10X_TELEMETRY_GPUS as u32 {
            assert!(table.publish_power_volt((gpu + 1) << 8, 843_750, 61_000, 0, 1));
        }
        assert!(!table.publish_power_volt(0x00ff_0000, 843_750, 61_000, 0, 1));
    }

    #[test]
    fn a_power_sample_nobody_refreshes_stops_reading_as_current() {
        const T0: u64 = 50_000_000_000;
        let table = Gp10xTelemetryTable::new();
        let gpu = 0x0000_0100;
        assert!(table.publish_power_volt(gpu, 843_750, 61_000, 250_000, T0));
        assert_eq!(table.snapshot(gpu, T0).power_mw, 61_000);
        assert_eq!(
            table.snapshot(gpu, T0 + POWER_SAMPLE_MAX_AGE_NS).power_mw,
            61_000
        );
        // Sampling stopped (latch, dead transport): the on-demand reader gets no sample.
        let stale = table.snapshot(gpu, T0 + POWER_SAMPLE_MAX_AGE_NS + 1);
        assert_eq!(stale.power_mw, 0);
        assert_eq!(stale.volt_uv, 843_750);
        // A new sample is current again.
        assert!(table.publish_power_volt(gpu, 843_750, 63_000, 250_000, T0 + 9_000_000_000));
        assert_eq!(table.snapshot(gpu, T0 + 9_500_000_000).power_mw, 63_000);
    }

    #[test]
    fn slow_transition_then_snapshot_past_max_age_reads_0() {
        const T0: u64 = 50_000_000_000;
        let table = Gp10xTelemetryTable::new();
        let gpu = 0x0000_0100;
        assert!(table.publish_power_volt(gpu, 843_750, 61_000, 250_000, T0));
        // Inside the sample's life the new rail is published and the acquired power stays.
        assert!(table.publish_transition_volt(gpu, 900_000, 250_000));
        let fresh = table.snapshot(gpu, T0 + POWER_SAMPLE_MAX_AGE_NS);
        assert_eq!(fresh.power_mw, 61_000);
        assert_eq!(fresh.volt_uv, 900_000);
        // The transition does not stamp that power again, so a read past its max age is 0.
        assert!(table.publish_transition_volt(gpu, 1_062_500, 250_000));
        let snap = table.snapshot(gpu, T0 + POWER_SAMPLE_MAX_AGE_NS + 1);
        assert_eq!(snap.power_mw, 0);
        assert_eq!(snap.volt_uv, 1_062_500);
    }

    #[test]
    fn interleaved_power_store_snapshot_rejects_in_progress_publication() {
        const T_OLD: u64 = 50_000_000_000;
        let table = Gp10xTelemetryTable::new();
        let gpu = 0x0000_0100;
        let t_new = T_OLD + POWER_SAMPLE_MAX_AGE_NS + 1;
        assert!(table.publish_power_volt(gpu, 843_750, 50_000, 250_000, T_OLD));
        assert_eq!(table.snapshot(gpu, t_new).power_mw, 0);

        let mut during = u32::MAX;
        assert!(table.publish_power_volt_between(
            gpu,
            900_000,
            90_000,
            250_000,
            t_new,
            |power_mw| during = power_mw,
        ));
        // Timestamp is stored, power is not. Rejecting the in-progress pair reads 0
        // rather than the expired 50_000 mW sample.
        assert_eq!(during, 0);
        assert_eq!(table.snapshot(gpu, t_new).power_mw, 90_000);
        assert_eq!(table.snapshot(gpu, t_new).volt_uv, 900_000);
    }

    #[test]
    fn resolve_power_limit_accepts_up_to_max_and_rejects_outside_range() {
        // Default off (0) -> exact VBIOS rated power.
        assert_eq!(
            resolve_power_limit_mw(125_000, 250_000, 300_000, 0),
            Ok(250_000)
        );
        // In-range user limits enforce user value; boundary values accepted.
        assert_eq!(
            resolve_power_limit_mw(125_000, 250_000, 300_000, 125_000),
            Ok(125_000)
        );
        assert_eq!(
            resolve_power_limit_mw(125_000, 250_000, 300_000, 180_000),
            Ok(180_000)
        );
        assert_eq!(
            resolve_power_limit_mw(125_000, 250_000, 300_000, 250_000),
            Ok(250_000)
        );
        // Values above rated are honoured up to the VBIOS max; above max is rejected.
        assert_eq!(
            resolve_power_limit_mw(125_000, 250_000, 300_000, 300_000),
            Ok(300_000)
        );
        assert_eq!(
            resolve_power_limit_mw(125_000, 250_000, 300_000, 301_000),
            Err(301_000)
        );
        assert_eq!(
            resolve_power_limit_mw(125_000, 220_000, 260_000, 250_000),
            Ok(250_000)
        );
        // Below VBIOS minimum is rejected for warning + fallback.
        assert_eq!(resolve_power_limit_mw(125_000, 250_000, 300_000, 1), Err(1));
        assert_eq!(
            resolve_power_limit_mw(125_000, 250_000, 300_000, 124_999),
            Err(124_999)
        );
    }

    #[test]
    fn governor_enforces_lower_user_power_limit_and_reports_unmet_floor() {
        let mut gov = Boost3Governor::new();
        // With 180 W user limit and 100 W draw (80 W headroom), climbs +2 bins per 25 ms tick.
        for step in 1..=6 {
            assert_eq!(
                gov.step(Some(55), Some(100_000), 22, 21, 180_000, 84, false),
                step * 2
            );
        }
        // Deadband (165..=178 W): holds bin 12.
        assert_eq!(
            gov.step(Some(60), Some(175_000), 22, 21, 180_000, 84, false),
            12
        );
        // Above 180 W (196 W = +16 W -> drop 16/3 = 5 bins): steps down even though well under 250 W rated.
        let o = gov.step_checked(
            Some(60),
            Some(196_000),
            Boost3FaultKind::None,
            22,
            21,
            180_000,
            84,
            false,
        );
        assert_eq!(o.target_idx, 7);
        assert!(!o.power_limit_unmet);
        assert!(!o.power_limit_unmet_entered);
        // Emergency drop (> 180 W + 50 W = 230 W): drops straight to ladder floor (0).
        let o = gov.step_checked(
            Some(60),
            Some(235_000),
            Boost3FaultKind::None,
            22,
            21,
            180_000,
            84,
            false,
        );
        assert_eq!(o.target_idx, 0);
        // Dropping from bin 10 -> 0 is not yet held at floor.
        assert!(!o.power_limit_unmet);

        // User sets 125 W while rated ladder floor draws 155 W: holds index 0, reports unmet on tick 5.
        for tick in 1..BOOST3_FLOOR_LIMIT_UNMET_TICKS {
            let o = gov.step_checked(
                Some(62),
                Some(155_000),
                Boost3FaultKind::None,
                22,
                21,
                125_000,
                84,
                false,
            );
            assert_eq!(o.target_idx, 0, "tick {tick} must hold rated floor");
            assert!(!o.fail_closed);
            assert!(!o.power_limit_unmet, "tick {tick} should not report yet");
            assert!(!o.power_limit_unmet_entered);
        }
        let entered = gov.step_checked(
            Some(62),
            Some(155_000),
            Boost3FaultKind::None,
            22,
            21,
            125_000,
            84,
            false,
        );
        assert_eq!(entered.target_idx, 0);
        assert!(entered.power_limit_unmet);
        assert!(entered.power_limit_unmet_entered);
        assert!(gov.is_power_limit_unmet());

        // Subsequent ticks stay unmet without re-entering (no log spam).
        let steady = gov.step_checked(
            Some(62),
            Some(155_000),
            Boost3FaultKind::None,
            22,
            21,
            125_000,
            84,
            false,
        );
        assert_eq!(steady.target_idx, 0);
        assert!(steady.power_limit_unmet);
        assert!(!steady.power_limit_unmet_entered);

        // Raising the limit above current draw clears the unmet state immediately and climbs after holdoff.
        let cleared = gov.step_checked(
            Some(62),
            Some(155_000),
            Boost3FaultKind::None,
            22,
            21,
            180_000,
            84,
            false,
        );
        assert!(!cleared.power_limit_unmet);
        assert!(!cleared.power_limit_unmet_entered);
        assert!(!gov.is_power_limit_unmet());
        for _ in 1..BOOST3_CAP_HOLDOFF_TICKS {
            let _ = gov.step_checked(
                Some(62),
                Some(155_000),
                Boost3FaultKind::None,
                22,
                21,
                180_000,
                84,
                false,
            );
        }
        let climbed = gov.step_checked(
            Some(62),
            Some(155_000),
            Boost3FaultKind::None,
            22,
            21,
            180_000,
            84,
            false,
        );
        assert_eq!(climbed.target_idx, 1);
    }

    #[test]
    fn resolve_thermal_target_accepts_lower_in_range_and_rejects_out_of_range() {
        // Default off (0) -> exact VBIOS target.
        assert_eq!(resolve_thermal_target_c(84, 0), Ok(84));
        // Boundary values: floor 60 C and exact VBIOS target 84 C.
        assert_eq!(
            resolve_thermal_target_c(84, MIN_USER_THERMAL_TARGET_C),
            Ok(60)
        );
        assert_eq!(resolve_thermal_target_c(84, 78), Ok(78));
        assert_eq!(resolve_thermal_target_c(84, 84), Ok(84));
        // Below sane floor (< 60 C) -> rejected.
        assert_eq!(
            resolve_thermal_target_c(84, 1),
            Err(ThermalTargetError::BelowFloor)
        );
        assert_eq!(
            resolve_thermal_target_c(84, 59),
            Err(ThermalTargetError::BelowFloor)
        );
        // Above VBIOS target (> 84 C, or > lower 75 C VBIOS) -> rejected.
        assert_eq!(
            resolve_thermal_target_c(84, 85),
            Err(ThermalTargetError::AboveVbios)
        );
        assert_eq!(
            resolve_thermal_target_c(84, 95),
            Err(ThermalTargetError::AboveVbios)
        );
        assert_eq!(
            resolve_thermal_target_c(75, 78),
            Err(ThermalTargetError::AboveVbios)
        );
    }

    #[test]
    fn bdf_u32_param_resolution_is_strict_and_fails_closed_on_bad_match() {
        // Absent BDF falls back to global; matched short/full BDF overrides global (last wins).
        let map = b"0000:01:00.0=78,02:00.0=0,01:00.0=75";
        assert_eq!(
            resolve_bdf_u32_param(80, map, 0, 1, 0, 0),
            (
                BdfU32Resolution::Value {
                    value: 75,
                    from_map: true
                },
                None
            )
        );
        assert_eq!(
            resolve_bdf_u32_param(80, map, 0, 2, 0, 0),
            (
                BdfU32Resolution::Value {
                    value: 0,
                    from_map: true
                },
                None
            )
        );
        assert_eq!(
            resolve_bdf_u32_param(80, map, 0, 3, 0, 0),
            (
                BdfU32Resolution::Value {
                    value: 80,
                    from_map: false
                },
                None
            )
        );

        // Matched BDF with non-numeric RHS fails closed instead of falling back to global.
        let bad_rhs = b"01:00.0=hot,02:00.0=76";
        assert_eq!(
            resolve_bdf_u32_param(78, bad_rhs, 0, 1, 0, 0),
            (
                BdfU32Resolution::InvalidMapValue(b"hot"),
                Some(&b"01:00.0=hot"[..])
            )
        );
        assert_eq!(
            resolve_bdf_u32_param(78, bad_rhs, 0, 2, 0, 0),
            (
                BdfU32Resolution::Value {
                    value: 76,
                    from_map: true
                },
                Some(&b"01:00.0=hot"[..])
            )
        );

        // Only the GPU whose own value is invalid is told it falls back to stock.
        let (res, bad) = resolve_bdf_u32_param(78, bad_rhs, 0, 1, 0, 0);
        assert_eq!(res.warning(bad), Some((&b"hot"[..], true)));
        let (res, bad) = resolve_bdf_u32_param(78, bad_rhs, 0, 2, 0, 0);
        assert_eq!(res.warning(bad), Some((&b"01:00.0=hot"[..], false)));
        let (res, bad) = resolve_bdf_u32_param(78, b"02:00.0=76", 0, 2, 0, 0);
        assert_eq!(res.warning(bad), None);

        let (res, bad) = resolve_bdf_u32_param(78, b"01:00.0=hot,01:00.0=75", 0, 1, 0, 0);
        assert_eq!(
            res,
            BdfU32Resolution::Value {
                value: 75,
                from_map: true
            }
        );
        assert_eq!(res.warning(bad), Some((&b"01:00.0=hot"[..], false)));

        // Malformed entry is reported while valid entries still resolve.
        let bad_bdf = b"garbage,02:00.0=74";
        assert_eq!(
            resolve_bdf_u32_param(0, bad_bdf, 0, 2, 0, 0),
            (
                BdfU32Resolution::Value {
                    value: 74,
                    from_map: true
                },
                Some(&b"garbage"[..])
            )
        );
    }

    #[test]
    fn governor_backs_off_at_thermal_target_override_and_trip_safety_net_keeps_priority() {
        let mut gov = Boost3Governor::new();

        // Climb to bin 12 at 70 C under 78 C thermal target override (plenty of power headroom).
        for step in 1..=6 {
            assert_eq!(
                gov.step(Some(70), Some(150_000), 22, 21, 250_000, 78, false),
                step * 2
            );
        }
        // Deadband (77 C = target - 1): holds bin 12 (does not climb until <= 76 C).
        assert_eq!(
            gov.step(Some(77), Some(150_000), 22, 21, 250_000, 78, false),
            12
        );
        // At 78 C (override target, well below 84 C VBIOS target): steps down 2 bins.
        assert_eq!(
            gov.step(Some(78), Some(150_000), 22, 21, 250_000, 78, false),
            10
        );
        assert_eq!(
            gov.step(Some(79), Some(150_000), 22, 21, 250_000, 78, false),
            8
        );
        // Drops to 76 C (target - 2): respects soft holdoff, then resumes climbing +2 bins/tick.
        for _ in 0..BOOST3_SOFT_HOLDOFF_TICKS {
            assert_eq!(
                gov.step(Some(76), Some(150_000), 22, 21, 250_000, 78, false),
                8
            );
        }
        assert_eq!(
            gov.step(Some(76), Some(150_000), 22, 21, 250_000, 78, false),
            10
        );

        // Safety-net priority: thermal_denied (from the external thermal trip guard) forces
        // Boost 3.0 to rated (0) even while temp (73 C) is below thermal_target_c (78 C).
        let o = gov.step_checked(
            Some(73),
            Some(150_000),
            Boost3FaultKind::None,
            22,
            21,
            250_000,
            78,
            true,
        );
        assert_eq!(o.target_idx, 0);
        assert!(o.fail_closed);
    }

    #[test]
    fn resolve_voltage_cap_accepts_rated_to_stock_and_rejects_out_of_range() {
        let rated_uv = 843_750u32;
        let vrel_uv = 1_068_750u32;
        // Default off (0) -> exact stock V_rel(T).
        assert_eq!(resolve_voltage_cap_uv(vrel_uv, rated_uv, 0), Ok(vrel_uv));
        assert_eq!(
            resolve_voltage_cap_uv(1_012_500, rated_uv, 0),
            Ok(1_012_500)
        );
        assert_eq!(
            resolve_voltage_cap_uv(1_200_000, rated_uv, 0),
            Ok(MAX_BOOST3_VOLTAGE_UV)
        );
        // Exact boundaries: lowest whole mV >= rated (844 mV) and stock max (1068 mV).
        assert_eq!(resolve_voltage_cap_uv(vrel_uv, rated_uv, 844), Ok(844_000));
        assert_eq!(resolve_voltage_cap_uv(vrel_uv, rated_uv, 950), Ok(950_000));
        assert_eq!(
            resolve_voltage_cap_uv(vrel_uv, rated_uv, 1000),
            Ok(1_000_000)
        );
        assert_eq!(
            resolve_voltage_cap_uv(vrel_uv, rated_uv, MAX_BOOST3_VOLTAGE_MV),
            Ok(1_068_000)
        );
        // When live V_rel(T) is lower than the user cap, V_rel(T) still wins.
        assert_eq!(resolve_voltage_cap_uv(975_000, rated_uv, 1000), Ok(975_000));
        // A ceiling just above the cold rated voltage stops being valid once the live rated
        // voltage has risen above it: the caller must resolve against the live value.
        assert_eq!(resolve_voltage_cap_uv(vrel_uv, rated_uv, 850), Ok(850_000));
        assert_eq!(
            resolve_voltage_cap_uv(vrel_uv, rated_uv + 12_500, 850),
            Err(VoltageCapError::BelowRated)
        );
        // Below rated point -> rejected.
        assert_eq!(
            resolve_voltage_cap_uv(vrel_uv, rated_uv, 1),
            Err(VoltageCapError::BelowRated)
        );
        assert_eq!(
            resolve_voltage_cap_uv(vrel_uv, rated_uv, 800),
            Err(VoltageCapError::BelowRated)
        );
        assert_eq!(
            resolve_voltage_cap_uv(vrel_uv, rated_uv, 843),
            Err(VoltageCapError::BelowRated)
        );
        // Above stock ceiling (or u32 overflow) -> rejected.
        assert_eq!(
            resolve_voltage_cap_uv(vrel_uv, rated_uv, MAX_BOOST3_VOLTAGE_MV + 1),
            Err(VoltageCapError::AboveStock)
        );
        assert_eq!(
            resolve_voltage_cap_uv(vrel_uv, rated_uv, 1100),
            Err(VoltageCapError::AboveStock)
        );
        assert_eq!(
            resolve_voltage_cap_uv(vrel_uv, rated_uv, u32::MAX),
            Err(VoltageCapError::AboveStock)
        );
    }

    #[test]
    fn effective_floor_idx_keeps_rated_default_and_unlocks_on_user_limit_or_target() {
        assert_eq!(effective_floor_idx(25, 250_000, 250_000, 84, 84), 25);
        assert_eq!(effective_floor_idx(25, 250_000, 200_000, 84, 84), 0);
        assert_eq!(effective_floor_idx(25, 250_000, 125_000, 84, 84), 0);
        assert_eq!(effective_floor_idx(25, 250_000, 250_000, 84, 78), 0);
        assert_eq!(effective_floor_idx(25, 250_000, 250_000, 84, 68), 0);
        assert_eq!(effective_floor_idx(25, 250_000, 200_000, 84, 78), 0);
        assert_eq!(effective_floor_idx(0, 250_000, 250_000, 84, 84), 0);
    }

    #[test]
    fn governor_default_floor_matches_legacy_behavior_tick_for_tick() {
        let rated_idx = 25usize;
        let boost_bins = 22usize;
        let full_len = rated_idx + boost_bins;
        let mut legacy = Boost3Governor::new();
        let mut shifted = Boost3Governor::new();
        shifted.reset_at(rated_idx);

        let trace = [
            (
                Some(50),
                Some(120_000),
                Boost3FaultKind::None,
                20usize,
                250_000u32,
                84u32,
                false,
            ),
            (
                Some(50),
                Some(120_000),
                Boost3FaultKind::None,
                20,
                250_000,
                84,
                false,
            ),
            (
                Some(55),
                Some(245_000),
                Boost3FaultKind::None,
                20,
                250_000,
                84,
                false,
            ),
            (
                Some(60),
                Some(268_000),
                Boost3FaultKind::None,
                20,
                250_000,
                84,
                false,
            ),
            (
                Some(70),
                Some(200_000),
                Boost3FaultKind::None,
                16,
                250_000,
                84,
                false,
            ),
            (
                Some(84),
                Some(200_000),
                Boost3FaultKind::None,
                16,
                250_000,
                84,
                false,
            ),
            (
                Some(70),
                Some(280_000),
                Boost3FaultKind::None,
                16,
                250_000,
                84,
                false,
            ),
            (
                Some(70),
                Some(260_000),
                Boost3FaultKind::None,
                16,
                250_000,
                84,
                false,
            ),
            (
                Some(70),
                Some(260_000),
                Boost3FaultKind::None,
                16,
                250_000,
                84,
                false,
            ),
            (
                Some(70),
                Some(260_000),
                Boost3FaultKind::None,
                16,
                250_000,
                84,
                false,
            ),
            (
                Some(70),
                Some(260_000),
                Boost3FaultKind::None,
                16,
                250_000,
                84,
                false,
            ),
            (
                Some(70),
                Some(260_000),
                Boost3FaultKind::None,
                16,
                250_000,
                84,
                false,
            ),
            (
                Some(55),
                None,
                Boost3FaultKind::PowerRpcError,
                20,
                250_000,
                84,
                false,
            ),
            (
                Some(55),
                Some(140_000),
                Boost3FaultKind::None,
                20,
                250_000,
                84,
                false,
            ),
            (
                Some(55),
                Some(140_000),
                Boost3FaultKind::None,
                20,
                250_000,
                84,
                false,
            ),
            (
                Some(55),
                Some(140_000),
                Boost3FaultKind::None,
                20,
                250_000,
                84,
                true,
            ),
        ];

        for (temp, pwr, fault, rel_cap, limit, target, denied) in trace {
            let l =
                legacy.step_checked(temp, pwr, fault, boost_bins, rel_cap, limit, target, denied);
            let s = shifted.step_with_floor(
                temp,
                pwr,
                fault,
                full_len,
                rated_idx,
                rated_idx,
                rated_idx + rel_cap,
                limit,
                target,
                denied,
            );
            assert_eq!(s.target_idx, l.target_idx + rated_idx);
            assert_eq!(s.fail_closed, l.fail_closed);
            assert_eq!(s.latched, l.latched);
            assert_eq!(s.newly_latched, l.newly_latched);
            assert_eq!(s.recovered, l.recovered);
            assert_eq!(s.power_limit_unmet, l.power_limit_unmet);
            assert_eq!(s.power_limit_unmet_entered, l.power_limit_unmet_entered);
        }
    }

    #[test]
    fn governor_steps_below_rated_for_power_limit_and_thermal_target_with_hysteresis() {
        let rated_idx = 25usize;
        let full_len = 47usize;
        let cap_idx = 46usize;
        let mut gov = Boost3Governor::new();
        gov.reset_at(rated_idx);

        // +58 W over 200 W (>50 W emergency) while at rated_idx (25): drops 8 bins -> 17.
        let o1 = gov.step_with_floor(
            Some(70),
            Some(258_000),
            Boost3FaultKind::None,
            full_len,
            rated_idx,
            0,
            cap_idx,
            200_000,
            84,
            false,
        );
        assert_eq!(o1.target_idx, 17);
        assert!(!o1.power_limit_unmet);

        // +18 W over 200 W -> drops 18/3 = 6 bins -> 11.
        let o2 = gov.step_with_floor(
            Some(70),
            Some(218_000),
            Boost3FaultKind::None,
            full_len,
            rated_idx,
            0,
            cap_idx,
            200_000,
            84,
            false,
        );
        assert_eq!(o2.target_idx, 11);

        // Deadband (195 W vs 200 W cap): holds 11.
        let hold = gov.step_with_floor(
            Some(70),
            Some(195_000),
            Boost3FaultKind::None,
            full_len,
            rated_idx,
            0,
            cap_idx,
            200_000,
            84,
            false,
        );
        assert_eq!(hold.target_idx, 11);

        // Drain holdoff at 180 W (20 W headroom, outside 18 W deadband), then damped +1 bin climb -> 12.
        for _ in 0..BOOST3_CAP_HOLDOFF_TICKS {
            let h = gov.step_with_floor(
                Some(68),
                Some(180_000),
                Boost3FaultKind::None,
                full_len,
                rated_idx,
                0,
                cap_idx,
                200_000,
                84,
                false,
            );
            assert_eq!(h.target_idx, 11);
        }
        let climb = gov.step_with_floor(
            Some(68),
            Some(180_000),
            Boost3FaultKind::None,
            full_len,
            rated_idx,
            0,
            cap_idx,
            200_000,
            84,
            false,
        );
        assert_eq!(climb.target_idx, 12);

        let th_drop = gov.step_with_floor(
            Some(68),
            Some(180_000),
            Boost3FaultKind::None,
            full_len,
            rated_idx,
            0,
            cap_idx,
            250_000,
            68,
            false,
        );
        assert_eq!(th_drop.target_idx, 10);

        let th_hold = gov.step_with_floor(
            Some(67),
            Some(150_000),
            Boost3FaultKind::None,
            full_len,
            rated_idx,
            0,
            cap_idx,
            250_000,
            68,
            false,
        );
        assert_eq!(th_hold.target_idx, 10);

        for _ in 0..BOOST3_SOFT_HOLDOFF_TICKS {
            let h = gov.step_with_floor(
                Some(66),
                Some(150_000),
                Boost3FaultKind::None,
                full_len,
                rated_idx,
                0,
                cap_idx,
                250_000,
                68,
                false,
            );
            assert_eq!(h.target_idx, 10);
        }
        let th_climb = gov.step_with_floor(
            Some(66),
            Some(150_000),
            Boost3FaultKind::None,
            full_len,
            rated_idx,
            0,
            cap_idx,
            250_000,
            68,
            false,
        );
        assert_eq!(th_climb.target_idx, 12);

        let fault_below = gov.step_with_floor(
            Some(66),
            None,
            Boost3FaultKind::PowerRpcError,
            full_len,
            rated_idx,
            0,
            cap_idx,
            200_000,
            84,
            false,
        );
        assert!(fault_below.fail_closed);
        assert_eq!(fault_below.target_idx, 12);

        let denied_below = gov.step_with_floor(
            Some(90),
            Some(180_000),
            Boost3FaultKind::None,
            full_len,
            rated_idx,
            0,
            cap_idx,
            200_000,
            84,
            true,
        );
        assert!(denied_below.fail_closed);
        assert_eq!(denied_below.target_idx, 12);

        // Below floor while inside the 18 W deadband (245 W vs 250 W cap) holds steady instead
        // of jumping straight to `floor`, then climbs smoothly once headroom returns.
        gov.reset_at(10);
        let deadband_hold = gov.step_with_floor(
            Some(65),
            Some(245_000),
            Boost3FaultKind::None,
            full_len,
            rated_idx,
            rated_idx,
            cap_idx,
            250_000,
            84,
            false,
        );
        assert_eq!(deadband_hold.target_idx, 10);

        gov.reset_at(10);
        let bounded_climb = gov.step_with_floor(
            Some(65),
            Some(150_000),
            Boost3FaultKind::None,
            full_len,
            rated_idx,
            rated_idx,
            cap_idx,
            250_000,
            84,
            false,
        );
        assert_eq!(bounded_climb.target_idx, 12);

        gov.reset_at(2);
        let mut entered_count = 0u32;
        for _ in 0..8 {
            let out = gov.step_with_floor(
                Some(65),
                Some(140_000),
                Boost3FaultKind::None,
                full_len,
                rated_idx,
                0,
                cap_idx,
                125_000,
                84,
                false,
            );
            if out.power_limit_unmet_entered {
                entered_count += 1;
            }
        }
        assert_eq!(gov.current_idx(), 0);
        assert_eq!(entered_count, 1);
        assert!(gov.is_power_limit_unmet());
    }
    #[test]
    fn on_raise_preserves_latch_until_explicit_release_reset() {
        let rated_idx = 3;
        let mut gov = Boost3Governor::new();

        // Fresh unlatched raise resets at rated_idx and enables fast tick.
        assert!(gov.on_raise_at(rated_idx));
        assert!(!gov.is_latched());
        assert_eq!(gov.current_idx(), rated_idx);

        // Transition failure latches at rated; a re-raise while still latched keeps the latch
        // and fault counters and keeps fast tick off.
        gov.record_transition_failure_at(rated_idx, usize::MAX);
        assert!(gov.is_latched());
        assert!(!gov.on_raise_at(rated_idx));
        assert!(gov.is_latched());
        assert_eq!(gov.current_idx(), rated_idx);
        assert_eq!(gov.session_failures(), 1);
        assert_eq!(gov.consecutive_failures(), 1);

        // Explicit release boundary clears the latch; the next acquire re-enables fast tick.
        gov.reset_at(rated_idx);
        assert!(!gov.is_latched());
        assert!(gov.on_raise_at(rated_idx));
        assert!(!gov.is_latched());
        assert_eq!(gov.current_idx(), rated_idx);

        // Repeated telemetry failures also latch and survive a re-raise.
        for _ in 0..BOOST3_MAX_CONSECUTIVE_FAILURES {
            let _ = gov.step_with_floor(
                Some(60),
                None,
                Boost3FaultKind::PowerRpcError,
                10,
                rated_idx,
                rated_idx,
                9,
                250_000,
                84,
                false,
            );
        }
        assert!(gov.is_latched());
        assert!(!gov.on_raise_at(rated_idx));
        assert!(gov.is_latched());
        assert_eq!(gov.consecutive_failures(), BOOST3_MAX_CONSECUTIVE_FAILURES);
        assert_eq!(gov.session_failures(), BOOST3_MAX_CONSECUTIVE_FAILURES);
    }

    #[test]
    fn pmgr_ownership_unload_rejected_keeps_ownership_and_fails_setup() {
        let mut pmgr = PmgrOwnership::default();
        assert!(!pmgr.is_owned());
        assert!(!pmgr.requires_falcon_reset());

        // PMGR_LOAD acknowledged -> PMGR is owned.
        assert_eq!(pmgr.record_load(Ok(NvStatus::OK), true, false), Ok(()));
        assert!(pmgr.is_owned());
        assert!(pmgr.requires_falcon_reset());

        // First sample is unusable and PMGR_UNLOAD is rejected without poisoning transport.
        let rejected = NvStatus::NOT_SUPPORTED;
        assert_eq!(pmgr.record_unload(Err(rejected)), Err(rejected));
        assert!(pmgr.is_owned());
        assert!(pmgr.requires_falcon_reset());

        // Setup must fail instead of falling back to the legacy runtime with an orphaned PMGR.
        assert_eq!(pmgr.resolve_setup_fallback(false, rejected), Err(rejected));

        // A clean detach without a verified Falcon reset must not clear ownership.
        pmgr.record_stop_completed(false);
        assert!(pmgr.is_owned());

        // Only a verified Falcon reset clears remaining PMGR ownership.
        pmgr.record_stop_completed(true);
        assert!(!pmgr.is_owned());
        assert!(!pmgr.requires_falcon_reset());
    }

    #[test]
    fn pmgr_ownership_unload_acked_releases_and_allows_legacy_fallback() {
        let mut pmgr = PmgrOwnership::default();
        assert_eq!(pmgr.record_load(Ok(NvStatus::OK), true, false), Ok(()));
        assert!(pmgr.is_owned());

        // Acknowledged PMGR_UNLOAD releases ownership and allows fallback on a healthy transport.
        let invalid_state = NvStatus(0x40);
        assert_eq!(pmgr.record_unload(Ok(())), Ok(()));
        assert!(!pmgr.is_owned());
        assert!(!pmgr.requires_falcon_reset());
        assert_eq!(pmgr.resolve_setup_fallback(false, invalid_state), Ok(()));

        // Even after release, an unhealthy transport still fails setup.
        assert_eq!(
            pmgr.resolve_setup_fallback(true, invalid_state),
            Err(invalid_state)
        );

        // Repeated unload when already released is a no-op.
        assert_eq!(pmgr.record_unload(Err(NvStatus::NOT_SUPPORTED)), Ok(()));
        assert!(!pmgr.is_owned());
    }

    #[test]
    fn pmgr_ownership_load_rejection_vs_ambiguous_publish() {
        let invalid_state = NvStatus(0x40);
        // Clean firmware rejection without poisoning leaves PMGR unloaded -> fallback allowed.
        let mut pmgr = PmgrOwnership::default();
        assert_eq!(
            pmgr.record_load(Ok(NvStatus::NOT_SUPPORTED), true, false),
            Err(NvStatus::NOT_SUPPORTED)
        );
        assert!(!pmgr.is_owned());
        assert_eq!(
            pmgr.resolve_setup_fallback(false, NvStatus::NOT_SUPPORTED),
            Ok(())
        );

        // Pre-publish I/O failure leaves PMGR unloaded.
        let mut pmgr = PmgrOwnership::default();
        assert_eq!(
            pmgr.record_load(Err(invalid_state), false, false),
            Err(invalid_state)
        );
        assert!(!pmgr.is_owned());

        // Published PMGR_LOAD that times out (transport unhealthy) may have loaded PMGR.
        let mut pmgr = PmgrOwnership::default();
        let timeout = NvStatus(0x65);
        assert_eq!(pmgr.record_load(Ok(timeout), true, true), Err(timeout));
        assert!(pmgr.is_owned());
        assert!(pmgr.requires_falcon_reset());
        assert_eq!(pmgr.resolve_setup_fallback(true, timeout), Err(timeout));

        // Published PMGR_LOAD with an unretired reply error also tracks ownership.
        let mut pmgr = PmgrOwnership::default();
        assert_eq!(
            pmgr.record_load(Err(invalid_state), true, true),
            Err(invalid_state)
        );
        assert!(pmgr.is_owned());
        assert_eq!(
            pmgr.resolve_setup_fallback(true, invalid_state),
            Err(invalid_state)
        );
    }

    #[test]
    fn pmgr_ownership_retry_unload_on_stop_after_setup_rejection() {
        let mut pmgr = PmgrOwnership::default();
        assert_eq!(pmgr.record_load(Ok(NvStatus::OK), true, false), Ok(()));

        // Unload rejected during setup cleanup -> still owned, setup fails.
        assert_eq!(
            pmgr.record_unload(Err(NvStatus::NOT_SUPPORTED)),
            Err(NvStatus::NOT_SUPPORTED)
        );
        assert!(pmgr.is_owned());
        assert_eq!(
            pmgr.resolve_setup_fallback(false, NvStatus::NOT_SUPPORTED),
            Err(NvStatus::NOT_SUPPORTED)
        );

        // Retried unload on teardown acknowledged -> released.
        assert_eq!(pmgr.record_unload(Ok(())), Ok(()));
        assert!(!pmgr.is_owned());
        assert!(!pmgr.requires_falcon_reset());
    }

    #[test]
    fn p40_prefill_burst_holds_250w_without_overshoot_or_cliff() {
        // Simulate P40 ladder: rated=0 (1303 MHz), top=18 (1531 MHz), 12.5 MHz/bin.
        // At 1531 MHz (bin 18) prefill draws ~266 W, dropping ~4 W per bin down to ~246 W at bin 13 (1468 MHz).
        let mut gov = Boost3Governor::new();
        for _ in 0..10 {
            gov.step(Some(50), Some(150_000), 19, 18, 250_000, 84, false);
        }
        assert_eq!(gov.current_idx(), 18);

        let mut min_idx = 18usize;
        let mut over_cap_ticks = 0u32;
        for tick in 0..80 {
            // Brief inter-chunk dip to 170 W every 20 ticks, otherwise prefill load scales with bin.
            let power_mw = if tick % 20 == 19 {
                170_000
            } else {
                194_000 + (gov.current_idx() as u32) * 4_000
            };
            if power_mw > 250_000 {
                over_cap_ticks += 1;
            }
            let idx = gov.step(Some(60), Some(power_mw), 19, 18, 250_000, 84, false);
            min_idx = min_idx.min(idx);
        }
        // Converges in 1-2 ticks (<= 50 ms), never slams back to 1531 MHz on brief dips, and never cliffs below bin 12 (1456 MHz).
        assert!(
            over_cap_ticks <= 2,
            "too many over-cap ticks: {over_cap_ticks}"
        );
        assert!(min_idx >= 12, "dipped below ~1456 MHz: min_idx={min_idx}");
    }

    #[test]
    fn v361_ema_damped_climb_vs_decode_climb_and_soft_brake() {
        let mut gov = Boost3Governor::new();
        // Start at bin 10 under a 250 W cap with 100 W cold decode load -> crisp +2 bins/tick.
        gov.reset_at(10);
        let fast1 = gov.step(Some(50), Some(100_000), 19, 18, 250_000, 84, false);
        assert_eq!(fast1, 12);
        let fast2 = gov.step(Some(50), Some(100_000), 19, 18, 250_000, 84, false);
        assert_eq!(fast2, 14);

        // Proactive 1-bin soft brake within 4 W of 250 W cap (247 W > 246 W).
        let soft = gov.step(Some(55), Some(247_000), 19, 18, 250_000, 84, false);
        assert_eq!(soft, 13);

        // Drive EMA above cap - 65 W (185 W) by hovering in the 18 W deadband (240 W).
        for _ in 0..40 {
            let held = gov.step(Some(55), Some(240_000), 19, 18, 250_000, 84, false);
            assert_eq!(held, 13);
        }
        assert!(gov.ema_power_mw() > 185_000);

        // Soft-brake holdoff (32 ticks) was preserved across the deadband via .max(12); drain it at 200 W.
        for _ in 0..BOOST3_SOFT_HOLDOFF_TICKS {
            let held = gov.step(Some(55), Some(200_000), 19, 18, 250_000, 84, false);
            assert_eq!(held, 13);
        }
        // The first light sample after holdoff still has less than 65 W of EMA headroom.
        assert_eq!(gov.cap_holdoff_ticks, 0);
        assert_eq!(
            gov.step(Some(55), Some(100_000), 19, 18, 250_000, 84, false),
            14
        );
        for _ in 0..7 {
            assert_eq!(
                gov.step(Some(55), Some(200_000), 19, 18, 250_000, 84, false),
                14
            );
        }
        assert_eq!(
            gov.step(Some(55), Some(200_000), 19, 18, 250_000, 84, false),
            15
        );
    }

    #[test]
    fn thermal_backoff_keeps_priority_over_soft_power_brake_and_fault_clears_ema() {
        let mut gov = Boost3Governor::new();
        gov.reset_at(14);
        // Both temp >= thermal_target (84 C) and power within 4 W of cap (247 W): thermal -2 wins over -1.
        let both = gov.step(Some(84), Some(247_000), 19, 18, 250_000, 84, false);
        assert_eq!(both, 12);
        assert_eq!(gov.ema_power_mw(), 247_000);

        // Transient telemetry fault clears EMA and preserves the active holdoff.
        let f = gov.step_checked(
            None,
            None,
            Boost3FaultKind::PowerRpcError,
            19,
            18,
            250_000,
            84,
            false,
        );
        assert!(f.fail_closed);
        assert_eq!(gov.ema_power_mw(), 0);
    }

    #[test]
    fn same_id_clear_and_reclaim_rejects_suspended_snapshot_and_keeps_single_slot() {
        let table = Gp10xTelemetryTable::new();
        assert!(table.publish_power_volt(0x01, 950_000, 120_000, 250_000, 100));

        // Suspended reader for session 1 of GPU 0x01 must reject telemetry from session 2 of GPU 0x01.
        let snap = table.snapshot_between(0x01, 200, || {
            table.clear(0x01);
            assert!(table.publish_power_volt(0x01, 1_050_000, 240_000, 250_000, 200));
        });
        assert_eq!(snap, Gp10xTelemetrySnapshot::default());

        // Session 2 reads cleanly, and repeated publications occupy strictly one slot.
        let fresh = table.snapshot(0x01, 200);
        assert_eq!(fresh.power_mw, 240_000);
        let matches = table
            .slots
            .iter()
            .filter(|slot| slot.gpu_id.load(Ordering::Acquire) == 0x01)
            .count();
        assert_eq!(matches, 1);
    }

    #[test]
    fn i2c_device_group_enforces_7bit_address_boundary_and_empty_ladder_fails_closed() {
        let mut i2c = std::vec![0u8; PMGR_I2C_DEVICE_BYTES];
        let max_valid = Ina3221Config {
            port: 2,
            addr_7bit: 0x7f,
            shunt_mohm: [5, 5, 5],
        };
        assert_eq!(serialize_pmgr_i2c_device_group(max_valid, &mut i2c), Ok(()));
        assert_eq!(le::get::u16(&i2c, 0x16), Some(0xfe));

        let invalid_hi = Ina3221Config {
            port: 2,
            addr_7bit: 0x80,
            shunt_mohm: [5, 5, 5],
        };
        assert_eq!(
            serialize_pmgr_i2c_device_group(invalid_hi, &mut i2c),
            Err(NvStatus::INVALID_ARGUMENT)
        );

        let mut gov = Boost3Governor::new();
        let empty = gov.step_with_floor(
            Some(60),
            Some(150_000),
            Boost3FaultKind::None,
            0,
            0,
            0,
            0,
            250_000,
            84,
            false,
        );
        assert_eq!(empty.target_idx, 0);
        assert!(empty.fail_closed);
    }

    #[test]
    fn on_raise_unlatched_preserves_session_failures_and_recovery() {
        let mut gov = Boost3Governor::new();
        for _ in 0..4 {
            let f = gov.step_checked(
                Some(60),
                None,
                Boost3FaultKind::PowerRpcError,
                19,
                18,
                250_000,
                84,
                false,
            );
            assert!(!f.latched);
            let _ = gov.step_checked(
                Some(60),
                Some(120_000),
                Boost3FaultKind::None,
                19,
                18,
                250_000,
                84,
                false,
            );
        }
        assert_eq!(gov.session_failures(), 4);
        assert!(!gov.is_latched());

        assert!(gov.on_raise_at(0));
        assert_eq!(gov.session_failures(), 4);
        let fifth = gov.step_checked(
            Some(60),
            None,
            Boost3FaultKind::PowerRpcError,
            19,
            18,
            250_000,
            84,
            false,
        );
        assert!(fifth.latched);
        assert!(fifth.newly_latched);
    }

    #[test]
    fn single_point_ladder_reports_power_limit_unmet_after_five_ticks() {
        let mut gov = Boost3Governor::new();
        for tick in 1..=BOOST3_FLOOR_LIMIT_UNMET_TICKS {
            let o = gov.step_with_floor(
                Some(60),
                Some(155_000),
                Boost3FaultKind::None,
                1,
                0,
                0,
                0,
                125_000,
                84,
                false,
            );
            assert_eq!(o.target_idx, 0);
            assert!(!o.fail_closed);
            let expected = tick == BOOST3_FLOOR_LIMIT_UNMET_TICKS;
            assert_eq!(o.power_limit_unmet, expected);
            assert_eq!(o.power_limit_unmet_entered, expected);
        }
        assert!(gov.is_power_limit_unmet());
    }

    #[test]
    fn below_rated_cap_idx_is_honored_without_climbing_to_rated() {
        let mut gov = Boost3Governor::new();
        gov.reset_at(10);
        // ladder_len=47, rated_idx=25, floor_idx=0, cap_idx=10: light load must not climb past 10.
        for _ in 0..5 {
            let o = gov.step_with_floor(
                Some(50),
                Some(100_000),
                Boost3FaultKind::None,
                47,
                25,
                0,
                10,
                250_000,
                84,
                false,
            );
            assert_eq!(o.target_idx, 10);
        }
        // Starting above a below-rated cap pulls straight down to cap=10.
        gov.reset_at(20);
        let pulled = gov.step_with_floor(
            Some(50),
            Some(100_000),
            Boost3FaultKind::None,
            47,
            25,
            0,
            10,
            250_000,
            84,
            false,
        );
        assert_eq!(pulled.target_idx, 10);
    }

    #[test]
    fn power_and_thermal_backoff_never_step_up_when_floor_rises_above_cur() {
        let mut gov = Boost3Governor::new();
        gov.reset_at(10);
        // Floor jumped back to rated=25, but power is 270 W > 250 W: must not jump upward to 25.
        let p_over = gov.step_with_floor(
            Some(60),
            Some(270_000),
            Boost3FaultKind::None,
            47,
            25,
            25,
            46,
            250_000,
            84,
            false,
        );
        assert_eq!(p_over.target_idx, 10);

        // Same while over thermal target (85 C >= 84 C): must not jump upward to 25.
        let t_over = gov.step_with_floor(
            Some(85),
            Some(180_000),
            Boost3FaultKind::None,
            47,
            25,
            25,
            46,
            250_000,
            84,
            false,
        );
        assert_eq!(t_over.target_idx, 10);
    }

    #[test]
    fn snapshot_rejects_mid_publish_power_volt_pair() {
        let table = Gp10xTelemetryTable::new();
        assert!(table.publish_power_volt(0x01, 900_000, 120_000, 0, 100));

        let mut mid = Gp10xTelemetrySnapshot {
            power_mw: 1,
            ..Gp10xTelemetrySnapshot::default()
        };
        assert!(table.publish_power_volt_split_rail(
            0x01,
            1_050_000,
            240_000,
            250_000,
            200,
            || {
                mid = table.snapshot(0x01, 200);
            }
        ));
        // Mid-publication snapshot sees odd slot_gen and rejects rather than pairing 240 W with old 900 mV.
        assert_eq!(mid, Gp10xTelemetrySnapshot::default());

        let after = table.snapshot(0x01, 200);
        assert_eq!(after.power_mw, 240_000);
        assert_eq!(after.volt_uv, 1_050_000);
        assert!(after.boost3_active);
    }

    #[test]
    fn cap_below_floor_is_honored_on_normal_and_fail_closed_paths() {
        let mut gov = Boost3Governor::new();
        gov.reset_at(10);
        // cap_idx=10 < floor_idx=25 <= rated_idx=25: light load must hold at 10, never lift to 25.
        let o = gov.step_with_floor(
            Some(50),
            Some(100_000),
            Boost3FaultKind::None,
            47,
            25,
            25,
            10,
            250_000,
            84,
            false,
        );
        assert_eq!(o.target_idx, 10);

        // Starting at 20 with cap=10: telemetry fault and thermal denial both fail closed to <= 10.
        gov.reset_at(20);
        let fault = gov.step_with_floor(
            None,
            None,
            Boost3FaultKind::PowerRpcError,
            47,
            25,
            0,
            10,
            250_000,
            84,
            false,
        );
        assert!(fault.fail_closed);
        assert_eq!(fault.target_idx, 10);

        gov.reset_at(20);
        let denied = gov.step_with_floor(
            Some(90),
            Some(150_000),
            Boost3FaultKind::None,
            47,
            25,
            0,
            10,
            250_000,
            84,
            true,
        );
        assert!(denied.fail_closed);
        assert_eq!(denied.target_idx, 10);
    }

    #[test]
    fn over_cap_holdoff_prevents_floor_jump_on_following_deadband_tick() {
        let mut gov = Boost3Governor::new();
        gov.reset_at(10);
        // Over-cap with floor=25 > cur=10 holds at 10 and arms cap_holdoff_ticks.
        let over = gov.step_with_floor(
            Some(60),
            Some(270_000),
            Boost3FaultKind::None,
            47,
            25,
            25,
            46,
            250_000,
            84,
            false,
        );
        assert_eq!(over.target_idx, 10);

        // Immediate following deadband tick (240 W <= 250 W) must stay at 10, not slam 10 -> 25.
        let deadband = gov.step_with_floor(
            Some(60),
            Some(240_000),
            Boost3FaultKind::None,
            47,
            25,
            25,
            46,
            250_000,
            84,
            false,
        );
        assert_eq!(deadband.target_idx, 10);
    }

    #[test]
    fn pmgr_record_load_unpublished_err_never_marks_owned() {
        let mut pmgr = PmgrOwnership::Unloaded;
        let err = NvStatus::INVALID_ARGUMENT;
        assert_eq!(pmgr.record_load(Err(err), false, true), Err(err));
        assert!(!pmgr.is_owned());
        assert!(!pmgr.requires_falcon_reset());
        // Unhealthy transport still blocks legacy fallback without falsely claiming PMGR ownership.
        assert_eq!(pmgr.resolve_setup_fallback(true, err), Err(err));
    }

    #[test]
    fn below_floor_near_cap_holds_and_climbs_bounded_with_headroom() {
        let mut gov = Boost3Governor::new();
        gov.reset_at(10);
        // 249 W vs 250 W cap with cur=10 < floor=25 must hold at 10 (inside soft-brake/deadband).
        let near_cap = gov.step_with_floor(
            Some(60),
            Some(249_000),
            Boost3FaultKind::None,
            47,
            25,
            25,
            46,
            250_000,
            84,
            false,
        );
        assert_eq!(near_cap.target_idx, 10);

        // Fresh below-floor state with ample headroom (150 W vs 250 W) climbs by +2, never jumping 10 -> 25.
        gov.reset_at(10);
        let climb = gov.step_with_floor(
            Some(60),
            Some(150_000),
            Boost3FaultKind::None,
            47,
            25,
            25,
            46,
            250_000,
            84,
            false,
        );
        assert_eq!(climb.target_idx, 12);
    }

    #[test]
    fn first_recovery_sample_enforces_limits_before_boost_resumes() {
        for (temp, power, target, holdoff) in [
            (70, 258_000, 17, BOOST3_CAP_HOLDOFF_TICKS),
            (84, 120_000, 23, BOOST3_SOFT_HOLDOFF_TICKS),
        ] {
            let mut gov = Boost3Governor::new();
            gov.reset_at(25);
            let step = |gov: &mut Boost3Governor, temp, power, fault| {
                gov.step_with_floor(Some(temp), power, fault, 47, 25, 0, 46, 200_000, 84, false)
            };
            let fault = step(&mut gov, 70, None, Boost3FaultKind::PowerRpcError);
            assert!(fault.fail_closed);
            let first = step(&mut gov, temp, Some(power), Boost3FaultKind::None);
            assert!(!first.recovered);
            assert_eq!(first.target_idx, target);
            assert_eq!(gov.cap_holdoff_ticks, holdoff);
            let second = step(&mut gov, 70, Some(120_000), Boost3FaultKind::None);
            assert!(second.recovered);
            assert_eq!(second.target_idx, target);
        }
    }

    #[test]
    fn cap_holdoff_survives_fault_recovery_and_thermal_denial() {
        let mut gov = Boost3Governor::new();
        gov.reset_at(10);
        // Over-cap tick arms 48-tick holdoff and holds at 10.
        let over = gov.step_with_floor(
            Some(60),
            Some(270_000),
            Boost3FaultKind::None,
            47,
            25,
            25,
            46,
            250_000,
            84,
            false,
        );
        assert_eq!(over.target_idx, 10);

        // Transient PowerRpcError + thermal denial must not zero cap_holdoff_ticks.
        let fault = gov.step_with_floor(
            Some(60),
            None,
            Boost3FaultKind::PowerRpcError,
            47,
            25,
            25,
            46,
            250_000,
            84,
            false,
        );
        assert!(fault.fail_closed);
        assert_eq!(fault.target_idx, 10);

        let denied = gov.step_with_floor(
            Some(60),
            Some(150_000),
            Boost3FaultKind::None,
            47,
            25,
            25,
            46,
            250_000,
            84,
            true,
        );
        assert!(denied.fail_closed);
        assert_eq!(denied.target_idx, 10);

        // First good sample stays in recovery; second exits recovery into regulating path, where
        // the preserved holdoff must still block climbing at 150 W (and deadband holds at 240 W).
        let rec1 = gov.step_with_floor(
            Some(60),
            Some(150_000),
            Boost3FaultKind::None,
            47,
            25,
            25,
            46,
            250_000,
            84,
            false,
        );
        assert!(!rec1.recovered);
        assert_eq!(rec1.target_idx, 10);

        let rec2 = gov.step_with_floor(
            Some(60),
            Some(150_000),
            Boost3FaultKind::None,
            47,
            25,
            25,
            46,
            250_000,
            84,
            false,
        );
        assert!(rec2.recovered);
        assert_eq!(rec2.target_idx, 10);
    }

    #[test]
    fn over_cap_hold_below_floor_reports_unmet_after_five_ticks() {
        let mut gov = Boost3Governor::new();
        gov.reset_at(10);
        for tick in 1..=6 {
            let out = gov.step_with_floor(
                Some(60),
                Some(270_000),
                Boost3FaultKind::None,
                47,
                25,
                25,
                46,
                250_000,
                84,
                false,
            );
            assert_eq!(out.target_idx, 10);
            assert_eq!(out.power_limit_unmet, tick >= 5);
            assert_eq!(out.power_limit_unmet_entered, tick == 5);
        }
        assert!(gov.is_power_limit_unmet());
    }

    #[test]
    fn record_transition_failure_clamps_to_cap_idx() {
        let mut gov = Boost3Governor::new();
        gov.reset_at(30);
        gov.record_transition_failure_at(25, 10);
        assert!(gov.is_latched());
        assert_eq!(gov.current_idx(), 10);
    }

    #[test]
    fn boost3_governor_allows_cold_zero_and_subzero_readings() {
        let mut gov = Boost3Governor::new();
        for temp in [Some(0), Some(-1), Some(-15), Some(-40)] {
            let out = gov.step_checked(
                temp,
                Some(120_000),
                Boost3FaultKind::None,
                19,
                18,
                250_000,
                84,
                false,
            );
            assert!(!out.fail_closed, "cold temp {temp:?} must not fail closed");
            assert!(!out.latched, "cold temp {temp:?} must not latch");
        }
        // Out-of-range temperatures outside DIE_TEMP_MIN_C..=DIE_TEMP_MAX_C fail closed
        // instead of entering the boost ramp-up path.
        for bad in [
            Some(DIE_TEMP_MIN_C - 1),
            Some(DIE_TEMP_MAX_C + 1),
            Some(i32::MIN),
        ] {
            let mut g = Boost3Governor::new();
            g.reset_at(10);
            let out = g.step_checked(
                bad,
                Some(120_000),
                Boost3FaultKind::None,
                19,
                18,
                250_000,
                84,
                false,
            );
            assert!(
                out.fail_closed,
                "out-of-range temp {bad:?} must fail closed"
            );
            assert_eq!(
                out.target_idx, 0,
                "out-of-range temp {bad:?} must fail closed to rated"
            );
        }
        assert!(
            gov.current_idx() > 0,
            "cold ambient should still boost normally"
        );
    }
}
