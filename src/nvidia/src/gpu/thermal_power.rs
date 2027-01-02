//! Thermal & Power telemetry helpers for NVIDIA 580.178.04 (Maxwell–Blackwell).
//!
//! Includes:
//! - Fixed-point `NvTemp` (`SFXP24_8` signed 24.8 °C) conversion used by
//!   `NV2080_CTRL_CMD_THERMAL_*` (`0x208005xx`) and `NV_THERM_I2CS_SENSOR_00`.
//! - Exact `_nv058425rm` (`0x20802069` utilization query) domain mapping and
//!   `0..=100%` clamping.

use crate::gpu::gr_golden::is_pri_error;

/// Base BAR0 register for `NV_THERM_TEMP1_SENSOR_TSENSE(i)` (`0x20460 + i * 4`,
/// verified in `_nv059300rm`, `_nv059302rm`, `_nv059303rm`).
pub const NV_THERM_TEMP1_SENSOR_TSENSE_BASE: u32 = 0x0002_0460;

/// Read one GV100 indexed temperature at the selected provider.
pub fn gv100_tsense(provider: u8, read: impl FnOnce(u32) -> Option<u32>) -> Option<NvTemp> {
    // The stock GV100 HAL exposes ten indices (`_nv058972rm`).
    if provider >= 10 {
        return None;
    }
    DieSensor::Indexed.decode(read(
        NV_THERM_TEMP1_SENSOR_TSENSE_BASE + u32::from(provider) * 4,
    )?)
}

/// Single-sensor BAR0 register `NV_THERM_TEMP1_SENSOR_TSENSE_0` (`0x200f8`,
/// verified in `_nv059301rm`).
pub const NV_THERM_TEMP1_SENSOR_TSENSE_0: u32 = 0x0002_00f8;

/// Fixed-point 24.8 signed Celsius (`NvTemp`, 1/256 °C per LSB).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct NvTemp(pub i32);

impl NvTemp {
    pub const fn from_celsius(c: i32) -> Self {
        Self(c << 8)
    }

    pub const fn whole_celsius(self) -> i32 {
        self.0 >> 8
    }

    /// Decodes a raw `NV_THERM_TEMP1_SENSOR_TSENSE` (`0x20460 + idx*4`) register word matching
    /// 580.178.04 `_nv059300rm` / `_nv059302rm` / `_nv059303rm`:
    /// bits `[16:3]` hold signed 14-bit fixed-point (9.5 °C), sign-extended and scaled to 24.8 (`<< 3`).
    pub const fn from_tsense_raw(raw: u32) -> Self {
        Self((((raw << 15) as i32) >> 18) << 3)
    }

    /// Decodes a Turing/Ampere `0x20460` TSENSE reading matching `_nv059300rm`:
    /// bit 30 (`0x4000_0000`) must be set or the sensor is in `NV_ERR_INVALID_STATE` (`0x40`).
    pub const fn decode_tsense_turing(raw: u32) -> Option<Self> {
        if (raw & 0x4000_0000) == 0 {
            None
        } else {
            Some(Self::from_tsense_raw(raw))
        }
    }

    /// Decodes a `0x20460` TSENSE reading matching `_nv059302rm`/`_nv059303rm` (Pascal, GV100):
    /// bits `[30:29]` (`(raw >> 29) & 3`) must be non-zero or the sensor is invalid (`0x40`).
    pub const fn decode_tsense_ada(raw: u32) -> Option<Self> {
        if ((raw >> 29) & 3) == 0 {
            None
        } else {
            Some(Self::from_tsense_raw(raw))
        }
    }

    /// Decodes a `0x200f8` single-sensor TSENSE reading matching `_nv059301rm`:
    /// `sensor_idx != 0` returns `Err(0x56)` (`NV_ERR_NOT_SUPPORTED`),
    /// `(raw >> 29) & 3 == 0` returns `Err(0x40)` (`NV_ERR_INVALID_STATE`),
    /// otherwise returns `Ok(Self::from_tsense_raw(raw))`.
    pub const fn decode_tsense_0x200f8(sensor_idx: u8, raw: u32) -> Result<Self, u32> {
        if sensor_idx != 0 {
            return Err(0x56);
        }
        if ((raw >> 29) & 3) == 0 {
            return Err(0x40);
        }
        Ok(Self::from_tsense_raw(raw))
    }

    /// Temperature for the thermal control tick from the live `0x20460` and `0x20400` words.
    ///
    /// A PRI error or bus-loss word is not a reading. GM107 has no `0x20460` and returns
    /// `0xbadf5040`, which has bit 29 set and would decode to -175.75 °C. Falls back to the
    /// integer `0x20400` sensor; `None` when neither word is usable.
    pub const fn from_control_sensors(tsense: u32, i2cs: u32) -> Option<Self> {
        if let Some(temp) = DieSensor::Indexed.decode(tsense) {
            return Some(temp);
        }
        match i2cs_celsius(i2cs) {
            Some(celsius) => Some(Self::from_celsius(celsius)),
            None => None,
        }
    }
}

/// `0x20400`, read as whole degrees in bits 8:0. nvidia_rs's sensor for chips whose stock
/// sensor is not modelled here ([`DieSensor::for_chip_index`] gives `None`). Stock 580.178.04
/// reads no such register on the chips it is modelled for (`therm_sensor_vectors.rs`).
pub const I2CS_SENSOR: u32 = 0x0002_0400;

/// The whole degrees of a `0x20400` word, `None` for a PRI error, all ones, 0 or above 125.
const fn i2cs_celsius(raw: u32) -> Option<i32> {
    let celsius = raw & 0x1ff;
    if is_pri_error(raw) || celsius == 0 || celsius > 125 {
        None
    } else {
        Some(celsius as i32)
    }
}

/// The internal temperature sensor that 580.178.04 reads for a chip: the function the thermal
/// HAL constructor `_nv006048rm` stores at slot `+0x1b0` for the chip index
/// (`therm_sensor_vectors.rs`, from `tools/generate_therm_sensor_oracle.py`). The temperature
/// path (`_nv059099rm`) asks it for sensor 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DieSensor {
    /// `_nv059301rm`: one sensor at `0x200f8` (chip indices `0x18..=0x1c`, GM107 to GM206).
    Single,
    /// `_nv059302rm` / `_nv059303rm`: sensor 0 at `0x20460` (chip indices `0x1d..=0x22`, GP100
    /// to GP108, then `0x23` (GV100), `0x25..=0x29` (Turing TU102–TU117) and `0x2a` (GA100)).
    Indexed,
    /// `_nv059300rm`: sensor 0 at `0x20460` with the bit-30 validity rule (chip indices
    /// `0x2b..=0x2f` Ampere GA102–GA107, `0x33` GA10x, `0x34..=0x38` Ada AD102–AD107,
    /// `0x3b`, `0x3c` GH100).
    Gsp,
}

impl DieSensor {
    /// `None` where stock stores `_nv059299rm` (no sensor, `NOT_SUPPORTED`).
    pub const fn for_chip_index(index: u32) -> Option<Self> {
        let bit = 1u32 << (index & 0x1f);
        match index >> 5 {
            0 if 0x1f00_0000 & bit != 0 => Some(Self::Single),
            0 if 0xe000_0000 & bit != 0 => Some(Self::Indexed),
            1 if 0x0000_07ef & bit != 0 => Some(Self::Indexed),
            1 if 0x19f8_f800 & bit != 0 => Some(Self::Gsp),
            _ => None,
        }
    }

    /// The sensor of a chip, by its stock chip index: the legacy Maxwell/Pascal profile
    /// index where one exists, otherwise the index of the matching 580 chip tuple (`CHIPS`,
    /// whose entry `n` is the `_nv006048rm` input; Turing through Hopper). `None` for every
    /// other chip: those keep [`I2CS_SENSOR`] (GV100 is not in the profiles; its own control
    /// tick already reads `0x20460`).
    pub fn for_pmc_boot0(boot0: u32) -> Option<Self> {
        if let Some(profile) = crate::gpu::legacy_hal::chip::profile_for_pmc_boot(boot0, 0) {
            return Self::for_chip_index(profile.hal_index);
        }
        let arch = (boot0 >> 24) & 0x1f;
        if arch < 0x16 {
            // Pre-Turing (GV100): its own control tick reads 0x20460 and the temperature
            // path keeps the 0x20400 sensor.
            return None;
        }
        let impl_id = (boot0 >> 20) & 0x0f;
        let (index, _) = crate::hardware::CHIPS
            .iter()
            .enumerate()
            .find(|(_, t)| t.soc == 0 && t.architecture == arch && t.implementation == impl_id)?;
        Self::for_chip_index(index as u32)
    }

    /// The register stock reads for sensor 0.
    pub const fn register(self) -> u32 {
        match self {
            Self::Single => NV_THERM_TEMP1_SENSOR_TSENSE_0,
            Self::Indexed | Self::Gsp => NV_THERM_TEMP1_SENSOR_TSENSE_BASE,
        }
    }

    /// The reading of a sensor 0 word, as stock decodes it: `None` when bits 30:29 are 0
    /// (stock's `INVALID_STATE`). Also `None` for a PRI error or all-ones word, which stock
    /// does not test: it reads only a register the chip has, so such a word is a lost bus.
    pub const fn decode(self, raw: u32) -> Option<NvTemp> {
        if is_pri_error(raw) {
            return None;
        }
        match self {
            Self::Single => match NvTemp::decode_tsense_0x200f8(0, raw) {
                Ok(temp) => Some(temp),
                Err(_) => None,
            },
            Self::Indexed => NvTemp::decode_tsense_ada(raw),
            Self::Gsp => NvTemp::decode_tsense_turing(raw),
        }
    }
}

/// The one register [`die_temperature_celsius`] reads for `sensor`: sensor 0 of the chip's die
/// sensor, or [`I2CS_SENSOR`] when the chip's sensor is not modelled.
pub const fn temperature_register(sensor: Option<DieSensor>) -> u32 {
    match sensor {
        Some(sensor) => sensor.register(),
        None => I2CS_SENSOR,
    }
}

/// The GPU temperature in whole degrees (`GpuFacts::temp_celsius`) from the word of
/// [`temperature_register`]. `read` is called once, with that register. `None` when the word
/// is no reading or the signed fixed-point temperature is outside `-40.0..=125.0` °C (or
/// `1..=125` °C for legacy unsigned [`I2CS_SENSOR`]). Degrees are rounded down, as
/// `NvTemp::whole_celsius` does, so the 1/32 °C fraction is not kept. One read, no retry:
/// stock's `_nv059099rm` spins on an invalid word until the GPU timeout, which the callers
/// (holding the RM API lock) do not (`reports/therm-sensor-rea/README.md`).
/// Lowest plausible signed die temperature accepted from hardware TSENSE sensors (-40 °C).
pub const DIE_TEMP_MIN_C: i32 = -40;
/// Highest plausible signed die temperature accepted from hardware TSENSE sensors (+125 °C).
pub const DIE_TEMP_MAX_C: i32 = 125;

pub fn die_temperature_celsius(
    sensor: Option<DieSensor>,
    read: impl FnOnce(u32) -> u32,
) -> Option<i32> {
    let raw = read(temperature_register(sensor));
    let Some(sensor) = sensor else {
        return i2cs_celsius(raw);
    };
    let temp = sensor.decode(raw)?;
    (NvTemp::from_celsius(DIE_TEMP_MIN_C)..=NvTemp::from_celsius(DIE_TEMP_MAX_C))
        .contains(&temp)
        .then_some(temp.whole_celsius())
}

/// Maps `0x20802069` (`_nv058425rm`) public utilization domain (`1` = GPU/GPC, `2` = FB/MCLK)
/// to the internal clock domain bit (`1` or `0x100000`).
pub const fn utilization_internal_domain(public_domain: u32) -> Option<u32> {
    match public_domain {
        1 => Some(0x0000_0001),
        2 => Some(0x0010_0000),
        _ => None,
    }
}

/// Clamps raw utilization percentage to `0..=100` matching `_nv058425rm` (`< 0x65`).
pub const fn clamp_utilization_pct(raw_pct: u32) -> u32 {
    if raw_pct < 0x65 {
        raw_pct
    } else {
        100
    }
}

/// RM status codes used by PMGR/Thermal/Perf/Fan control handlers in 580.178.04.
pub mod pmgr_status {
    pub const NV_OK: u32 = 0x00;
    pub const NV_ERR_INVALID_ARGUMENT: u32 = 0x1f;
    pub const NV_ERR_INVALID_STATE: u32 = 0x40;
    pub const NV_ERR_NOT_SUPPORTED: u32 = 0x56;
}

/// Public clock domains (`NV2080_CTRL_CLK_DOMAIN_*`) across Maxwell–Blackwell.
pub mod clk_domain {
    pub const GPC2CLK: u32 = 0x0000_0001;
    pub const XBAR2CLK: u32 = 0x0000_0002;
    pub const LTC2CLK: u32 = 0x0000_0004;
    pub const MCLK: u32 = 0x0000_0010;
    pub const HOSTCLK: u32 = 0x0000_0020;
    pub const SYS2CLK: u32 = 0x0000_0080;
    pub const HUB2CLK: u32 = 0x0000_0100;
    pub const PWRCLK: u32 = 0x0000_0200;
    pub const UTILSCLK: u32 = 0x0000_0400;
    pub const PCIEGENCLK: u32 = 0x0000_0800;
    pub const GPCCLK: u32 = 0x0010_0000;
}

/// Perf P-state entry describing target clock frequencies (kHz) and voltage (uV).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PStateEntry {
    /// P-state number (`0` = P0 max perf, `8` = P8 idle, `12` = P12).
    pub pstate_id: u8,
    pub gpc_khz: u32,
    pub mclk_khz: u32,
    pub sys_khz: u32,
    pub xbar_khz: u32,
    pub voltage_uv: u32,
    pub pcie_gen: u8,
}

/// Clock & P-state domain table for a GPU (no-std fixed capacity).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClockPerfTable {
    pub supported_domains: u32,
    pub current_pstate: u8,
    pub perf_counters: [u32; 5],
    pub pstates: [PStateEntry; 4],
    pub pstate_count: u8,
}

impl ClockPerfTable {
    /// Hardware-faithful Tesla V100 (GV100) SXM2-32GB P-state & clock domain defaults.
    pub const fn gv100_default() -> Self {
        Self {
            supported_domains: clk_domain::GPC2CLK
                | clk_domain::XBAR2CLK
                | clk_domain::MCLK
                | clk_domain::SYS2CLK
                | clk_domain::HUB2CLK
                | clk_domain::PWRCLK
                | clk_domain::UTILSCLK
                | clk_domain::PCIEGENCLK
                | clk_domain::GPCCLK,
            current_pstate: 0,
            perf_counters: [0; 5],
            pstates: [
                PStateEntry {
                    pstate_id: 0,
                    gpc_khz: 1_530_000,
                    mclk_khz: 877_000,
                    sys_khz: 1_380_000,
                    xbar_khz: 1_380_000,
                    voltage_uv: 850_000,
                    pcie_gen: 3,
                },
                PStateEntry {
                    pstate_id: 2,
                    gpc_khz: 1_200_000,
                    mclk_khz: 877_000,
                    sys_khz: 1_100_000,
                    xbar_khz: 1_100_000,
                    voltage_uv: 780_000,
                    pcie_gen: 3,
                },
                PStateEntry {
                    pstate_id: 8,
                    gpc_khz: 135_000,
                    mclk_khz: 405_000,
                    sys_khz: 135_000,
                    xbar_khz: 135_000,
                    voltage_uv: 650_000,
                    pcie_gen: 1,
                },
                PStateEntry {
                    pstate_id: 0,
                    gpc_khz: 0,
                    mclk_khz: 0,
                    sys_khz: 0,
                    xbar_khz: 0,
                    voltage_uv: 0,
                    pcie_gen: 0,
                },
            ],
            pstate_count: 3,
        }
    }

    /// Validates a single requested domain bit matching `_nv058684rm` (`0x20802607`):
    /// must be non-zero, a single power-of-two bit (`(dom & (dom - 1)) == 0`), and
    /// present in `supported_domains`. Returns `Ok(())` or `Err(NV_ERR_INVALID_ARGUMENT)`.
    pub const fn validate_single_domain(&self, domain_bit: u32) -> Result<(), u32> {
        if domain_bit == 0 {
            return Ok(());
        }
        if (domain_bit & domain_bit.wrapping_sub(1)) != 0
            || (domain_bit & self.supported_domains) == 0
        {
            return Err(pmgr_status::NV_ERR_INVALID_ARGUMENT);
        }
        Ok(())
    }

    /// Exact `_nv058506rm` (`0x20802069` perf counter lookup):
    /// `index < 5` returns `Ok(perf_counters[index])`, otherwise `Err(0x1f)`.
    pub const fn get_perf_counter(&self, index: u32) -> Result<u32, u32> {
        if index < 5 {
            Ok(self.perf_counters[index as usize])
        } else {
            Err(pmgr_status::NV_ERR_INVALID_ARGUMENT)
        }
    }

    /// Looks up a P-state entry by `pstate_id` (`0`, `2`, `8`, ...).
    pub const fn pstate(&self, pstate_id: u8) -> Option<PStateEntry> {
        let mut i = 0usize;
        let count = self.pstate_count as usize;
        while i < count && i < self.pstates.len() {
            if self.pstates[i].pstate_id == pstate_id {
                return Some(self.pstates[i]);
            }
            i += 1;
        }
        None
    }

    /// Transitions to a supported P-state, returning the active entry.
    pub fn set_pstate(&mut self, pstate_id: u8) -> Result<PStateEntry, u32> {
        if let Some(entry) = self.pstate(pstate_id) {
            self.current_pstate = pstate_id;
            Ok(entry)
        } else {
            Err(pmgr_status::NV_ERR_INVALID_ARGUMENT)
        }
    }
}

/// PMU RPC message header/payload matching `_nv058606rm` (`0x20802620` -> `_nv060790rm`).
///
/// In 580.178.04 `_nv058606rm`, the 16-byte PMU RPC packet is laid out as:
/// - `bytes[0..2]` (`u16` LE): `0x0009` for policy type `0`, `0x0109` for policy types `1` / `2`.
/// - `bytes[8]`: policy type (`0`, `1`, or `2`).
/// - `bytes[9]`: target flag (for policy type `2`).
/// - `bytes[12..16]` (`u32` LE): limit value in mW (for policy type `1`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PmuRpcPacket {
    pub unit_id: u8,
    pub flags: u8,
    pub policy_type: u8,
    pub target_flag: u8,
    pub limit_value: u32,
}

impl PmuRpcPacket {
    /// Encodes a 16-byte PMU RPC buffer matching `_nv058606rm` bit-for-bit.
    pub const fn encode_pwr_policy(
        policy_type: u8,
        target_flag: u8,
        limit_mw: u32,
    ) -> Result<[u8; 16], u32> {
        let mut buf = [0u8; 16];
        match policy_type {
            0 => {
                buf[0] = 0x09;
            }
            1 => {
                buf[0] = 0x09;
                buf[1] = 0x01;
                buf[8] = 1;
                let le = limit_mw.to_le_bytes();
                buf[12] = le[0];
                buf[13] = le[1];
                buf[14] = le[2];
                buf[15] = le[3];
            }
            2 => {
                buf[0] = 0x09;
                buf[1] = 0x01;
                buf[8] = 2;
                buf[9] = target_flag;
            }
            _ => return Err(pmgr_status::NV_ERR_NOT_SUPPORTED),
        }
        Ok(buf)
    }

    /// Decodes a 16-byte PMU RPC buffer back into structured fields.
    pub const fn decode_pwr_policy(buf: &[u8; 16]) -> Result<Self, u32> {
        if buf[0] != 0x09 {
            return Err(pmgr_status::NV_ERR_INVALID_ARGUMENT);
        }
        let policy_type = buf[8];
        if policy_type > 2 {
            return Err(pmgr_status::NV_ERR_NOT_SUPPORTED);
        }
        let limit_value = u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]);
        Ok(Self {
            unit_id: buf[0],
            flags: buf[1],
            policy_type,
            target_flag: buf[9],
            limit_value,
        })
    }
}

/// Power policy state matching `_nv058605rm` (`0x20802609`) and `_nv058606rm` (`0x20802620`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PowerPolicyState {
    /// Disabled flag (`pmgr + 0x152`): when `true`, handlers return `NV_ERR_NOT_SUPPORTED`.
    pub disabled: bool,
    /// `pmgr + 0xaec`: policy mask / header word.
    pub policy_mask: u32,
    /// `pmgr + 0xaf0..0xb18`: 10 policy limit/status words (mW).
    pub limit_words: [u32; 10],
    /// `pmgr + 0xbb0`: active policy type (`0` = default, `1` = mW cap, `2` = target flag).
    pub policy_type: u8,
    /// `pmgr + 0xbb1`: target flag for type 2.
    pub target_flag: u8,
    /// `pmgr + 0xbb4`: active power cap in milliwatts.
    pub limit_mw: u32,
    /// Hardware minimum/default/maximum power limits in milliwatts.
    pub min_limit_mw: u32,
    pub default_limit_mw: u32,
    pub max_limit_mw: u32,
}

impl PowerPolicyState {
    /// Tesla V100 SXM2-32GB (300W TDP, 100W..300W cap range).
    pub const fn gv100_default() -> Self {
        Self {
            disabled: false,
            policy_mask: 0x0000_0001,
            limit_words: [300_000, 300_000, 100_000, 300_000, 0, 0, 0, 0, 0, 0],
            policy_type: 1,
            target_flag: 0,
            limit_mw: 300_000,
            min_limit_mw: 100_000,
            default_limit_mw: 300_000,
            max_limit_mw: 300_000,
        }
    }

    /// Serializes the exact 0x38-byte `NV2080_CTRL_PMGR_PWR_POLICY_STATUS` payload
    /// matching `_nv058605rm` (`0x20802609`).
    pub fn serialize_status_0x38(&self, out: &mut [u8; 0x38]) -> Result<(), u32> {
        if self.disabled {
            return Err(pmgr_status::NV_ERR_NOT_SUPPORTED);
        }
        *out = [0u8; 0x38];
        crate::le::idx::put_u32(out, 0, self.policy_mask);
        let mut i = 0usize;
        while i < 10 {
            let off = 4 + i * 4;
            crate::le::idx::put_u32(out, off, self.limit_words[i]);
            i += 1;
        }
        out[0x2c] = self.policy_type;
        out[0x31] = self.target_flag;
        crate::le::idx::put_u32(out, 0x34, self.limit_mw);
        Ok(())
    }

    /// Applies a `0x20802620` (`_nv058606rm`) update and returns the exact 16-byte PMU RPC payload.
    pub fn apply_control_0x38(&mut self, inp: &[u8; 0x38]) -> Result<[u8; 16], u32> {
        if self.disabled {
            return Err(pmgr_status::NV_ERR_NOT_SUPPORTED);
        }
        let policy_type = inp[0x2c];
        let target_flag = inp[0x31];
        let limit_mw = crate::le::idx::u32(inp, 0x34);
        let rpc = PmuRpcPacket::encode_pwr_policy(policy_type, target_flag, limit_mw)?;

        self.policy_mask = crate::le::idx::u32(inp, 0);
        let mut i = 0usize;
        while i < 10 {
            let off = 4 + i * 4;
            self.limit_words[i] = crate::le::idx::u32(inp, off);
            i += 1;
        }
        self.policy_type = policy_type;
        self.target_flag = target_flag;
        if policy_type == 1 {
            let lo = self.min_limit_mw.min(self.max_limit_mw);
            let hi = self.min_limit_mw.max(self.max_limit_mw);
            self.limit_mw = limit_mw.clamp(lo, hi);
        }
        Ok(rpc)
    }

    /// Sets the enforced power cap in milliwatts, clamping/validating against `[min, max]`.
    pub fn set_power_limit_mw(&mut self, limit_mw: u32) -> Result<[u8; 16], u32> {
        if self.disabled {
            return Err(pmgr_status::NV_ERR_NOT_SUPPORTED);
        }
        if limit_mw < self.min_limit_mw || limit_mw > self.max_limit_mw {
            return Err(pmgr_status::NV_ERR_INVALID_ARGUMENT);
        }
        self.policy_type = 1;
        self.limit_mw = limit_mw;
        self.limit_words[0] = limit_mw;
        PmuRpcPacket::encode_pwr_policy(1, self.target_flag, limit_mw)
    }
}

/// Closed-loop & open-loop GPC NAFLL power-cap governor (`#136`, `#853`).
///
/// Enforces `nvidia-smi -pl <watts>` (`gpu.power_limit_mw`) live inside the 5 Hz (`200 ms`)
/// power-cap loop:
/// - When live board power (`hw_power_mw: Some(mw)`) is available, steps GPC NAFLL down
///   proportionally to overshoot (`((mw - limit_mw) / 4_000).clamp(2, 24)` NDIV per tick, and a
///   tick each 50 ms until the power is at the limit: [`Self::wants_fast_tick`])
///   so a 95 W overshoot (`280 W -> 185 W`) converges within `<= 2 s`, and steps back up smoothly
///   (`((limit_mw - mw) / 15_000).clamp(2, 6)` NDIV) once power sits >= 10 W below the limit.
/// - A tick without a reading (`hw_power_mw: None`) keeps the last cap once a tick has had one, or goes lower if the
///   estimate from `limit_mw` below is lower. The kept cap stays stored.
/// - When no live power sensor is present (no reading yet, e.g., third-party SXM2-to-PCIe
///   adapters), proportionally caps GPC NAFLL between boot floor (`74` = 555 MHz) and `target_ndiv`
///   according to `limit_mw / max_tdp_mw`.
/// - A board with limits on single power inputs that has no reading gets the floor
///   ([`Self::tick_without_reading`]).
/// - Until something lowers the cap, a reading within the limit sets it to `target_ndiv`, also to one that was raised
///   after the start (SD-136).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PowerCapGovernor {
    max_tdp_mw: u32,
    floor_ndiv: u16,
    closed_loop_cap: u16,
    /// The power limit lowered `closed_loop_cap`, and it has not reached the target again.
    limiting: bool,
    /// A lowered cap cannot rise in this tick: the power is too close to the limit (or above it), or a reading is
    /// missing after there was one.
    holding: bool,
    /// At least once the power was above the limit, or something else held `closed_loop_cap` below the target: an outside
    /// cap, the estimate from the limit, a refused [`Self::follow_late_raise`] or, at the first reading, the clock of the
    /// start. Also if it climbed back.
    lowered: bool,
    /// The next tick may raise the cap to its target in one step ([`Self::follow_late_raise`]).
    late_raise: bool,
    /// A [`Self::tick`] has had a power reading.
    measured: bool,
    /// The estimate from the limit of the last tick that missed its reading after that, else `u16::MAX`.
    limit_cap: u16,
    /// The time of the last tick at which the power cap alone held the clock below the rated
    /// clock, and the cap of that tick ([`Self::count_capped_ns`]).
    capped: Option<(u64, u16)>,
    /// The power of this tick is above the limit, and the cap can go lower.
    stepping_down: bool,
    /// Load-lowered cap state: waits for 200 ms of work (`work_us`) to rise; `idle` hides bit 0.
    found_by_load: bool,
    work_us: u32,
    idle: bool,
}

/// Bit of the active clock event reasons (`0x2080a081` `+0x4c`) that NVML shows as SW Power Cap.
pub const CLOCK_REASON_SW_POWER_CAP: u32 = 1 << 0;
/// The bit that NVML shows as SW Thermal Slowdown.
pub const CLOCK_REASON_SW_THERMAL: u32 = 1 << 1;

impl PowerCapGovernor {
    /// The cap rises only while the power is more than this below the limit.
    const HOLD_BAND_MW: u32 = 10_000;

    pub const fn new(max_tdp_mw: u32, floor_ndiv: u16, initial_ndiv: u16) -> Self {
        Self {
            max_tdp_mw,
            floor_ndiv,
            closed_loop_cap: initial_ndiv,
            limiting: false,
            holding: false,
            lowered: false,
            late_raise: false,
            measured: false,
            limit_cap: u16::MAX,
            capped: None,
            stepping_down: false,
            found_by_load: false,
            work_us: 0,
            idle: false,
        }
    }

    /// The time to count for SW Power Capping (stock divergence SD-136), in ns, for the interval
    /// from the last call to `now_ns`. The interval counts only if at its start the power alone
    /// held the clock (`reasons`, from a power reading) with a cap below `rated_gpc_mhz` (stock's
    /// reference point; 0 if unknown, then nothing counts), and if at its end the programmed clock
    /// (`live_ndiv`, `u16::MAX` for a clock that is not active) is still not above that cap, so
    /// a step that failed adds nothing. One interval adds at most 1 s.
    pub fn count_capped_ns(
        &mut self,
        now_ns: u64,
        live_ndiv: u16,
        power_cap: u16,
        reasons: u32,
        power_read: bool,
        rated_gpc_mhz: u32,
    ) -> u64 {
        let counted = match self.capped {
            Some((since, cap)) if live_ndiv <= cap => {
                now_ns.saturating_sub(since).min(1_000_000_000)
            }
            _ => 0,
        };
        // An NDIV step is 7.5 MHz.
        let below_rated = u32::from(power_cap) * 15 < rated_gpc_mhz.saturating_mul(2);
        self.capped = (reasons == CLOCK_REASON_SW_POWER_CAP && power_read && below_rated)
            .then_some((now_ns, power_cap));
        counted
    }

    /// The limit on the total power that also keeps one power input within its own limit (stock
    /// divergence SD-186): the total at which the input reaches `input_limit_mw` if its share stays
    /// the same. So [`Self::tick`] steps, holds and raises for an input as it does for the total.
    /// An input without a limit or a reading (0) changes nothing.
    pub fn limit_with_input(
        limit_mw: u32,
        total_mw: u32,
        input_limit_mw: u32,
        input_mw: u32,
    ) -> u32 {
        if limit_mw == 0 || input_limit_mw == 0 || input_mw == 0 || total_mw == 0 {
            return limit_mw;
        }
        let total_at_limit = u64::from(input_limit_mw) * u64::from(total_mw) / u64::from(input_mw);
        // At least 1: `tick` takes 0 for "no limit".
        total_at_limit.clamp(1, u64::from(limit_mw)) as u32
    }

    /// Computes the effective GPC NAFLL NDIV cap for a full-work tick ([`TickPace`]).
    pub fn tick(&mut self, limit_mw: u32, target_ndiv: u16, hw_power_mw: Option<u32>) -> u16 {
        self.tick_with_work(limit_mw, target_ndiv, hw_power_mw, TickPace::NORMAL_TICK_US)
    }

    /// Computes the effective GPC NAFLL NDIV cap for this tick with `work_us` of GPU work (SD-186).
    pub fn tick_with_work(
        &mut self,
        limit_mw: u32,
        target_ndiv: u16,
        hw_power_mw: Option<u32>,
        work_us: u32,
    ) -> u16 {
        // A missing answer must not raise the clock of a board that had a reading (SD-186).
        if hw_power_mw.is_none() && self.measured {
            self.limit_cap = self
                .limit_estimate(limit_mw, target_ndiv)
                .unwrap_or(u16::MAX);
            let cap = self.ceiling(limit_mw).min(target_ndiv);
            if self.limit_cap < self.closed_loop_cap {
                // The estimate is a power cap. It also ends a one-step raise ([`Self::follow_late_raise`]).
                self.limiting = true;
                self.lowered = true;
                self.late_raise = false;
            }
            self.limiting &= cap < target_ndiv;
            // Without a reading the cap does not rise, fast ticks end, and bit 0 returns in Active.
            self.holding = cap < target_ndiv;
            self.stepping_down = false;
            self.found_by_load &= cap < target_ndiv;
            self.work_us = 0;
            self.idle = false;
            return cap;
        }
        if hw_power_mw.is_some() {
            // The start was held below the target, for example at the floor because it got no reading (SD-186). 0 is no cap.
            self.lowered |= !self.measured
                && !self.late_raise
                && (1..target_ndiv).contains(&self.closed_loop_cap);
            self.measured = true;
            // On from the clock that was last allowed, so that the cap rises in the usual steps.
            self.closed_loop_cap = self.closed_loop_cap.min(self.limit_cap);
            self.limit_cap = u16::MAX;
        }
        let cap = self.next_cap(limit_mw, target_ndiv, hw_power_mw, work_us);
        // A thermal clamp also lowers the cap, but only power above the limit starts this state.
        let over_limit = hw_power_mw.is_none_or(|mw| mw > limit_mw);
        self.limiting = (self.limiting || over_limit) && cap < target_ndiv;
        self.holding = cap < target_ndiv
            && hw_power_mw.is_some_and(|mw| mw.saturating_add(Self::HOLD_BAND_MW) >= limit_mw);
        let above = limit_mw != 0 && hw_power_mw.is_some_and(|mw| mw > limit_mw);
        self.lowered |= above;
        self.stepping_down = above && cap > self.floor_ndiv;
        self.found_by_load = (self.found_by_load || above) && cap < target_ndiv;
        self.idle = work_us == 0 && !above && hw_power_mw.is_some();
        cap
    }

    /// Whether the next tick should come after 50 ms (stock divergence SD-186): the last reading
    /// was above the limit. Not at the floor, where a tick changes nothing.
    pub const fn wants_fast_tick(&self) -> bool {
        self.stepping_down && self.closed_loop_cap > self.floor_ndiv
    }

    /// The cap for a tick without a power reading on a board that has limits on its power inputs
    /// (stock divergence SD-186): the floor. Without a reading nothing shows that a higher clock
    /// keeps the limits, and no reading makes this governor go lower. With the next reading the
    /// cap rises from there in the usual steps, also after [`Self::follow_late_raise`].
    pub fn tick_without_reading(&mut self, target_ndiv: u16) -> u16 {
        self.late_raise = false;
        self.lowered = true;
        // Not the target, also if that is lower: 0 would mean "no limit" to `ceiling`.
        self.closed_loop_cap = self.floor_ndiv;
        self.limiting = self.floor_ndiv < target_ndiv;
        self.holding = false;
        self.stepping_down = false;
        self.found_by_load = false;
        self.work_us = 0;
        self.idle = false;
        self.floor_ndiv.min(target_ndiv)
    }

    /// Why the GPC clock is below `target_ndiv`, as `CLOCK_REASON_*` bits. `power_cap` is what
    /// [`Self::tick`] returned for this tick (`u16::MAX` without a power limit) and `thermal_cap`
    /// the ceiling of the thermal tier. Of the two caps, the lower one counts.
    pub const fn clock_reasons(&self, target_ndiv: u16, power_cap: u16, thermal_cap: u16) -> u32 {
        let mut reasons = 0;
        // While the thermal tier applies, the governor holds the cap of the tier: only a cap below it
        // is held by the power.
        if !self.idle
            && power_cap < target_ndiv
            && ((self.limiting && power_cap <= thermal_cap)
                || (self.holding && power_cap < thermal_cap))
        {
            reasons |= CLOCK_REASON_SW_POWER_CAP;
        }
        if thermal_cap < target_ndiv && thermal_cap <= power_cap {
            reasons |= CLOCK_REASON_SW_THERMAL;
        }
        reasons
    }

    fn next_cap(
        &mut self,
        limit_mw: u32,
        target_ndiv: u16,
        hw_power_mw: Option<u32>,
        work_us: u32,
    ) -> u16 {
        let late_raise = core::mem::take(&mut self.late_raise);
        if target_ndiv <= self.floor_ndiv || limit_mw == 0 {
            self.closed_loop_cap = target_ndiv;
            return target_ndiv;
        }
        if let Some(mw) = hw_power_mw {
            // A target that was raised applies at once if nothing has lowered the cap, but not above the limit.
            let follows = !self.lowered && !late_raise && mw <= limit_mw;
            if self.closed_loop_cap == 0 || self.closed_loop_cap > target_ndiv || follows {
                self.closed_loop_cap = target_ndiv;
            }
            let below_band = mw.saturating_add(Self::HOLD_BAND_MW) < limit_mw;
            self.work_us = if self.found_by_load && below_band {
                self.work_us.saturating_add(work_us)
            } else {
                0
            };
            if mw > limit_mw {
                let overshoot_mw = mw - limit_mw;
                let step = (overshoot_mw / 4_000).clamp(2, 24) as u16;
                self.closed_loop_cap = self
                    .closed_loop_cap
                    .saturating_sub(step)
                    .max(self.floor_ndiv);
            } else if below_band
                && (!self.found_by_load || self.work_us >= TickPace::NORMAL_TICK_US)
            {
                // One step, also after a tick that came late.
                self.work_us %= TickPace::NORMAL_TICK_US;
                let headroom_mw = limit_mw - mw;
                let step = if late_raise {
                    target_ndiv
                } else {
                    (headroom_mw / 15_000).clamp(2, 6) as u16
                };
                self.closed_loop_cap = self.closed_loop_cap.saturating_add(step).min(target_ndiv);
            } else if late_raise {
                // Too close to the limit: the cap stays and goes on in steps.
                self.lowered |= self.closed_loop_cap < target_ndiv;
            }
            return self.closed_loop_cap;
        }
        // Open-loop fallback when no live I2C/PMU power sensor is present.
        self.closed_loop_cap = self
            .limit_estimate(limit_mw, target_ndiv)
            .unwrap_or(target_ndiv);
        self.lowered |= self.closed_loop_cap < target_ndiv;
        self.closed_loop_cap
    }

    /// The cap that the limit alone gives, without a reading: from the floor to `target_ndiv` as `limit_mw` goes from
    /// 100 W to `max_tdp_mw`. `None` if the limit lowers nothing.
    fn limit_estimate(&self, limit_mw: u32, target_ndiv: u16) -> Option<u16> {
        if target_ndiv <= self.floor_ndiv || limit_mw == 0 || limit_mw >= self.max_tdp_mw {
            return None;
        }
        const IDLE_BASE_MW: u32 = 100_000;
        let span_mw = u64::from(self.max_tdp_mw.saturating_sub(IDLE_BASE_MW).max(1));
        let avail_mw = u64::from(limit_mw.saturating_sub(IDLE_BASE_MW)).min(span_mw);
        let ndiv_span = u64::from(target_ndiv.saturating_sub(self.floor_ndiv));
        let cap = self
            .floor_ndiv
            .saturating_add(((ndiv_span * avail_mw) / span_mw) as u16);
        Some(cap.clamp(self.floor_ndiv, target_ndiv))
    }

    /// The highest clock that a wake or a thermal restoration may set before the next [`Self::tick`]:
    /// the cap (or the lower estimate of a tick without a reading), or `u16::MAX` without a power limit or before the
    /// first cap.
    pub const fn ceiling(&self, limit_mw: u32) -> u16 {
        if limit_mw != 0 && self.closed_loop_cap > 0 {
            if self.limit_cap < self.closed_loop_cap {
                self.limit_cap
            } else {
                self.closed_loop_cap
            }
        } else {
            u16::MAX
        }
    }

    /// The cap of a tick that skips its power read. After a failed read it is one more [`Self::tick`] without a
    /// reading (SD-186), else the cap stays.
    pub fn skip_read(&mut self, limit_mw: u32, target_ndiv: u16, read_failed: bool) -> u16 {
        self.skip_read_with_work(limit_mw, target_ndiv, read_failed, TickPace::NORMAL_TICK_US)
    }

    pub fn skip_read_with_work(&mut self, lim: u32, tgt: u16, failed: bool, work_us: u32) -> u16 {
        if failed && self.measured {
            return self.tick_with_work(lim, tgt, None, 0);
        }
        if self.measured {
            self.idle = work_us == 0;
            if self.found_by_load && !self.stepping_down && !self.holding {
                self.work_us = self.work_us.saturating_add(work_us);
            }
        }
        self.ceiling(lim).min(tgt)
    }

    /// The start had set the cap to `boot_ndiv`, the clock of the boot rail, and the voltage for more came later. If
    /// nothing has lowered the cap since then, the next [`Self::tick`] raises it to its target in one step, as a
    /// start with that voltage does. The power must be below the limit as for each raise.
    pub fn follow_late_raise(&mut self, boot_ndiv: u16) {
        self.late_raise = !self.lowered && self.closed_loop_cap >= boot_ndiv;
        // From a cap below that clock (a clock lock) it goes on in steps.
        self.lowered |= !self.late_raise;
    }

    /// `idle_ndiv` within [`Self::ceiling`]. An idle clock at or below the floor stays as it is.
    pub fn power_capped_idle_ndiv(&self, limit_mw: u32, idle_ndiv: u16) -> u16 {
        idle_ndiv.min(self.ceiling(limit_mw).max(self.floor_ndiv))
    }

    /// Synchronizes `closed_loop_cap` down to an externally applied clock cap (such as a thermal
    /// clamp) so releasing that clamp resumes ramping by at most one governor up-step from the
    /// applied NDIV.
    pub fn clamp_closed_loop_cap(&mut self, max_ndiv: u16) {
        if self.closed_loop_cap > max_ndiv {
            self.lowered = true;
            self.closed_loop_cap = max_ndiv;
            self.stepping_down &= max_ndiv > self.floor_ndiv;
        }
    }
}

/// Type-4 VBIOS thermal row that lowers the power limit (stock PMU `0x8452`, `0x84b4`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThermalPowerPolicy {
    pub fast_above: NvTemp,
    pub down_above: NvTemp,
    pub hold_from: NvTemp,
    pub release_below: NvTemp,
    pub fast_mw: u32,
    pub down_mw: u32,
    pub up_mw: u32,
}

/// The memory row's request before aggregation with operator and other policy limits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThermalPowerLimit {
    policy: Option<ThermalPowerPolicy>,
    min_mw: u32,
    max_mw: u32,
    request_mw: u32,
}

impl Default for ThermalPowerLimit {
    fn default() -> Self {
        Self::new(None, 0, 0)
    }
}

impl ThermalPowerLimit {
    pub const fn new(policy: Option<ThermalPowerPolicy>, min_mw: u32, max_mw: u32) -> Self {
        Self {
            policy,
            min_mw,
            max_mw,
            request_mw: max_mw,
        }
    }

    /// Limit for this tick. Missing readings hold the request, and 0 disables the limit.
    pub fn tick(&mut self, limit_mw: u32, power_mw: Option<u32>, celsius: Option<u8>) -> u32 {
        let (Some(policy), true) = (&self.policy, limit_mw != 0) else {
            return limit_mw;
        };
        if let (Some(power_mw), Some(celsius)) = (power_mw, celsius) {
            let temp = NvTemp::from_celsius(i32::from(celsius));
            let effective_mw = limit_mw.min(self.request_mw);
            let (next, comparison_mw) = if temp > policy.fast_above {
                (power_mw.saturating_sub(policy.fast_mw), power_mw)
            } else if temp > policy.down_above {
                (power_mw.saturating_sub(policy.down_mw), power_mw)
            } else if effective_mw < self.request_mw {
                // The PMU leaves the row alone while a lower limit controls the policy (0x8575).
                return effective_mw;
            } else if temp < policy.release_below {
                (self.max_mw, effective_mw)
            } else if temp < policy.hold_from {
                (self.request_mw.saturating_add(policy.up_mw), effective_mw)
            } else {
                return effective_mw;
            };
            let next = next.max(self.min_mw).min(self.max_mw);
            // The PMU compares a reduction against measured power (0x855a), and
            // recovery against the effective policy limit (0x8575), before filing (0x85a4).
            if next != comparison_mw {
                self.request_mw = next;
            }
        }
        limit_mw.min(self.request_mw)
    }
}

/// The pace of the runtime worker's ticks: one each 200 ms, or each 50 ms while the power governor
/// steps the clock down (stock divergence SD-186). The work that belongs to one tick a second keeps
/// its rate through such a phase.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TickPace {
    /// Time since the last tick with the slow work, in fast ticks.
    elapsed: u8,
    fast: bool,
}

impl Default for TickPace {
    /// The first tick has the slow work.
    fn default() -> Self {
        Self {
            elapsed: Self::SLOW_WORK - Self::FAST_TICKS,
            fast: false,
        }
    }
}

impl TickPace {
    /// The time between two normal ticks.
    pub const NORMAL_TICK_US: u32 = 200_000;
    /// Fast ticks in the time of a normal one.
    const FAST_TICKS: u8 = 4;
    const SLOW_WORK: u8 = 5 * Self::FAST_TICKS;

    /// Normal governor interval, including while a faster P8 activity poll is armed.
    pub const fn interval_us(&self) -> u32 {
        if self.fast {
            Self::NORMAL_TICK_US / Self::FAST_TICKS as u32
        } else {
            Self::NORMAL_TICK_US
        }
    }

    /// Starts a tick. Returns whether it is the one of this second that does the slow work.
    pub const fn start(&mut self) -> bool {
        self.elapsed += if self.fast { 1 } else { Self::FAST_TICKS };
        let slow_work = self.elapsed >= Self::SLOW_WORK;
        if slow_work {
            self.elapsed -= Self::SLOW_WORK;
        }
        slow_work
    }

    /// Sets the wait before the next tick. Returns whether that is a change.
    pub const fn set_fast(&mut self, fast: bool) -> bool {
        let changed = self.fast != fast;
        self.fast = fast;
        changed
    }
}

/// Plausible live board power range in milliwatts (`100 mW ..= 450 W`).
pub const VALID_POWER_MW_MIN: u32 = 100;
pub const VALID_POWER_MW_MAX: u32 = 450_000;

/// Returns `true` when `mw` is a plausible live board power reading.
pub const fn is_valid_power_mw(mw: u32) -> bool {
    mw >= VALID_POWER_MW_MIN && mw <= VALID_POWER_MW_MAX
}

/// Integrates periodic milliwatt power readings over monotonic nanosecond intervals into
/// cumulative millijoules (`stock divergence SD-3278`).
///
/// Missing or out-of-range readings (`None`) never count as `0 W`: while readings are absent
/// [`Self::record`] returns `0` without overwriting the last valid power sample. A valid reading
/// arriving within [`Self::MAX_GAP_NS`] (1 s) spans the short gap trapezoidally; after a longer
/// outage (`> MAX_GAP_NS`) the stale anchor is discarded so a blind period is never extrapolated.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EnergyAccumulator {
    last: Option<(u64, u32)>,
    rem_n_mj: u64,
}

impl EnergyAccumulator {
    /// Longest gap between valid power readings that is still integrated (1 s).
    pub const MAX_GAP_NS: u64 = 1_000_000_000;

    /// Seeds the accumulator with an optional initial power reading at `now_ns`.
    pub const fn new(now_ns: u64, power_mw: Option<u32>) -> Self {
        let last = match power_mw {
            Some(mw) if is_valid_power_mw(mw) => Some((now_ns, mw)),
            _ => None,
        };
        Self { last, rem_n_mj: 0 }
    }

    /// Counts elapsed startup time at the first valid sample, before the worker admits clients.
    pub fn record_startup_interval(&mut self, now_ns: u64) -> u64 {
        self.record(now_ns, self.last.map(|(_, mw)| mw))
    }

    /// Records a reading at `now_ns` and returns whole millijoules added since the previous valid
    /// reading (0 on the first reading, on a missing/invalid reading, on a non-advancing clock, or
    /// after an outage longer than [`Self::MAX_GAP_NS`]).
    #[inline(never)]
    pub fn record(&mut self, now_ns: u64, power_mw: Option<u32>) -> u64 {
        let Some(mw) = power_mw.filter(|&v| is_valid_power_mw(v)) else {
            return 0;
        };
        let added = match self.last {
            Some((prev_ns, prev_mw)) => {
                if now_ns <= prev_ns {
                    return 0;
                }
                let dt_ns = now_ns - prev_ns;
                if dt_ns > Self::MAX_GAP_NS {
                    0
                } else {
                    // Trapezoidal area: ((prev_mw + mw) / 2) * (dt_ns / 1e9) mJ.
                    // Max sum_mw is 900_000 and max dt_ns is 1e9, so numer <= 9e14 + 2e9 << u64::MAX.
                    const DENOM: u64 = 2_000_000_000;
                    let sum_mw = u64::from(prev_mw) + u64::from(mw);
                    let numer = sum_mw * dt_ns + self.rem_n_mj;
                    self.rem_n_mj = numer % DENOM;
                    numer / DENOM
                }
            }
            None => 0,
        };
        self.last = Some((now_ns, mw));
        added
    }
}

/// Thermal policy thresholds (`SFXP24_8` `NvTemp`) and throttle evaluation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThermalPolicyState {
    pub target_temp: NvTemp,
    pub slowdown_temp: NvTemp,
    pub shutdown_temp: NvTemp,
    pub acoustic_limit_temp: NvTemp,
}

/// Thermal throttle level derived from current sensor temperature vs policy thresholds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThermalThrottleLevel {
    Nominal,
    AcousticCap,
    HardwareSlowdown,
    EmergencyShutdown,
}

impl ThermalPolicyState {
    /// Standard Tesla V100 thermal policy (83°C target, 87°C slowdown, 90°C shutdown).
    pub const fn gv100_default() -> Self {
        Self {
            target_temp: NvTemp::from_celsius(83),
            slowdown_temp: NvTemp::from_celsius(87),
            shutdown_temp: NvTemp::from_celsius(90),
            acoustic_limit_temp: NvTemp::from_celsius(80),
        }
    }

    pub const fn evaluate(&self, current: NvTemp) -> ThermalThrottleLevel {
        if current.0 >= self.shutdown_temp.0 {
            ThermalThrottleLevel::EmergencyShutdown
        } else if current.0 >= self.slowdown_temp.0 {
            ThermalThrottleLevel::HardwareSlowdown
        } else if current.0 >= self.acoustic_limit_temp.0 {
            ThermalThrottleLevel::AcousticCap
        } else {
            ThermalThrottleLevel::Nominal
        }
    }
}

/// Fan control mode matching `_nv058570rm` (`0x20802608` mode byte at `+0x2a08`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FanControlMode {
    /// Automatic PMU thermal curve (`0`).
    Auto = 0,
    /// Forced/manual PWM override (`1`).
    Manual = 1,
    /// Passive / unsupported (`2`, e.g. SXM2 datacenter board without local fan).
    Unsupported = 2,
}

/// Fan cooler & PWM duty-cycle controller state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FanPolicyState {
    pub mode: FanControlMode,
    pub min_pct: u8,
    pub max_pct: u8,
    pub current_pct: u8,
    /// PWM period in raw ticks (`NV_THERM_PWM0_PERIOD`).
    pub pwm_period: u32,
    pub tach_rpm: u32,
}

impl FanPolicyState {
    /// Passive datacenter card (Tesla V100 SXM2: no local fan).
    pub const fn passive_board() -> Self {
        Self {
            mode: FanControlMode::Unsupported,
            min_pct: 0,
            max_pct: 100,
            current_pct: 0,
            pwm_period: 0,
            tach_rpm: 0,
        }
    }

    /// Active air-cooled board with standard 25 kHz PWM (`pwm_period = 1080` at 27 MHz XTAL).
    pub const fn active_default() -> Self {
        Self {
            mode: FanControlMode::Auto,
            min_pct: 30,
            max_pct: 100,
            current_pct: 35,
            pwm_period: 1080,
            tach_rpm: 1500,
        }
    }

    /// Decodes `_nv058570rm` (`0x20802608`) override flag byte (`+0x2a08`) and HAL probe result.
    pub const fn decode_mode_0x20802608(
        override_byte: u8,
        hal_status: u32,
        hal_enabled: u8,
    ) -> Result<u8, u32> {
        match override_byte {
            1 => Ok(1),
            2 => Ok(0),
            _ => {
                if hal_status == 0 {
                    Ok(if hal_enabled != 0 { 1 } else { 0 })
                } else if hal_status == pmgr_status::NV_ERR_NOT_SUPPORTED {
                    Ok(2)
                } else {
                    Err(hal_status)
                }
            }
        }
    }

    /// Computes raw PWM high-time ticks (`NV_THERM_PWM1_HI`) from percentage `pct`,
    /// clamped to `[min_pct, max_pct]` and rounded to nearest tick.
    pub const fn compute_pwm_hi(&self, pct: u8) -> u32 {
        let lo = if self.min_pct <= self.max_pct {
            self.min_pct
        } else {
            self.max_pct
        };
        let hi = if self.max_pct >= self.min_pct {
            self.max_pct
        } else {
            self.min_pct
        };
        let clamped = if pct < lo {
            lo
        } else if pct > hi {
            hi
        } else {
            pct
        };
        ((self.pwm_period as u64 * clamped as u64 + 50) / 100) as u32
    }

    /// Computes linear fan curve percentage from `temp` between `temp_min` and `temp_max`.
    pub const fn curve_pct(&self, temp: NvTemp, temp_min: NvTemp, temp_max: NvTemp) -> u8 {
        if self.max_pct <= self.min_pct || temp.0 <= temp_min.0 || temp_max.0 <= temp_min.0 {
            return self.min_pct;
        }
        if temp.0 >= temp_max.0 {
            return self.max_pct;
        }
        let span_t = (temp_max.0 as i64 - temp_min.0 as i64) as u64;
        let cur_t = (temp.0 as i64 - temp_min.0 as i64) as u64;
        let span_p = (self.max_pct - self.min_pct) as u64;
        self.min_pct + ((cur_t * span_p) / span_t) as u8
    }
}

/// Evaluates whether the GR engine is busy for the BAR0 fallback utilization
/// sampler when hardware PMU/PERF utilization counters are unavailable.
///
/// Mirrors the `_nv033729rm` (`gr_golden::wait_gr_idle`) idle gate: if `PMC_ENABLE`
/// (`0x200`) has `PGRAPH` (bit 12) disabled or `NV_PGRAPH_PRI_FECS_CURRENT_CTX`
/// (`0x409b00`) has bit 31 (`VALID`) clear, no GR context is resident and stale
/// uninitialized status bits (e.g., `0x400700 = 0x00400081` and `0x2640 = 0x80000000`
/// observed on idle GM200 before GR bring-up) are treated as idle (`false`).
pub const fn gr_fallback_busy(
    pmc_enable: u32,
    gr_cur_ctx: u32,
    gr_status: u32,
    eng_status: u32,
) -> bool {
    if is_pri_error(pmc_enable) || is_pri_error(gr_cur_ctx) {
        return false;
    }
    if (pmc_enable & (1 << 12)) == 0 || (gr_cur_ctx & 0x8000_0000) == 0 {
        return false;
    }
    let gr_busy = !is_pri_error(gr_status) && (gr_status & 1) != 0;
    let eng_busy = !is_pri_error(eng_status) && (eng_status & 0x8000_0000) != 0;
    gr_busy || eng_busy
}

#[cfg(test)]
#[path = "therm_sensor_vectors.rs"]
mod therm_sensor_vectors;

#[cfg(test)]
mod tests {
    use super::*;

    /// The sensor the vectors' reader stands for.
    fn sensor_of(reader: &str) -> Option<DieSensor> {
        match reader {
            "_nv059301rm" => Some(DieSensor::Single),
            "_nv059302rm" | "_nv059303rm" => Some(DieSensor::Indexed),
            "_nv059300rm" => Some(DieSensor::Gsp),
            _ => None,
        }
    }

    /// Stock 580.178.04 run offline on the V100-PCIe VBIOS 88.00.48.00.02 (rated clock 1230 MHz): a
    /// power limit at 1400, 1300, 1240 or 1230 MHz does not run the time of that reference point,
    /// one at 1200 or 1100 MHz does.
    #[test]
    fn capped_time_starts_only_below_the_rated_clock_as_stock_does() {
        const P: u32 = CLOCK_REASON_SW_POWER_CAP;
        for (limit_mhz, rated_mhz, runs) in [
            (1400_u16, 1230, false),
            (1300, 1230, false),
            (1240, 1230, false),
            (1230, 1230, false),
            (1200, 1230, true),
            (1100, 1230, true),
            // A target raised to 1530 MHz: a cap under it and over the rated clock does not count.
            (1350, 1290, false),
            // The VBIOS gave no rated clock.
            (1100, 0, false),
        ] {
            let ndiv = limit_mhz * 2 / 15;
            let mut gov = PowerCapGovernor::new(300_000, 74, 204);
            assert_eq!(gov.count_capped_ns(0, ndiv, ndiv, P, true, rated_mhz), 0);
            let got = gov.count_capped_ns(200_000_000, ndiv, ndiv, P, true, rated_mhz);
            let want = if runs { 200_000_000 } else { 0 };
            assert_eq!(got, want, "limit {limit_mhz} MHz, rated {rated_mhz} MHz");
        }
    }

    #[test]
    fn capped_time_counts_only_while_the_power_holds_the_clock_down() {
        const P: u32 = CLOCK_REASON_SW_POWER_CAP;
        const T: u32 = CLOCK_REASON_SW_THERMAL;
        const MS: u64 = 1_000_000;
        let mut gov = PowerCapGovernor::new(300_000, 74, 172);
        // (time in ms, clock that ran until now, cap, reasons, power read, counted ms)
        for (at, live, cap, reasons, read, counted) in [
            (0, 172, 150, P, true, 0),
            (200, 150, 150, P, true, 200),
            (400, 140, 150, 0, true, 200),
            (600, 172, 150, P, true, 0),
            // The step to the cap failed: the clock stayed at the target.
            (800, 172, 150, P, true, 0),
            (1000, 150, 150, P | T, true, 200),
            (1200, 150, 150, T, true, 0),
            (1400, 150, 150, P, false, 0),
            (1600, 150, 150, P, true, 0),
            // An idle clock.
            (1800, u16::MAX, u16::MAX, 0, true, 0),
            (2000, 150, 150, P, true, 0),
            (9000, 150, 150, P, true, 1000),
        ] {
            let got = gov.count_capped_ns(at * MS, live, cap, reasons, read, 1290);
            assert_eq!(got, counted * MS, "at {at} ms");
        }
    }

    #[test]
    fn clock_reasons_name_the_limit_that_lowers_the_clock() {
        const POWER: u32 = CLOCK_REASON_SW_POWER_CAP;
        const THERMAL: u32 = CLOCK_REASON_SW_THERMAL;
        const NO_CAP: u16 = u16::MAX;
        let mut gov = PowerCapGovernor::new(300_000, 74, 172);
        // As the runtime worker does it: the lower cap applies and is kept in the governor.
        let mut tick = |limit_mw, target, thermal_cap, mw: Option<u32>| {
            let power_cap = gov.tick(limit_mw, target, mw);
            if mw.is_some() {
                gov.clamp_closed_loop_cap(power_cap.min(thermal_cap));
            }
            gov.clock_reasons(target, power_cap, thermal_cap)
        };
        // Below the limit; above it; in the band where the lowered clock is held; ramping up again.
        assert_eq!(tick(300_000, 172, NO_CAP, Some(200_000)), 0);
        assert_eq!(tick(150_000, 172, NO_CAP, Some(200_000)), POWER);
        assert_eq!(tick(150_000, 172, NO_CAP, Some(145_000)), POWER);
        assert_eq!(tick(150_000, 172, NO_CAP, Some(100_000)), POWER);
        // A higher limit: the reason ends with the ramp, 6 steps for each tick.
        let ramp = [(); 4].map(|()| tick(300_000, 172, NO_CAP, Some(100_000)));
        assert_eq!(ramp, [POWER, 0, 0, 0]);
        // A thermal tier below the target, and the ramp after it, are not a power cap.
        assert_eq!(tick(300_000, 172, 160, Some(200_000)), THERMAL);
        assert_eq!(tick(300_000, 172, 160, Some(200_000)), THERMAL);
        assert_eq!(tick(300_000, 172, NO_CAP, Some(200_000)), 0);
        // Both: the lower cap counts.
        assert_eq!(tick(195_000, 172, 160, Some(200_000)), THERMAL);
        assert_eq!(tick(195_000, 172, 160, Some(200_000)), POWER);
        // A target below both caps (locked clocks), no limit, and the cap without a power sensor.
        assert_eq!(tick(150_000, 100, 160, Some(100_000)), 0);
        assert_eq!(tick(0, 172, NO_CAP, Some(200_000)), 0);
        let mut sensorless = PowerCapGovernor::new(300_000, 74, 172);
        for (limit_mw, reason) in [(200_000, POWER), (300_000, 0)] {
            let power_cap = sensorless.tick(limit_mw, 172, None);
            assert_eq!(sensorless.clock_reasons(172, power_cap, NO_CAP), reason);
        }
        // The runtime worker has no power limit: the thermal tier alone counts.
        assert_eq!(gov.clock_reasons(172, NO_CAP, 160), THERMAL);
        assert_eq!(gov.clock_reasons(172, NO_CAP, NO_CAP), 0);
    }

    /// A thermal step lowers the cap to 180. After it, 295 W at a limit of 300 W does not let the cap
    /// rise again, so the power limit is the reason, although the power was never above it.
    #[test]
    fn a_cap_that_only_the_power_limit_holds_has_the_power_reason() {
        let mut gov = PowerCapGovernor::new(300_000, 74, 190);
        let mut tick = |thermal_cap: u16, mw| {
            let power_cap = gov.tick(300_000, 190, Some(mw));
            let applied = power_cap.min(thermal_cap);
            gov.clamp_closed_loop_cap(applied);
            (applied, gov.clock_reasons(190, power_cap, thermal_cap))
        };
        // No reason at the target, whatever the power is.
        assert_eq!(tick(u16::MAX, 295_000), (190, 0));
        for _ in 0..3 {
            assert_eq!(tick(180, 295_000), (180, CLOCK_REASON_SW_THERMAL));
        }
        for _ in 0..3 {
            assert_eq!(tick(u16::MAX, 295_000), (180, CLOCK_REASON_SW_POWER_CAP));
        }
        // 290 W is the last value that holds the cap; below it the cap rises.
        assert_eq!(tick(u16::MAX, 290_000), (180, CLOCK_REASON_SW_POWER_CAP));
        assert_eq!(tick(u16::MAX, 289_999), (182, 0));
    }

    const TESLA_MEMORY: ThermalPowerPolicy = ThermalPowerPolicy {
        fast_above: NvTemp::from_celsius(86),
        down_above: NvTemp::from_celsius(85),
        hold_from: NvTemp::from_celsius(84),
        release_below: NvTemp((85 * 32 - 159) << 3),
        fast_mw: 15_000,
        down_mw: 5_000,
        up_mw: 5_000,
    };

    #[test]
    fn hot_memory_lowers_the_power_limit_in_the_steps_of_the_pmu() {
        let mut lim = ThermalPowerLimit::new(Some(TESLA_MEMORY), 100_000, 250_000);
        for c in [70, 83, 85] {
            assert_eq!(lim.tick(250_000, Some(240_000), Some(c)), 250_000);
        }
        assert_eq!(lim.tick(250_000, Some(230_000), Some(86)), 225_000);
        assert_eq!(lim.tick(250_000, Some(224_000), Some(87)), 209_000);
        assert_eq!(lim.tick(250_000, Some(200_000), Some(84)), 209_000);
        assert_eq!(lim.tick(250_000, Some(200_000), None), 209_000);
        assert_eq!(lim.tick(250_000, None, Some(87)), 209_000);
        assert_eq!(lim.tick(250_000, None, Some(70)), 209_000);
        assert_eq!(lim.tick(200_000, Some(190_000), Some(83)), 200_000);
        assert_eq!(lim.tick(250_000, Some(200_000), Some(84)), 209_000);
        assert_eq!(lim.tick(250_000, Some(200_000), Some(83)), 214_000);
        for _ in 0..8 {
            lim.tick(250_000, Some(200_000), Some(81));
        }
        assert_eq!(lim.tick(250_000, Some(200_000), Some(84)), 250_000);
        assert_eq!(lim.tick(250_000, Some(230_000), Some(86)), 225_000);
        assert_eq!(lim.tick(250_000, Some(200_000), Some(80)), 250_000);
        assert_eq!(lim.tick(250_000, Some(104_000), Some(90)), 100_000);
        let mut none = ThermalPowerLimit::new(None, 100_000, 250_000);
        assert_eq!(none.tick(250_000, Some(240_000), Some(99)), 250_000);
        let mut fresh = ThermalPowerLimit::new(Some(TESLA_MEMORY), 100_000, 250_000);
        assert_eq!(fresh.tick(0, Some(240_000), Some(99)), 0);
        assert_eq!(fresh.tick(250_000, None, Some(87)), 250_000);
        assert_eq!(fresh.tick(250_000, Some(240_000), None), 250_000);
    }

    #[test]
    fn memory_request_survives_a_lower_operator_limit_during_release() {
        let mut limit = ThermalPowerLimit::new(Some(TESLA_MEMORY), 100_000, 250_000);
        assert_eq!(limit.tick(250_000, Some(215_000), Some(87)), 200_000);
        assert_eq!(limit.tick(180_000, Some(170_000), Some(79)), 180_000);
        assert_eq!(limit.tick(250_000, Some(195_000), Some(84)), 200_000);
        assert_eq!(limit.tick(250_000, None, Some(79)), 200_000);
        assert_eq!(limit.tick(250_000, Some(195_000), Some(79)), 250_000);
    }

    #[test]
    fn memory_request_survives_recovery_to_an_equal_operator_limit() {
        let mut limit = ThermalPowerLimit::new(Some(TESLA_MEMORY), 100_000, 250_000);
        assert_eq!(limit.tick(250_000, Some(215_000), Some(87)), 200_000);
        assert_eq!(limit.tick(205_000, Some(195_000), Some(83)), 205_000);
        assert_eq!(limit.tick(250_000, Some(200_000), Some(84)), 205_000);
    }

    #[test]
    fn memory_request_uses_policy_bounds_and_skips_equal_filings() {
        let mut limit = ThermalPowerLimit::new(Some(TESLA_MEMORY), 100_000, 270_000);
        assert_eq!(limit.tick(250_000, Some(275_000), Some(87)), 250_000);
        assert_eq!(limit.tick(270_000, Some(250_000), Some(84)), 260_000);
        // At 100 W the clamped reduction equals the measurement and is not filed.
        assert_eq!(limit.tick(270_000, Some(100_000), Some(87)), 260_000);
        assert_eq!(limit.tick(270_000, Some(104_000), Some(87)), 100_000);
        assert_eq!(limit.tick(270_000, Some(300_000), Some(87)), 270_000);
        assert_eq!(limit.request_mw, 270_000);
    }

    #[test]
    fn die_sensor_per_chip_index_matches_nv006048rm() {
        let vectors = super::therm_sensor_vectors::PROVIDER_VECTORS;
        assert_eq!(vectors.len(), 0x80);
        for &(index, reader) in vectors {
            assert_eq!(
                DieSensor::for_chip_index(index),
                sensor_of(reader),
                "chip index {index:#x} ({reader})"
            );
        }
        // GM107 (0x18) to GM206 (0x1c) read 0x200f8; GP100 (0x1d) to GP108 (0x22), GV100
        // (0x23), Turing (0x25..=0x29) and GA100 (0x2a) read 0x20460 with the bits 30:29 rule;
        // GA102+ Ampere, Ada and GH100 (0x2b..=0x2f, 0x33..=0x38, 0x3b, 0x3c) use the bit-30 rule.
        assert_eq!(DieSensor::for_chip_index(0x18), Some(DieSensor::Single));
        assert_eq!(DieSensor::for_chip_index(0x22), Some(DieSensor::Indexed));
        assert_eq!(DieSensor::for_chip_index(0x23), Some(DieSensor::Indexed));
        assert_eq!(DieSensor::for_chip_index(0x25), Some(DieSensor::Indexed));
        assert_eq!(DieSensor::for_chip_index(0x29), Some(DieSensor::Indexed));
        assert_eq!(DieSensor::for_chip_index(0x2a), Some(DieSensor::Indexed));
        assert_eq!(DieSensor::for_chip_index(0x2b), Some(DieSensor::Gsp));
        assert_eq!(DieSensor::for_chip_index(0x38), Some(DieSensor::Gsp));
        assert_eq!(DieSensor::for_chip_index(0x3c), Some(DieSensor::Gsp));
    }

    #[test]
    fn die_sensor_decode_matches_the_stock_readers() {
        for &(reader, sensor, raw, register, status, value) in
            super::therm_sensor_vectors::READ_VECTORS
        {
            let die = sensor_of(reader).unwrap();
            if sensor != 0 {
                // The temperature path asks for sensor 0 only; stock refuses sensor 1 here.
                assert_ne!(status, 0, "{reader} sensor {sensor} {raw:#x}");
                continue;
            }
            assert_eq!(register, die.register(), "{reader}");
            let stock = (status == 0).then_some(NvTemp(value));
            // nvidia_rs's own rule: a PRI error or all-ones word is no reading.
            let expected = if is_pri_error(raw) { None } else { stock };
            assert_eq!(die.decode(raw), expected, "{reader} {raw:#x}");
        }
    }

    #[test]
    fn die_temperature_reads_one_register_of_the_chip() {
        const GM107: u32 = 0x1170_00a2;
        const GP104: u32 = 0x1340_00a1;
        const GV100: u32 = 0x1400_00a1;
        const TU102: u32 = 0x1620_00a1;
        const GA102: u32 = 0x1720_00a1;
        let read = |boot0: u32, word: u32| {
            let mut seen = 0;
            let celsius = die_temperature_celsius(DieSensor::for_pmc_boot0(boot0), |reg| {
                seen = reg;
                word
            });
            (seen, celsius)
        };
        // [O] stock-clock.HCQg1REx (GTX 750 Ti): the lowest and highest 0x200f8 words,
        // 27.94 and 31.03 C.
        assert_eq!(read(GM107, 0x2000_1bf0), (0x2_00f8, Some(27)));
        assert_eq!(read(GM107, 0x2000_1f08), (0x2_00f8, Some(31)));
        assert_eq!(read(GP104, 0x2000_1f08), (0x2_0460, Some(31)));
        // Turing (chip index 0x25, `_nv059303rm`) and GA100 (0x2a) read 0x20460 with the
        // bits 30:29 validity rule; GA102+ Ampere (0x2b, `_nv059300rm`) requires bit 30.
        assert_eq!(read(TU102, 0x2000_1f08), (0x2_0460, Some(31)));
        assert_eq!(read(GA102, 0x4000_1f08), (0x2_0460, Some(31)));
        assert_eq!(read(GA102, 0x2000_1f08).1, None);
        // Chips outside the profiles and the GSP sensor table keep the integer 0x20400 sensor.
        assert_eq!(read(GV100, 0x1f), (I2CS_SENSOR, Some(31)));
        // No reading: bits 30:29 clear, a PRI error, all ones, or outside -40.0..=125.0 degrees.
        assert_eq!(read(GM107, 0x0000_1f08).1, None);
        assert_eq!(read(GM107, 0xbadf_1100).1, None);
        assert_eq!(read(GP104, 0xbadf_5040).1, None);
        assert_eq!(read(GM107, u32::MAX).1, None);
        assert_eq!(read(GM107, 0x2000_0000 | (126 << 8)).1, None);
        assert_eq!(read(GM107, 0x2000_7d08).1, None); // +125.03125 C above +125.0 C bound
        assert_eq!(read(GM107, 0x2000_0000 | (125 << 8)).1, Some(125));
        assert_eq!(read(GM107, 0x2000_0000 | (1 << 8)).1, Some(1));
        assert_eq!(read(GM107, 0x2000_0000 | 0xf8).1, Some(0)); // +0.96875 C rounds down to 0 C
        assert_eq!(read(GP104, 0x2000_0000).1, Some(0)); // 0.0 C valid
        assert_eq!(read(GP104, 0x2001_ff00).1, Some(-1)); // -1.0 C valid
        assert_eq!(read(GP104, 0x2001_d800).1, Some(-40)); // -40.0 C lower bound
        assert_eq!(read(GP104, 0x2001_d7f8).1, None); // -40.03125 C below -40.0 C bound
        assert_eq!(read(GP104, 0x2001_d700).1, None); // -41.0 C out of range
        assert_eq!(read(GV100, 0).1, None);
        assert_eq!(read(GV100, 0xbadf_5040).1, None);
    }

    #[test]
    fn nvtemp_fixed_point_and_tsense_decode() {
        let t = NvTemp::from_celsius(42);
        assert_eq!(t.0, 42 * 256);
        assert_eq!(t.whole_celsius(), 42);
        // 35.5 C in 9.5 fixed point at bits [16:3] = (((35 << 5) | 16) << 3) = 0x2380
        let raw_35_5 = 0x4000_0000 | (((35u32 << 5) | 16) << 3);
        let ts = NvTemp::decode_tsense_turing(raw_35_5).unwrap();
        assert_eq!(ts.0, 35 * 256 + 128);
        assert_eq!(ts.whole_celsius(), 35);
        assert_eq!(NvTemp::decode_tsense_ada(raw_35_5), Some(ts));
        // Negative temperature: -10.25 C = -328 in 9.5 -> 0x3eb8 << 3 = 0x1f5c0
        let raw_neg = 0x2000_0000 | ((0x3eb8u32) << 3);
        assert_eq!(NvTemp::decode_tsense_turing(raw_neg), None);
        assert_eq!(NvTemp::decode_tsense_ada(raw_neg), Some(NvTemp(-2624)));
        assert_eq!(NvTemp::decode_tsense_ada(0x0000_2380), None);
        assert_eq!(NvTemp::decode_tsense_0x200f8(0, raw_35_5), Ok(ts));
        assert_eq!(NvTemp::decode_tsense_0x200f8(0, raw_neg), Ok(NvTemp(-2624)));
        assert_eq!(NvTemp::decode_tsense_0x200f8(0, 0x0000_2380), Err(0x40));
        assert_eq!(NvTemp::decode_tsense_0x200f8(1, raw_35_5), Err(0x56));
    }

    #[test]
    fn control_temperature_ignores_pri_errors_gtx_850m() {
        // [O] GTX 850M (GM107, 10de:1391), stock 580.178.04, read-only, three samples:
        // (0x200f8, 0x20400, nvidia-smi degrees C). 0x20460 read 0xbadf5040 throughout.
        assert_eq!(
            NvTemp::decode_tsense_ada(0xbadf_5040),
            Some(NvTemp(-44_992))
        );
        for (tsense_0, i2cs, smi) in [
            (0x2000_3498, 0x34, 52),
            (0x2000_3a48, 0x3a, 58),
            (0x2000_38c0, 0x38, 56),
        ] {
            let single = NvTemp::decode_tsense_0x200f8(0, tsense_0).unwrap();
            assert_eq!(single.whole_celsius(), smi);
            assert_eq!(
                NvTemp::from_control_sensors(0xbadf_5040, i2cs),
                Some(NvTemp::from_celsius(smi))
            );
        }
        // A valid TSENSE word wins over the integer sensor.
        let raw_35 = 0x4000_0000 | ((35u32 << 5) << 3);
        assert_eq!(
            NvTemp::from_control_sensors(raw_35, 52),
            Some(NvTemp::from_celsius(35))
        );
        assert_eq!(NvTemp::from_control_sensors(u32::MAX, u32::MAX), None);
        assert_eq!(NvTemp::from_control_sensors(0, 0), None);
        assert_eq!(NvTemp::from_control_sensors(0xbadf_5040, 0xbadf_5040), None);
    }

    #[test]
    fn utilization_domain_and_clamp_match_nv058425rm() {
        assert_eq!(utilization_internal_domain(1), Some(1));
        assert_eq!(utilization_internal_domain(2), Some(0x10_0000));
        assert_eq!(utilization_internal_domain(3), None);
        assert_eq!(clamp_utilization_pct(0), 0);
        assert_eq!(clamp_utilization_pct(100), 100);
        assert_eq!(clamp_utilization_pct(101), 100);
    }

    #[test]
    fn pmu_clocks_power_thermal_fan_roundtrip() {
        let mut clk = ClockPerfTable::gv100_default();
        assert_eq!(clk.validate_single_domain(clk_domain::GPC2CLK), Ok(()));
        assert_eq!(clk.validate_single_domain(0x3), Err(0x1f)); // non-power-of-2
        assert_eq!(clk.validate_single_domain(0x0000_0008), Err(0x1f)); // unsupported
        clk.perf_counters[3] = 0x1234_5678;
        assert_eq!(clk.get_perf_counter(3), Ok(0x1234_5678));
        assert_eq!(clk.get_perf_counter(5), Err(0x1f));
        assert_eq!(clk.set_pstate(8).unwrap().gpc_khz, 135_000);
        assert_eq!(clk.set_pstate(15), Err(0x1f));

        let mut pwr = PowerPolicyState::gv100_default();
        let rpc = pwr.set_power_limit_mw(250_000).unwrap();
        assert_eq!(&rpc[0..2], &[0x09, 0x01]);
        assert_eq!(rpc[8], 1);
        assert_eq!(
            u32::from_le_bytes([rpc[12], rpc[13], rpc[14], rpc[15]]),
            250_000
        );
        let dec = PmuRpcPacket::decode_pwr_policy(&rpc).unwrap();
        assert_eq!(dec.policy_type, 1);
        assert_eq!(dec.limit_value, 250_000);
        assert_eq!(pwr.set_power_limit_mw(50_000), Err(0x1f));
        assert_eq!(PmuRpcPacket::encode_pwr_policy(3, 0, 0), Err(0x56));

        let mut status_buf = [0u8; 0x38];
        pwr.serialize_status_0x38(&mut status_buf).unwrap();
        assert_eq!(status_buf[0x2c], 1);
        assert_eq!(
            u32::from_le_bytes([
                status_buf[0x34],
                status_buf[0x35],
                status_buf[0x36],
                status_buf[0x37]
            ]),
            250_000
        );

        let therm = ThermalPolicyState::gv100_default();
        assert_eq!(
            therm.evaluate(NvTemp::from_celsius(70)),
            ThermalThrottleLevel::Nominal
        );
        assert_eq!(
            therm.evaluate(NvTemp::from_celsius(82)),
            ThermalThrottleLevel::AcousticCap
        );
        assert_eq!(
            therm.evaluate(NvTemp::from_celsius(87)),
            ThermalThrottleLevel::HardwareSlowdown
        );
        assert_eq!(
            therm.evaluate(NvTemp::from_celsius(91)),
            ThermalThrottleLevel::EmergencyShutdown
        );

        let fan = FanPolicyState::active_default();
        assert_eq!(fan.compute_pwm_hi(0), 324); // clamped to 30% of 1080
        assert_eq!(fan.compute_pwm_hi(50), 540);
        assert_eq!(fan.compute_pwm_hi(100), 1080);
        assert_eq!(
            fan.curve_pct(
                NvTemp::from_celsius(60),
                NvTemp::from_celsius(40),
                NvTemp::from_celsius(80)
            ),
            65
        );
        assert_eq!(FanPolicyState::decode_mode_0x20802608(1, 0, 0), Ok(1));
        assert_eq!(FanPolicyState::decode_mode_0x20802608(2, 0, 1), Ok(0));
        assert_eq!(FanPolicyState::decode_mode_0x20802608(0, 0x56, 0), Ok(2));
    }

    #[test]
    fn power_cap_governor_enforces_closed_loop_and_open_loop_limits() {
        let mut gov = PowerCapGovernor::new(300_000, 74, 172);
        // Closed-loop: 20 W overshoot steps down proportionally by 5 NDIV; 5 W overshoot by 2 NDIV.
        assert_eq!(gov.tick(200_000, 172, Some(220_000)), 167);
        assert_eq!(gov.tick(200_000, 172, Some(205_000)), 165);
        // Within 10 W hysteresis band holds steady.
        assert_eq!(gov.tick(200_000, 172, Some(195_000)), 165);
        // Below hysteresis band steps back up smoothly.
        assert_eq!(gov.tick(200_000, 172, Some(180_000)), 167);

        // Open-loop (no INA3221 sensor): 200 W cap lowers 172 NDIV proportionally.
        let mut gov = PowerCapGovernor::new(300_000, 74, 172);
        let cap_200 = gov.tick(200_000, 172, None);
        assert!(cap_200 > 74 && cap_200 < 172);
        // Full 300 W TDP restores unthrottled target NDIV.
        assert_eq!(gov.tick(300_000, 172, None), 172);

        // High-TDP open-loop calculation must not overflow u32.
        let mut big_gov = PowerCapGovernor::new(1_200_000, 100, 5000);
        let cap = big_gov.tick(900_000, 5000, None);
        assert!(cap > 100 && cap < 5000);

        // Inverted fan min/max or wide negative-to-positive temperature range must not panic.
        let mut inverted = FanPolicyState::active_default();
        inverted.min_pct = 80;
        inverted.max_pct = 40;
        assert_eq!(
            inverted.curve_pct(
                NvTemp::from_celsius(60),
                NvTemp::from_celsius(-40),
                NvTemp::from_celsius(90)
            ),
            80
        );
        assert_eq!(inverted.compute_pwm_hi(50), 540);
    }

    #[test]
    fn power_cap_governor_multi_gpu_4x_convergence_and_floor_clamping() {
        // Simulate 4 independent V100 SXM2 GPUs under sustained GEMM load with distinct
        // power caps (150 W, 200 W, 250 W, 300 W) and linear power-vs-NDIV plant model.
        let caps_mw = [150_000u32, 200_000, 250_000, 300_000];
        let mut govs = [
            PowerCapGovernor::new(300_000, 74, 172),
            PowerCapGovernor::new(300_000, 74, 172),
            PowerCapGovernor::new(300_000, 74, 172),
            PowerCapGovernor::new(300_000, 74, 172),
        ];
        let mut ndivs = [172u16; 4];

        for _tick in 0..80 {
            for i in 0..4 {
                // Synthetic load power: 80 W base + 2.24 W per NDIV above 74 (299.52 W at 172).
                let simulated_mw = 80_000u32 + u32::from(ndivs[i].saturating_sub(74)) * 2_240;
                ndivs[i] = govs[i].tick(caps_mw[i], 172, Some(simulated_mw));
                assert!(ndivs[i] >= 74 && ndivs[i] <= 172);
            }
        }
        // Strict monotonic ordering across independent GPUs and steady-state within cap.
        assert!(ndivs[0] < ndivs[1] && ndivs[1] < ndivs[2] && ndivs[2] < ndivs[3]);
        assert_eq!(ndivs[3], 172);
        for i in 0..4 {
            let steady_mw = 80_000u32 + u32::from(ndivs[i].saturating_sub(74)) * 2_240;
            assert!(
                steady_mw <= caps_mw[i] + 5_000,
                "gpu {i} steady power {steady_mw} mW exceeded cap {} mW",
                caps_mw[i]
            );
        }

        // Removing power cap (limit_mw = 0) restores full target NDIV immediately.
        for gov in &mut govs {
            assert_eq!(gov.tick(0, 172, Some(280_000)), 172);
        }
    }

    /// Runs 200 ticks of a load with 80 W at NDIV 74 and `slope` mW more for each NDIV above it.
    /// Input 0 carries `share` thousandths of the 80 W and of the rest; inputs 1 and 2 carry the
    /// other part. Returns the total at which the clock stands still.
    fn settle(limits: [u32; 3], slope: u32, share: [u32; 2], start: u16) -> u32 {
        let mut gov = PowerCapGovernor::new(250_000, 74, start);
        let (mut ndiv, mut settled) = (start, 0);
        for tick in 0..200 {
            let above = u32::from(ndiv - 74) * slope;
            let total = 80_000 + above;
            let input0 = 80 * share[0] + above * share[1] / 1_000;
            let limit = PowerCapGovernor::limit_with_input(limits[0], total, limits[1], input0);
            let limit = PowerCapGovernor::limit_with_input(limit, total, limits[2], total - input0);
            let next = gov.tick(limit, 250, Some(total));
            if tick >= 100 {
                assert_eq!(next, ndiv, "swings: {limits:?} {slope} {share:?} {start}");
                let reasons = gov.clock_reasons(250, next, u16::MAX);
                assert_eq!(reasons, CLOCK_REASON_SW_POWER_CAP);
                assert!(total <= limits[0] && input0 <= limits[1] && total - input0 <= limits[2]);
                // Not lower than the rule for the total asks for.
                assert!(
                    total + 10_000 >= limit,
                    "{total} mW is too low for {limit} mW"
                );
                settled = total;
            }
            ndiv = next;
        }
        settled
    }

    #[test]
    fn the_lowest_of_the_total_and_input_limits_holds_the_clock_steady() {
        // 21.6 % on input 0, as on real boards. The total holds; inputs 1 and 2 (a Quadro: 175 W at
        // 223 W in total); input 0.
        for (limits, total_at_limit) in [
            ([200_000, 66_000, 175_000], 200_000),
            ([250_000, 66_000, 175_000], 223_213),
            ([250_000, 40_000, 175_000], 185_185),
        ] {
            for (slope, start) in [(1_250, 250), (2_240, 250), (1_250, 74), (2_240, 74)] {
                let total = settle(limits, slope, [216, 216], start);
                assert!((total_at_limit - 10_000..=total_at_limit).contains(&total));
                // Also if the share of input 0 changes with the clock.
                settle(limits, slope, [400, 150], start);
                settle(limits, slope, [100, 270], start);
            }
        }
    }

    #[test]
    fn the_clock_rises_only_with_headroom_on_every_limit() {
        let next = |limit, input0_mw, inputs12_mw| {
            let mut gov = PowerCapGovernor::new(250_000, 74, 150);
            let limit = PowerCapGovernor::limit_with_input(limit, 200_000, 66_000, input0_mw);
            let limit = PowerCapGovernor::limit_with_input(limit, 200_000, 175_000, inputs12_mw);
            gov.tick(limit, 172, Some(200_000))
        };
        assert_eq!(next(250_000, 43_200, 156_800), 152);
        // Close to the limit on the total, on input 0, and on inputs 1 and 2; then above each.
        assert_eq!(next(205_000, 43_200, 156_800), 150);
        assert_eq!(
            [
                next(250_000, 63_000, 137_000),
                next(250_000, 33_000, 167_000)
            ],
            [150; 2]
        );
        assert_eq!(next(195_000, 43_200, 156_800), 148);
        assert_eq!(
            [
                next(250_000, 67_000, 133_000),
                next(250_000, 24_000, 176_000)
            ],
            [148; 2]
        );
    }

    #[test]
    fn the_fast_ticks_end_at_the_limit_at_the_floor_and_without_a_reading() {
        let mut gov = PowerCapGovernor::new(250_000, 74, 172);
        let mut fast = |limit, mw| {
            let cap = gov.tick(limit, 172, mw);
            (cap, gov.wants_fast_tick())
        };
        assert_eq!(fast(200_000, Some(200_000)), (172, false));
        assert_eq!(fast(200_000, Some(200_001)), (170, true));
        assert_eq!(fast(200_000, Some(260_000)), (155, true));
        assert_eq!(fast(200_000, Some(200_000)), (155, false));
        // No limit.
        assert_eq!(fast(0, Some(260_000)), (172, false));
        // The floor is reached: more ticks would not lower the clock.
        let to_floor = [(); 6].map(|()| fast(100_000, Some(200_000)));
        assert_eq!(
            to_floor,
            [
                (148, true),
                (124, true),
                (100, true),
                (76, true),
                (74, false),
                (74, false)
            ]
        );
        assert_eq!(fast(300_000, None), (74, false));
        // A failed reading ends the phase, both without input limits and with them.
        assert_eq!(fast(0, Some(260_000)), (172, false));
        assert_eq!(fast(200_000, Some(260_000)), (157, true));
        assert_eq!(fast(250_000, None), (157, false));
        assert_eq!(fast(200_000, Some(260_000)), (142, true));
        gov.tick_without_reading(172);
        assert!(!gov.wants_fast_tick());
        // An external clamp to the floor ends fast ticks across skipped reads; above it keeps them.
        assert_eq!(gov.tick(0, 172, Some(260_000)), 172);
        assert_eq!(gov.tick(200_000, 172, Some(260_000)), 157);
        gov.clamp_closed_loop_cap(100);
        assert_eq!(
            (gov.skip_read(200_000, 172, false), gov.wants_fast_tick()),
            (100, true)
        );
        gov.clamp_closed_loop_cap(74);
        assert!(!gov.wants_fast_tick());
        assert_eq!(
            (gov.skip_read(200_000, 172, false), gov.wants_fast_tick()),
            (74, false)
        );
    }

    #[test]
    fn a_cap_that_a_load_has_found_waits_for_the_next_load() {
        const P: u32 = CLOCK_REASON_SW_POWER_CAP;
        const FULL: u32 = TickPace::NORMAL_TICK_US;
        let (mut gov, mut live) = (PowerCapGovernor::new(250_000, 74, 172), 172);
        // Over-limit, idle pause, skipped busy/idle (SD-136), hold-band idle, locked target, limit=0.
        for (ms, lim, tgt, step, work, want) in [
            (0, 200_000, 172, Some(240_000), FULL, (162, P, 0)),
            (50, 200_000, 172, Some(204_000), 0, (160, P, 50)),
            (100, 200_000, 172, None, 0, (160, 0, 50)),
            (250, 200_000, 172, Some(45_000), 0, (160, 0, 0)),
            (450, 200_000, 172, None, 100_000, (160, P, 0)),
            (650, 200_000, 172, Some(100_000), 100_000, (166, P, 0)),
            (850, 200_000, 172, None, 0, (166, 0, 200)),
            (1050, 200_000, 172, Some(195_000), 0, (166, 0, 0)),
            (1250, 200_000, 172, Some(100_000), FULL, (172, 0, 0)),
            (1450, 200_000, 172, Some(264_000), FULL, (156, P, 0)),
            (1650, 200_000, 150, Some(45_000), 0, (150, 0, 200)),
            (1850, 200_000, 172, Some(45_000), 0, (156, 0, 0)),
            (2050, 200_000, 172, Some(264_000), FULL, (140, P, 0)),
            (2250, 0, 172, Some(45_000), 0, (172, 0, 200)),
        ] {
            let cap = match step {
                Some(mw) => gov.tick_with_work(lim, tgt, Some(mw), work),
                None => gov.skip_read_with_work(lim, tgt, false, work),
            };
            let r = gov.clock_reasons(tgt, cap, u16::MAX);
            let dt = gov.count_capped_ns(ms * 1_000_000, live, cap, r, step.is_some(), 1290);
            live = cap;
            assert_eq!((cap, r, dt / 1_000_000), want, "t={ms}");
        }
        let tw = |g: &mut PowerCapGovernor, p, u| g.tick_with_work(200_000, 172, p, u);
        assert_eq!(tw(&mut gov, Some(264_000), FULL), 156);
        assert_eq!(tw(&mut gov, Some(45_000), 0), 156);
        assert_eq!(gov.skip_read_with_work(200_000, 172, false, 150_000), 156);
        assert_eq!(gov.skip_read_with_work(200_000, 172, true, 0), 139);
        assert_eq!(tw(&mut gov, Some(100_000), 50_000), 139);
        assert_eq!(gov.tick_without_reading(172), 74);
        assert_eq!(gov.clock_reasons(172, 74, u16::MAX), P);
        assert_eq!([0; 2].map(|_| tw(&mut gov, Some(45_000), 0)), [80, 86]);
        let mut g = PowerCapGovernor::new(250_000, 74, 172);
        g.clamp_closed_loop_cap(150);
        assert_eq!([0; 2].map(|_| tw(&mut g, Some(45_000), 0)), [156, 162]);
        assert_eq!(tw(&mut g, None, 0), 139);
        assert_eq!(g.clock_reasons(172, 139, u16::MAX), P);
        let mut g = PowerCapGovernor::new(300_000, 74, 124);
        g.tick_with_work(250_000, 124, Some(258_000), FULL);
        g.follow_late_raise(120);
        assert_eq!(g.tick_with_work(250_000, 172, Some(40_000), 0), 122);
        let mut g = PowerCapGovernor::new(250_000, 74, 172);
        let mut t = |m: u32, u| g.tick_with_work(224_000, 172, Some(m * 1_000), u);
        let m = [312, 220, 68, 54, 54, 211, 245, 60, 60, 272];
        let u = [
            200_000, 199_999, 175_600, 1500, 35_600, 114_600, 207_800, 200_001, 199_999, 200_000,
        ];
        let got: [u16; 10] = core::array::from_fn(|i| t(m[i], u[i]));
        assert_eq!(got, [150, 150, 150, 150, 156, 156, 151, 157, 163, 151]);
        let c = [0; 20].map(|_| t(60, 20_000));
        assert_eq!([c[8], c[9], c[18], c[19]], [151, 157, 157, 163]);
        let hi = [t(60, u32::MAX), t(312, 200_000), t(60, 4_100_000)];
        assert_eq!(hi, [169, 147, 153]);
        assert_eq!([0; 3].map(|_| t(60, 0)), [153; 3]);
    }

    #[test]
    fn the_slow_work_keeps_its_rate_through_fast_ticks() {
        let mut pace = TickPace::default();
        // In ms. 7 of the first 50 ticks are followed by a fast one, then all of 40, then none.
        let (mut now, mut fast, mut next_second) = (0, false, 0);
        for tick in 0..130 {
            // Once a second, at the first tick of it.
            let slow_work = pace.start();
            assert_eq!(slow_work, now >= next_second, "tick {tick}, {now} ms");
            if slow_work {
                next_second += 1_000;
            }
            let next = (tick < 50 && tick % 7 == 3) || (50..90).contains(&tick);
            assert_eq!(pace.set_fast(next), next != fast);
            fast = next;
            now += if fast { 50 } else { 200 };
        }
        assert!(next_second > 15_000);
    }

    #[test]
    fn an_input_without_a_limit_or_reading_leaves_the_limit_as_it_is() {
        for (limit, total, input_limit, input) in [
            (250_000, 240_000, 0, 190_000),
            (250_000, 240_000, 175_000, 0),
            (250_000, 0, 175_000, 190_000),
            // No limit on the total stays that. The total can have the lower limit.
            (0, 240_000, 175_000, 190_000),
            (200_000, 240_000, 175_000, 190_000),
        ] {
            let new = PowerCapGovernor::limit_with_input(limit, total, input_limit, input);
            assert_eq!(new, limit);
        }
        // Never 0, which would lift every limit.
        assert_eq!(
            PowerCapGovernor::limit_with_input(250_000, 1, 1, u32::MAX),
            1
        );
    }

    #[test]
    fn without_a_reading_the_cap_is_the_floor_until_readings_return() {
        // The cap was held for an input, or was at the target (idle, light load).
        for before in [150, 172] {
            let mut gov = PowerCapGovernor::new(250_000, 74, before);
            for _ in 0..3 {
                assert_eq!(gov.tick_without_reading(172), 74);
                // What a wake, a new clock lock or a thermal restoration may use at once.
                assert_eq!(gov.ceiling(250_000), 74);
                assert_eq!(gov.ceiling(0), u16::MAX);
                let reasons = gov.clock_reasons(172, 74, u16::MAX);
                assert_eq!(reasons, CLOCK_REASON_SW_POWER_CAP);
            }
            // The first readings lift it step by step, and only below the limit.
            assert_eq!(gov.tick(223_000, 172, Some(224_000)), 74);
            assert_eq!(gov.tick(223_000, 172, Some(100_000)), 80);
            let reasons = gov.clock_reasons(172, 80, u16::MAX);
            assert_eq!(reasons, CLOCK_REASON_SW_POWER_CAP);
            let caps: [u16; 16] = core::array::from_fn(|_| gov.tick(223_000, 172, Some(100_000)));
            assert_eq!((caps[14], caps[15]), (170, 172));
            assert_eq!(gov.clock_reasons(172, 172, u16::MAX), 0);
        }
        assert_eq!(
            PowerCapGovernor::new(250_000, 74, 0).ceiling(250_000),
            u16::MAX
        );
        // A target at or below the floor stays, and is not limited.
        let mut gov = PowerCapGovernor::new(250_000, 74, 172);
        assert_eq!(gov.tick_without_reading(40), 40);
        assert_eq!(gov.clock_reasons(40, 40, u16::MAX), 0);
        // Without a target (0) too, the floor holds for the next one.
        assert_eq!(gov.tick_without_reading(0), 0);
        assert_eq!(gov.ceiling(250_000), 74);
    }

    #[test]
    fn a_tick_without_a_reading_keeps_the_last_cap_once_there_was_one() {
        let mut gov = PowerCapGovernor::new(250_000, 74, 172);
        // 50 W over the limit: 12 steps down.
        assert_eq!(gov.tick(250_000, 172, Some(300_000)), 160);
        let mut w = |p, u| gov.tick_with_work(250_000, 172, p, u);
        assert_eq!([w(Some(45_000), 199_999), w(Some(45_000), 0)], [160; 2]);
        assert_eq!(gov.clock_reasons(172, 160, u16::MAX), 0);
        assert_eq!(gov.tick_with_work(250_000, 172, None, 0), 160);
        assert_eq!(gov.clock_reasons(172, 160, u16::MAX), 1);
        assert_eq!(gov.tick_with_work(250_000, 172, Some(45_000), 1), 160);
        for (limit_mw, target, cap) in [(250_000, 172, 160), (250_000, 90, 90), (250_000, 204, 160)]
        {
            assert_eq!(gov.tick(limit_mw, target, None), cap, "{limit_mw} {target}");
        }
        // 150 W: the estimate, 74 + 98 * 50 / 150 = 106, is lower. 240 W: it is 165, above the kept cap.
        for (limit_mw, cap) in [
            (150_000, 106),
            (240_000, 160),
            (150_000, 106),
            (250_000, 160),
        ] {
            assert_eq!(gov.tick(limit_mw, 172, None), cap, "{limit_mw}");
            assert_eq!(gov.ceiling(limit_mw), cap, "{limit_mw}");
        }
        // A cap that nothing had lowered: the estimate is a power cap.
        let mut gov = PowerCapGovernor::new(250_000, 74, 172);
        assert_eq!(gov.tick(250_000, 172, Some(100_000)), 172);
        let cap = gov.tick(150_000, 172, None);
        assert_eq!(
            (cap, gov.clock_reasons(172, cap, u16::MAX)),
            (106, CLOCK_REASON_SW_POWER_CAP)
        );
        // The reason stays while the readings that come back raise that cap.
        let cap = gov.tick(250_000, 172, Some(100_000));
        assert_eq!(
            (cap, gov.clock_reasons(172, cap, u16::MAX)),
            (112, CLOCK_REASON_SW_POWER_CAP)
        );
        // A cap kept from a thermal step or a clock lock, which the power limit never lowered: the missing reading
        // holds it.
        let mut gov = PowerCapGovernor::new(250_000, 74, 172);
        assert_eq!(gov.tick(250_000, 172, Some(100_000)), 172);
        gov.clamp_closed_loop_cap(90);
        assert_eq!(gov.tick(250_000, 172, None), 90);
        assert_eq!(
            gov.clock_reasons(172, 90, u16::MAX),
            CLOCK_REASON_SW_POWER_CAP
        );
        assert_eq!(gov.clock_reasons(172, 90, 90), CLOCK_REASON_SW_THERMAL);
    }

    #[test]
    fn a_skipped_read_after_a_failed_one_follows_the_current_limit() {
        let mut gov = PowerCapGovernor::new(250_000, 74, 172);
        assert_eq!(gov.tick(250_000, 172, Some(100_000)), 172);
        // A good last read: a skipped one computes no estimate.
        assert_eq!(gov.skip_read(150_000, 172, false), 172);
        // Failed at 150 W, then skipped at 250 W and at 150 W, then a reading.
        assert_eq!(gov.tick(150_000, 172, None), 106);
        assert_eq!(gov.skip_read(250_000, 172, true), 172);
        // The cap is at the target again, so a higher target later has no power reason.
        let cap = gov.tick(250_000, 204, Some(100_000));
        assert_eq!(gov.clock_reasons(204, cap, u16::MAX), 0);
        let cap = gov.skip_read(150_000, 172, true);
        let held = (gov.ceiling(150_000), gov.clock_reasons(172, cap, u16::MAX));
        assert_eq!((cap, held), (106, (106, CLOCK_REASON_SW_POWER_CAP)));
        // The estimate is not kept: the next skipped read follows the limit up and down.
        assert_eq!(gov.skip_read(250_000, 172, true), 172);
        assert_eq!(gov.skip_read(150_000, 172, true), 106);
        assert_eq!(gov.tick(250_000, 172, Some(100_000)), 112);
        // Without any reading the cap of the start stays.
        let mut gov = PowerCapGovernor::new(250_000, 74, 124);
        assert_eq!(gov.skip_read(250_000, 172, true), 124);
    }

    #[test]
    fn a_lower_limit_without_a_reading_ends_a_one_step_raise() {
        // The voltage for more than 124 comes late, before or after a tick without a reading under a lower limit.
        for raise_first in [true, false] {
            let mut gov = PowerCapGovernor::new(250_000, 74, 124);
            assert_eq!(gov.tick(250_000, 124, Some(100_000)), 124);
            if raise_first {
                gov.follow_late_raise(124);
            }
            assert_eq!(gov.tick(150_000, 172, None), 106);
            if !raise_first {
                gov.follow_late_raise(124);
            }
            // One usual step, not 172.
            assert_eq!(gov.tick(250_000, 172, Some(100_000)), 112, "{raise_first}");
        }
    }

    #[test]
    fn power_cap_follows_a_voltage_raise_after_the_start_within_the_limit() {
        // Boot rail clock 124, then the rail allows 172.
        let raised = |lowered: Option<u32>, limit_mw, mw| {
            let mut gov = PowerCapGovernor::new(300_000, 74, 124);
            if let Some(mw) = lowered {
                gov.tick(250_000, 124, Some(mw));
            }
            gov.follow_late_raise(124);
            (gov.tick(limit_mw, 172, Some(mw)), gov)
        };
        let (cap, gov) = raised(None, 250_000, 120_000);
        assert_eq!((cap, gov.ceiling(250_000)), (172, 172));
        // Near the limit the cap stays, and above it the cap falls.
        assert_eq!(raised(None, 125_000, 120_000).0, 124);
        assert_eq!(raised(None, 110_000, 120_000).0, 122);
        // A cap that the power limit has lowered goes on in steps.
        assert_eq!(raised(Some(258_000), 250_000, 120_000).0, 122 + 6);
        // Only the next tick can do it. If that is near the limit, the cap is held from then on.
        let (_, mut gov) = raised(None, 125_000, 120_000);
        assert_eq!(gov.tick(125_000, 172, Some(120_000)), 124);
        assert_eq!(gov.tick(250_000, 172, Some(120_000)), 124 + 6);
        // From the floor of a failed reading the cap goes on in steps.
        gov.follow_late_raise(124);
        assert_eq!(gov.tick_without_reading(172), 74);
        assert_eq!(gov.tick(250_000, 172, Some(120_000)), 74 + 6);
        // Also once it has climbed back.
        let caps = [(); 12].map(|()| gov.tick(250_000, 148, Some(120_000)));
        gov.follow_late_raise(148);
        assert_eq!(
            (caps[11], gov.tick(250_000, 172, Some(120_000))),
            (148, 154)
        );
    }

    #[test]
    fn a_late_raise_does_not_jump_a_cap_that_the_limit_had_lowered_and_that_climbed_back() {
        let mut gov = PowerCapGovernor::new(300_000, 74, 148);
        assert_eq!(gov.tick(250_000, 148, Some(350_000)), 124);
        assert_eq!(
            [(); 4].map(|()| gov.tick(250_000, 148, Some(100_000))),
            [130, 136, 142, 148]
        );
        gov.follow_late_raise(148);
        assert_eq!(gov.tick(250_000, 172, Some(100_000)), 154);
    }

    #[test]
    fn a_raised_target_applies_at_the_next_reading_until_something_lowers_the_cap() {
        const P: u32 = CLOCK_REASON_SW_POWER_CAP;
        // Rows of (target, power; cap, reasons) at 250 W, from a start at 172. 242 W is in the band that holds a
        // lowered cap. `None`: a failed reading. After each tick, `ceiling` is the cap.
        let run = |rows: &[(u16, Option<u32>, u16, u32)]| {
            let mut gov = PowerCapGovernor::new(250_000, 74, 172);
            for (i, &(target, mw, cap, reasons)) in rows.iter().enumerate() {
                let got = gov.tick(250_000, target, mw);
                let why = gov.clock_reasons(target, got, u16::MAX);
                let want = (cap, reasons, cap);
                assert_eq!((got, why, gov.ceiling(250_000)), want, "{rows:?} {i}");
            }
            gov
        };
        // Up twice, once with the power at the limit, then above it: from there the cap is held near the limit, also for
        // a new target.
        run(&[
            (172, Some(242_000), 172, 0),
            (190, Some(250_000), 190, 0),
            (204, Some(100_000), 204, 0),
            (204, Some(258_000), 202, P),
            (204, Some(242_000), 202, P),
            (210, Some(242_000), 202, P),
            (210, Some(100_000), 202 + 6, P),
        ]);
        let mut gov = run(&[(90, Some(242_000), 90, 0), (172, Some(242_000), 172, 0)]);
        // A short tick is enough.
        assert_eq!(gov.tick_with_work(250_000, 190, Some(242_000), 50_000), 190);
        // A start below the target was held back: the cap goes on in steps, also near the limit and for a new target.
        run(&[(190, Some(242_000), 172, P), (190, Some(100_000), 178, 0)]);
        let mut gov = PowerCapGovernor::new(250_000, 74, 74);
        assert_eq!(gov.tick(250_000, 172, Some(100_000)), 80);
        assert_eq!(gov.tick(250_000, 172, Some(100_000)), 86);
        // With the power above the limit nothing goes up. That also counts at the lowest target, where no cap can fall.
        run(&[(172, Some(242_000), 172, 0), (190, Some(250_001), 170, P)]);
        run(&[(74, Some(258_000), 74, 0), (172, Some(258_000), 74, P)]);
        run(&[(74, Some(258_000), 74, 0), (172, Some(242_000), 74, P)]);
        // Without a reading the cap of the last one stays, until the next one.
        run(&[
            (172, Some(242_000), 172, 0),
            (190, None, 172, P),
            (190, Some(242_000), 190, 0),
        ]);
        run(&[(74, Some(258_000), 74, 0), (172, None, 74, P)]);
        // The estimate from a lower limit, before the first reading, has lowered the cap, also for a target that was
        // lower in between.
        let caps = |rows: [(u16, Option<u32>); 3]| {
            let mut gov = PowerCapGovernor::new(300_000, 74, 172);
            rows.map(|(target, mw)| gov.tick(200_000, target, mw))
        };
        let (near, below) = (Some(195_000), Some(189_000));
        assert_eq!(
            caps([(172, None), (172, near), (172, below)]),
            [123, 123, 125]
        );
        assert_eq!(caps([(172, None), (90, near), (172, near)]), [123, 90, 90]);
        // Not a start whose clock step failed, so that there is no cap yet.
        let mut gov = PowerCapGovernor::new(250_000, 74, 0);
        assert_eq!(gov.tick(250_000, 172, Some(242_000)), 172);
        assert_eq!(gov.tick(250_000, 190, Some(242_000)), 190);
        // Nor a start on the boot rail, if the voltage for more comes before the first reading.
        let mut gov = PowerCapGovernor::new(250_000, 74, 124);
        gov.follow_late_raise(124);
        assert_eq!(gov.tick(250_000, 172, Some(100_000)), 172);
        assert_eq!(gov.tick(250_000, 190, Some(242_000)), 190);
        // The voltage for more came late: the next reading decides, and holds only a cap below the target.
        let mut gov = run(&[(172, Some(242_000), 172, 0)]);
        gov.follow_late_raise(172);
        assert_eq!(gov.tick(250_000, 172, Some(242_000)), 172);
        assert_eq!(gov.tick(250_000, 190, Some(242_000)), 190);
        // It came while a clock lock kept the cap below the clock of the boot rail: that cap goes on in steps.
        let mut gov = run(&[(90, Some(242_000), 90, 0)]);
        gov.follow_late_raise(124);
        assert_eq!(gov.tick(250_000, 172, Some(242_000)), 90);
    }

    #[test]
    fn an_idle_clock_stays_within_the_cap_but_not_below_the_floor() {
        let mut gov = PowerCapGovernor::new(250_000, 74, 172);
        for (cap, idle) in [
            (172, [18, 74, 100, 172]),
            (100, [18, 74, 100, 100]),
            (74, [18, 74, 74, 74]),
            (40, [18, 74, 74, 74]),
        ] {
            gov.clamp_closed_loop_cap(cap);
            assert_eq!(gov.ceiling(250_000), cap);
            let clamped = [18, 74, 100, 172].map(|n| gov.power_capped_idle_ndiv(250_000, n));
            assert_eq!(clamped, idle);
            // Without a power limit there is no cap.
            assert_eq!(gov.power_capped_idle_ndiv(0, 172), 172);
        }
    }

    #[test]
    fn power_cap_governor_fast_convergence_within_2s_at_5hz() {
        // #853: Starting from 280 W under sustained FP16 GEMM (NDIV 172), applying -pl 185 W
        // must converge to <= 185 W within <= 10 ticks (<= 2.0 s at 5 Hz) and hold stably.
        let mut gov = PowerCapGovernor::new(300_000, 74, 172);
        let mut ndiv = 172u16;
        let mut converged_tick = None;
        for tick in 1..=25u32 {
            let sim_mw = 80_000u32 + u32::from(ndiv.saturating_sub(74)) * 2_040;
            ndiv = gov.tick(185_000, 172, Some(sim_mw));
            let next_mw = 80_000u32 + u32::from(ndiv.saturating_sub(74)) * 2_040;
            if converged_tick.is_none() && next_mw <= 185_000 {
                converged_tick = Some(tick);
            }
        }
        let t = converged_tick.expect("governor must converge <= 185 W");
        assert!(
            t <= 10,
            "expected convergence within <= 10 ticks (2 s), took {t}"
        );
        let steady_mw = 80_000u32 + u32::from(ndiv.saturating_sub(74)) * 2_040;
        assert!(
            (175_000..=185_000).contains(&steady_mw),
            "expected steady power in [175, 185] W, got {steady_mw} mW"
        );
    }

    #[test]
    fn gr_fallback_busy_treats_no_resident_context_as_idle() {
        // Physical idle GM200 (MSI GTX 980 Ti) before GR context load:
        // 0x200 = 0xdc2df1e1, 0x409b00 = 0, 0x400700 = 0x00400081, 0x2640 = 0x80000000.
        assert!(!gr_fallback_busy(
            0xdc2d_f1e1,
            0x0000_0000,
            0x0040_0081,
            0x8000_0000
        ));
        // GR disabled in PMC_ENABLE (bit 12 clear) -> idle.
        assert!(!gr_fallback_busy(
            0xdc2d_e1e1,
            0x8000_1234,
            0x0000_0001,
            0x8000_0000
        ));
        // Resident context + non-STATE_BUSY bit 22 only -> idle.
        assert!(!gr_fallback_busy(
            0xdc2d_f1e1,
            0x8000_1234,
            0x0040_0000,
            0x0000_0000
        ));
        // Resident context + STATE_BUSY bit 0 or ENGINE_STATUS bit 31 -> busy.
        assert!(gr_fallback_busy(
            0xdc2d_f1e1,
            0x8000_1234,
            0x0000_0001,
            0x0000_0000
        ));
        assert!(gr_fallback_busy(
            0xdc2d_f1e1,
            0x8000_1234,
            0x0000_0000,
            0x8000_0000
        ));
        // PRI errors -> idle.
        assert!(!gr_fallback_busy(
            0xbadf_5000,
            0x8000_1234,
            0x0000_0001,
            0x8000_0000
        ));
        assert!(!gr_fallback_busy(
            0xdc2d_f1e1,
            0x8000_1234,
            0xbadf_1100,
            u32::MAX
        ));
    }

    #[test]
    fn energy_accumulator_integrates_and_never_counts_missing_readings_as_zero() {
        const MS: u64 = 1_000_000;
        assert_eq!(EnergyAccumulator::new(0, Some(0)), Default::default());
        // Ten 100 ms ticks at 333 mW preserve the fractional remainder.
        let mut frac = EnergyAccumulator::new(0, Some(333));
        let mut sum_f = 0u64;
        for step in 1..=10u64 {
            sum_f += frac.record(step * 100 * MS, Some(333));
        }
        assert_eq!(sum_f, 333);

        let mut ramp = EnergyAccumulator::new(0, Some(40_000));
        assert_eq!(ramp.record_startup_interval(5 * MS), 200);
        assert_eq!(ramp.record(205 * MS, Some(100_000)), 14_000);

        // A single missing or out-of-range reading must NOT count as 0 W or poison the anchor:
        // 100 W at 0 ms, None at 200 ms, 0 at 300 ms, 100 W at 400 ms -> 40,000 mJ across 400 ms.
        let mut gap = EnergyAccumulator::new(0, Some(100_000));
        assert_eq!(gap.record(200 * MS, None), 0);
        assert_eq!(gap.record(300 * MS, Some(0)), 0);
        assert_eq!(gap.record(350 * MS, Some(500_000)), 0);
        assert_eq!(gap.record(400 * MS, Some(100_000)), 40_000);

        // Sustained outage (> 1 s) adds 0 while absent and discards the stale anchor on recovery.
        for gap in [2_000 * MS, 5_000 * MS] {
            let mut outage = EnergyAccumulator::new(0, Some(200_000));
            assert_eq!(outage.record(gap / 2, None), 0);
            assert_eq!(outage.record(gap, Some(50_000)), 0);
            assert_eq!(outage.record(gap + 200 * MS, Some(50_000)), 10_000);
        }

        let mut same_time = EnergyAccumulator::new(0, Some(40_000));
        assert_eq!(same_time.record(0, Some(100_000)), 0);
        assert_eq!(same_time.record(200 * MS, Some(40_000)), 8_000);

        // Non-advancing clock and max valid power (450 W over 1 s) never overflow or panic.
        let mut maxp = EnergyAccumulator::new(5_000 * MS, Some(VALID_POWER_MW_MAX));
        assert_eq!(maxp.record(4_900 * MS, Some(VALID_POWER_MW_MAX)), 0);
        assert_eq!(maxp.record(6_000 * MS, Some(VALID_POWER_MW_MAX)), 450_000);

        let mut first = EnergyAccumulator::new(0, None);
        assert_eq!(first.record_startup_interval(5 * MS), 0);
        assert_eq!(first.record(700 * MS, Some(40_000)), 0);
        assert_eq!(first.record(800 * MS, Some(40_000)), 4_000);
    }
}
