//! Pure `no_std` 580.178.04 GSP-RM telemetry codec for Linux `/sys/class/hwmon`.
//!
//! Encodes request payloads and decodes live replies for both:
//! 1. Active TTL-cached GSP-RM polling from `hwmon_adapter.c` (making `/sys/class/hwmon`
//!    standalone for `lm-sensors` / `btop` / `nvtop` without any NVML daemon running).
//! 2. Zero-extra-RPC reply mirroring when an NVML client already queries these controls
//!    through `gsp_route.rs`.

/// `NV2080_CTRL_CMD_THERMAL_CHANNEL_GET_INFO` (1456 B).
pub const CMD_THERMAL_CHANNEL_GET_INFO: u32 = 0x2080_853a;
pub const LEN_THERMAL_CHANNEL_GET_INFO: usize = 1456;

/// `NV2080_CTRL_CMD_THERMAL_CHANNEL_GET_STATUS` (1832 B).
pub const CMD_THERMAL_CHANNEL_GET_STATUS: u32 = 0x2080_853b;
pub const LEN_THERMAL_CHANNEL_GET_STATUS: usize = 1832;

/// `NV2080_CTRL_CMD_THERMAL_EVENT_TEMP` (24 B).
pub const CMD_THERMAL_EVENT_TEMP: u32 = 0x2080_8546;
pub const LEN_THERMAL_EVENT_TEMP: usize = 24;
pub const THERMAL_EVENT_SLOWDOWN: u8 = 0x0d;
pub const THERMAL_EVENT_SHUTDOWN: u8 = 0x16;

/// `NV2080_CTRL_CMD_THERMAL_POLICY_GET_INFO` (1784 B). Ada GSP-RM answers `0x2080_8546`
/// with `NV_ERR_NOT_SUPPORTED`; libnvidia-ml then derives the limits from this policy pair.
pub const CMD_THERMAL_POLICY_GET_INFO: u32 = 0x2080_852a;
pub const LEN_THERMAL_POLICY_GET_INFO: usize = 1784;

/// `NV2080_CTRL_CMD_THERMAL_POLICY_GET_CONTROL` (1440 B).
pub const CMD_THERMAL_POLICY_GET_CONTROL: u32 = 0x2080_852c;
pub const LEN_THERMAL_POLICY_GET_CONTROL: usize = 1440;

/// `NV2080_CTRL_CMD_PMGR_PWR_MONITOR_GET_INFO` (11680 B).
pub const CMD_PMGR_PWR_MONITOR_GET_INFO: u32 = 0x2080_a612;
pub const LEN_PMGR_PWR_MONITOR_GET_INFO: usize = 11680;

/// `NV2080_CTRL_CMD_PMGR_PWR_MONITOR_GET_STATUS` (16916 B).
pub const CMD_PMGR_PWR_MONITOR_GET_STATUS: u32 = 0x2080_a613;
pub const LEN_PMGR_PWR_MONITOR_GET_STATUS: usize = 16916;

/// `NV2080_CTRL_CMD_PMGR_PWR_POLICY_GET_INFO` (8620 B).
pub const CMD_PMGR_PWR_POLICY_GET_INFO: u32 = 0x2080_a618;
pub const LEN_PMGR_PWR_POLICY_GET_INFO: usize = 8620;

/// `NV2080_CTRL_CMD_PMGR_PWR_POLICY_IDX_LIMIT_ARB_OUTPUT_GET` (8 B).
pub const CMD_PMGR_PWR_POLICY_LIMIT_GET: u32 = 0x2080_a61f;
pub const LEN_PMGR_PWR_POLICY_LIMIT_GET: usize = 8;

/// `NV2080_CTRL_CMD_CLK_GET_INFO_V2` (1544 B).
pub const CMD_CLK_GET_INFO_V2: u32 = 0x2080_9004;
pub const LEN_CLK_GET_INFO_V2: usize = 1544;
pub const CLK_DOMAIN_GPCCLK: u32 = 0x0000_0001;
pub const CLK_DOMAIN_MCLK: u32 = 0x0000_0010;

/// `NV2080_CTRL_CMD_PERF_GET_UTILIZATION_V2` (1168 B).
pub const CMD_PERF_GET_UTILIZATION_V2: u32 = 0x2080_a097;
pub const LEN_PERF_GET_UTILIZATION_V2: usize = 1168;
pub const UTIL_DOMAIN_GR: u32 = 0x0000_0001;
pub const UTIL_DOMAIN_FB: u32 = 0x0000_0010;

/// `NV2080_CTRL_CMD_PERF_GET_CURRENT_PSTATE` (4 B).
pub const CMD_PERF_GET_CURRENT_PSTATE: u32 = 0x2080_2068;
pub const LEN_PERF_GET_CURRENT_PSTATE: usize = 4;

/// `NV2080_CTRL_CMD_VOLT_RAILS_GET_INFO` (2188 B = `0x0c + 32 * 0x44`).
pub const CMD_VOLT_RAILS_GET_INFO: u32 = 0x2080_b201;
pub const LEN_VOLT_RAILS_GET_INFO: usize = 2188;
/// Header size (`params[0..4]` super, `[4..8]` objMask, `[8]` voltageDomainHAL, `[9..12]` pad).
pub const VOLT_RAIL_INFO_BASE: usize = 0x0c;
/// `NV2080_CTRL_VOLT_VOLT_RAIL_INFO` stride (`0x0c + 32 * 0x44 = 0x88c = 2188`).
pub const VOLT_RAIL_INFO_STRIDE: usize = 0x44;
/// `voltDomain` offset inside one `NV2080_CTRL_VOLT_VOLT_RAIL_INFO` entry (`0x0c + 0x3d = 0x49`).
///
/// Verified against stock `580.178.04` `nv-kernel.o_binary`: `_nv000915rm` (`0x2a55ab`) stores
/// `_nv060958rm()`'s `voltDomain` at `[rbp+0x101]` (`obj+0x89` relative to struct base `rbp+0x78`),
/// `_nv060735rm` (`0x9ccb38..0x9ccb47`) copies `obj+0x89`, and `_nv060754rm` (`0x9ceaf0`,
/// `VOLT_RAIL::getInfo`, stride `0x44` via `_nv060786rm` `0x9cf08b` `rdi + idx * 0x44 + 0x0c`)
/// writes `obj+0x88 -> +0x3c` (`0x9ceba6`), `obj+0x89 -> +0x3d` (`0x9cebb2..0x9cebbb`), and
/// `obj+0x8a -> +0x3e` (`0x9cebbe`). The prior `0x3f` (`0x0c + 0x33`) confused `GET_INFO` with the
/// PMU `BOARDOBJ_SET` serializer `_nv060766rm` (`0x9cf1d1..0x9cf1d9`: `obj+0x89 -> +0x33`).
pub const VOLT_RAIL_INFO_DOMAIN_OFF: usize = 0x3d;

/// `NV2080_CTRL_CMD_VOLT_RAILS_GET_STATUS` (3232 B).
pub const CMD_VOLT_RAILS_GET_STATUS: u32 = 0x2080_b202;
pub const LEN_VOLT_RAILS_GET_STATUS: usize = 3232;
pub const VOLT_RAIL_DOMAIN_LOGIC: u8 = 1;

/// `HwmonSample::valid_mask` bits.
pub const VALID_TEMP: u32 = 1 << 0;
pub const VALID_TEMP_MAX: u32 = 1 << 1;
pub const VALID_TEMP_CRIT: u32 = 1 << 2;
pub const VALID_POWER: u32 = 1 << 3;
pub const VALID_POWER_CAP: u32 = 1 << 4;
pub const VALID_VOLT: u32 = 1 << 5;
pub const VALID_GPC_CLK: u32 = 1 << 6;
pub const VALID_MEM_CLK: u32 = 1 << 7;
pub const VALID_GPU_UTIL: u32 = 1 << 8;
pub const VALID_MEM_UTIL: u32 = 1 << 9;
pub const VALID_PSTATE: u32 = 1 << 10;
pub const VALID_TEMP_HOTSPOT: u32 = 1 << 11;
pub const VALID_TEMP_MEM: u32 = 1 << 12;
pub const VALID_PIN_TELEMETRY: u32 = 1 << 13;

/// Not a channel: the provider measures the limits (`TEMP_MAX`, `TEMP_CRIT`, `POWER_CAP`) at every poll, so a limit
/// bit it leaves out means there is no current value (the adapter then stops serving it) rather than "unchanged".
pub const VALID_LIMITS_LIVE: u32 = 1 << 14;
/// Not a channel: live values were measured no earlier than [`HwmonSample::source_time_ms`] and expire at
/// [`HwmonSample::source_deadline_ms`]. Static limits and pins keep their own lifetimes.
/// Both timestamps use `CLOCK_MONOTONIC` (`ktime_get_ns`, the clock
/// of `nv_rs_clock_monotonic_ns`) in milliseconds, truncated to 32 bits; the adapter dates them from their measurement,
/// not from its copy, and stops serving them at the earlier of its own age bound and the source's deadline. Absolute
/// times, so a delay between the poll and the adapter's copy does not extend their life.
pub const VALID_SOURCE_AGE: u32 = 1 << 15;

/// C-ABI telemetry snapshot shared between Rust GSP-RM polling and `hwmon_adapter.c`.
/// Must stay layout-identical to `struct nv_rs_hwmon_sample` in `hwmon_adapter.h` (128 bytes: past that, a copy or a
/// zeroing of it becomes a `memcpy`/`memset` call, which the kernel object must not make).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HwmonSample {
    pub valid_mask: u32,
    pub temp_mc: i32,
    pub temp_max_mc: i32,
    pub temp_crit_mc: i32,
    pub power_uw: u64,
    pub power_cap_uw: u64,
    pub volt_mv: u32,
    pub gpc_mhz: u32,
    pub mem_mhz: u32,
    pub gpu_util_pct: u32,
    pub mem_util_pct: u32,
    pub pstate: u32,
    pub temp_hotspot_mc: i32,
    pub temp_mem_mc: i32,
    pub pin_valid_mask: u8,
    pub pin_source: u8,
    pub pin_guard_flags: u8,
    pub _pin_pad: u8,
    pub curr_pin_ma: [u32; super::hwmon_12vhpwr::PIN_COUNT],
    pub in_pin_mv: [u32; super::hwmon_12vhpwr::PIN_COUNT],
    /// Elapsed milliseconds between pin/rail acquisition and sample publication (`0` = now).
    /// Allows `hwmon_adapter.c` to enforce the 2-second TTL from acquisition rather than publication.
    pub pin_acq_age_ms: u32,
    /// With [`VALID_SOURCE_AGE`]: earliest possible live measurement (`CLOCK_MONOTONIC`, ms, the low
    /// 32 bits: [`monotonic_ms`]).
    pub source_time_ms: u32,
    /// With [`VALID_SOURCE_AGE`]: the expiry time of the dated fields
    /// (`CLOCK_MONOTONIC`, ms, the low 32 bits). The adapter compares both with its clock modulo 2^32.
    pub source_deadline_ms: u32,
}
const _: () = assert!(core::mem::size_of::<HwmonSample>() == 128);

/// Validates a whole-degree temperature returned by GSP-RM `0x2080_0513` (`1..=150 °C`)
/// and converts it to signed Celsius for `HwmonSample` and `GpuFacts::set_temp_celsius`.
pub const fn gsp_valid_temp_c(c: u32) -> Option<i32> {
    if matches!(c, 1..=150) {
        Some(c as i32)
    } else {
        None
    }
}

/// A `CLOCK_MONOTONIC` time in nanoseconds as the low 32 bits of its milliseconds ([`HwmonSample::source_time_ms`]).
pub const fn monotonic_ms(ns: u64) -> u32 {
    (ns / 1_000_000) as u32
}

impl HwmonSample {
    /// Date live fields from the oldest measurement, including time spent
    /// waiting for later fields and handing the sample to the adapter.
    pub fn set_source_age(&mut self, measured_ns: u64, max_age_ns: u64) {
        self.valid_mask |= VALID_SOURCE_AGE;
        self.source_time_ms = monotonic_ms(measured_ns);
        self.source_deadline_ms = monotonic_ms(measured_ns.saturating_add(max_age_ns));
    }

    /// Builds a field-masked snapshot containing ONLY measurements that actually
    /// arrived from a live poll. Unavailable (`None`) fields keep their `valid_mask`
    /// bit cleared so `/sys/class/hwmon` returns `-ENODATA` instead of publishing
    /// cached fallback defaults (such as 30 C / 830 mV).
    pub fn from_optional_readings(
        temp_c: Option<i32>,
        power_mw: Option<u32>,
        gpc_khz: Option<u32>,
        mclk_khz: Option<u32>,
        gpu_util_pct: Option<u32>,
        mem_util_pct: Option<u32>,
    ) -> Self {
        let mut s = Self::default();
        if let Some(c) = temp_c {
            s.set_temp_c(c);
        }
        if let Some(mw) = power_mw {
            if mw > 0 {
                s.power_uw = u64::from(mw) * 1000;
                s.valid_mask |= VALID_POWER;
            }
        }
        if let Some(khz) = gpc_khz {
            s.set_gpc_khz(khz);
        }
        if let Some(khz) = mclk_khz {
            let mhz = khz / 1000;
            if mhz > 0 {
                s.mem_mhz = mhz.min(i32::MAX as u32);
                s.valid_mask |= VALID_MEM_CLK;
            }
        }
        if let Some(pct) = gpu_util_pct {
            s.gpu_util_pct = pct.min(100);
            s.valid_mask |= VALID_GPU_UTIL;
        }
        if let Some(pct) = mem_util_pct {
            s.mem_util_pct = pct.min(100);
            s.valid_mask |= VALID_MEM_UTIL;
        }
        s
    }

    /// Add a decoded limit in millidegrees. Zero denotes an unavailable
    /// boot reading and must not replace a limit learned from a later reply.
    pub fn set_thermal_limit_mc(&mut self, event: u8, mc: i32) {
        if mc <= 0 {
            return;
        }
        match event {
            THERMAL_EVENT_SLOWDOWN => {
                self.temp_max_mc = mc;
                self.valid_mask |= VALID_TEMP_MAX;
            }
            THERMAL_EVENT_SHUTDOWN => {
                self.temp_crit_mc = mc;
                self.valid_mask |= VALID_TEMP_CRIT;
            }
            _ => {}
        }
    }

    /// Populates `temp_mc` and `VALID_TEMP` in-place when `c` is in `-40..=150` °C.
    pub fn set_temp_c(&mut self, c: i32) {
        if (super::thermal_power::DIE_TEMP_MIN_C..=150).contains(&c) {
            self.temp_mc = c * 1000;
            self.valid_mask |= VALID_TEMP;
        }
    }

    /// Populates `gpc_mhz` and `VALID_GPC_CLK` in-place when `khz >= 1000`.
    pub fn set_gpc_khz(&mut self, khz: u32) {
        let mhz = khz / 1000;
        if mhz > 0 {
            self.gpc_mhz = mhz.min(i32::MAX as u32);
            self.valid_mask |= VALID_GPC_CLK;
        }
    }

    /// Adds rail voltage in millivolts from a microvolt reading when `>= 1 mV`.
    pub fn with_volt_uv(mut self, volt_uv: u32) -> Self {
        if volt_uv >= 1000 {
            self.volt_mv = (volt_uv / 1000).min(i32::MAX as u32);
            self.valid_mask |= VALID_VOLT;
        }
        self
    }

    /// Adds a performance state index (`0..=15`, e.g. `0` for `P0`, `8` for `P8`).
    pub fn with_pstate(mut self, pstate: u32) -> Self {
        if pstate <= 15 {
            self.pstate = pstate;
            self.valid_mask |= VALID_PSTATE;
        }
        self
    }

    /// Applies decoded per-pin 12VHPWR/12V-2x6 or multi-rail PMGR current/voltage telemetry.
    pub fn apply_pin_telemetry(
        &mut self,
        snap: &super::hwmon_12vhpwr::PinTelemetrySnapshot,
    ) -> bool {
        let mask = snap.valid_mask & 0x3f;
        if mask == 0 || snap.source == super::hwmon_12vhpwr::PIN_SOURCE_NONE {
            return false;
        }
        self.pin_valid_mask = mask;
        self.pin_source = snap.source;
        self.pin_guard_flags = snap.guard_flags;
        let mut i = 0usize;
        while i < super::hwmon_12vhpwr::PIN_COUNT {
            self.curr_pin_ma[i] = snap.curr_ma[i];
            self.in_pin_mv[i] = snap.volt_mv[i];
            i += 1;
        }
        self.valid_mask |= VALID_PIN_TELEMETRY;
        true
    }
}

use crate::le::{get::u32 as rd32, set::u32 as wr32};

/// Converts NVIDIA S24.8 fixed-point Celsius to millidegrees Celsius in `i64`
/// so callers can validate range before narrowing to `i32`.
#[inline(always)]
pub fn fxp24_8_to_millic_i64(raw: i32) -> i64 {
    (i64::from(raw) * 1000) >> 8
}

/// Converts NVIDIA S24.8 fixed-point Celsius to millidegrees Celsius, saturating on overflow.
#[inline(always)]
pub fn fxp24_8_to_millic(raw: i32) -> i32 {
    fxp24_8_to_millic_i64(raw).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

/// Thermal channel types (`NV2080_CTRL_THERMAL_THERM_CHANNEL_TYPE_*`) stored at
/// `0x30 + idx * 0x2c + 1` in `0x2080_853a` (`THERMAL_CHANNEL_GET_INFO`, 1456 B).
pub const THERM_CH_TYPE_GPU_AVG: u8 = 0;
pub const THERM_CH_TYPE_GPU_MAX: u8 = 1;
pub const THERM_CH_TYPE_MEMORY: u8 = 3;

const THERM_INFO_CHANNELS_OFF: usize = 0x30;
const THERM_INFO_CHANNEL_STRIDE: usize = 0x2c;

/// Discovered GPU thermal channel indices from `0x2080_853a` (`THERMAL_CHANNEL_GET_INFO`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ThermalChannelMap {
    /// `temp1`: primary GPU edge / average temperature channel.
    pub gpu_edge: Option<u8>,
    /// `temp2`: GPU hotspot / max temperature channel (only set when distinct from `gpu_edge`).
    pub gpu_hotspot: Option<u8>,
    /// `temp3`: VRAM (GDDR6/6X/7 or HBM) junction temperature channel.
    pub vram_junc: Option<u8>,
}

impl ThermalChannelMap {
    pub const fn is_empty(&self) -> bool {
        self.gpu_edge.is_none() && self.gpu_hotspot.is_none() && self.vram_junc.is_none()
    }

    /// Bitmask of all discovered thermal channels for a single `0x2080_853b` RPC.
    pub const fn poll_mask(&self) -> u32 {
        let mut mask = 0u32;
        if let Some(ch) = self.gpu_edge {
            if ch < 32 {
                mask |= 1u32 << ch;
            }
        }
        if let Some(ch) = self.gpu_hotspot {
            if ch < 32 {
                mask |= 1u32 << ch;
            }
        }
        if let Some(ch) = self.vram_junc {
            if ch < 32 {
                mask |= 1u32 << ch;
            }
        }
        mask
    }
}

fn valid_therm_ch(ch: u8, mask: u32) -> Option<u8> {
    if ch < 32 && (mask == 0 || (mask & (1u32 << ch)) != 0) {
        Some(ch)
    } else {
        None
    }
}

fn find_therm_ch_by_type(
    buf: &[u8],
    mask: u32,
    wanted: Option<u8>,
    require_local: bool,
) -> Option<u8> {
    let mut i = 0u8;
    while i < 32 {
        if (mask & (1u32 << i)) != 0 {
            let off = THERM_INFO_CHANNELS_OFF + usize::from(i) * THERM_INFO_CHANNEL_STRIDE;
            let kind = (off + 2 <= buf.len() && buf[off] != 0).then(|| buf[off + 1]);
            if kind == wanted && (!require_local || buf.get(off + 2) == Some(&0)) {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

/// Parses GPU edge, GPU hotspot, and VRAM junction channel indices from a `0x2080_853a` reply.
///
/// Reads `priChIdx[]` at `+0x24` (`GPU_AVG`), `+0x25` (`GPU_MAX`), `+0x26` (`BOARD`), `+0x27` (`MEMORY`)
/// and, when present, `+0x28` (`PWR_SUPPLY`). Falls back to the table at `+0x30 + i * 0x2c` when a primary index is
/// absent (`0xff`). `gpu_hotspot` is populated only when distinct from `gpu_edge`, and
/// `vram_junc` is populated only when distinct from both GPU channels.
pub fn parse_thermal_channels(buf: &[u8]) -> ThermalChannelMap {
    if buf.len() < 0x28 {
        return ThermalChannelMap::default();
    }
    let mask = rd32(buf, 0x04).unwrap_or(0);
    let pri_avg = valid_therm_ch(buf[0x24], mask);
    let pri_max = valid_therm_ch(buf[0x25], mask);
    let pri_board = valid_therm_ch(buf[0x26], mask);
    let pri_mem = valid_therm_ch(buf[0x27], mask);
    let pri_power = buf.get(0x28).and_then(|&ch| valid_therm_ch(ch, mask));
    // A descriptor can fill a missing role, but cannot reassign a primary
    // channel (including BOARD and PWR_SUPPLY) or a previous fallback.
    let mut available = mask;
    for ch in [pri_avg, pri_max, pri_board, pri_mem, pri_power]
        .into_iter()
        .flatten()
    {
        available &= !(1u32 << ch);
    }
    let mut take = |kind, require_local| {
        let ch = find_therm_ch_by_type(buf, available, kind, require_local)?;
        available &= !(1u32 << ch);
        Some(ch)
    };

    // Only a distinct local AVG (tgtGpu at descriptor +2) can displace a
    // primary MAX from the edge reading and leave it available as hotspot.
    let gpu_edge = pri_avg
        .or_else(|| take(Some(THERM_CH_TYPE_GPU_AVG), pri_max.is_some()))
        .or(pri_max)
        .or_else(|| take(Some(THERM_CH_TYPE_GPU_MAX), false))
        // Only fall back to an unlabelled sensor after trying both GPU types.
        .or_else(|| take(None, false));

    let gpu_hotspot = pri_max
        .filter(|&c| Some(c) != gpu_edge)
        .or_else(|| take(Some(THERM_CH_TYPE_GPU_MAX), false));

    let vram_junc = pri_mem
        .filter(|&c| Some(c) != gpu_edge && Some(c) != gpu_hotspot)
        .or_else(|| take(Some(THERM_CH_TYPE_MEMORY), false));

    ThermalChannelMap {
        gpu_edge,
        gpu_hotspot,
        vram_junc,
    }
}

/// Extracts the primary GPU thermal channel index from a `0x2080_853a` reply.
pub fn parse_thermal_channel_info(buf: &[u8]) -> Option<u8> {
    parse_thermal_channels(buf).gpu_edge
}

/// Encodes a `0x2080_853b` (`THERMAL_CHANNEL_GET_STATUS`) request for `channel_mask`.
pub fn encode_thermal_channel_status_mask_req(buf: &mut [u8], channel_mask: u32) -> bool {
    if buf.len() < LEN_THERMAL_CHANNEL_GET_STATUS || channel_mask == 0 {
        return false;
    }
    wr32(buf, 0x00, 1);
    wr32(buf, 0x04, channel_mask);
    true
}

/// Encodes a `0x2080_853b` (`THERMAL_CHANNEL_GET_STATUS`) request for channel `ch`.
pub fn encode_thermal_channel_status_req(buf: &mut [u8], ch: u8) -> bool {
    if ch >= 32 {
        return false;
    }
    encode_thermal_channel_status_mask_req(buf, 1u32 << ch)
}

// Discovery identifies the sensor, but only slots selected by this status
// reply can refresh a reading. Without a preferred slot use the first set bit.
fn selected_status_slot(buf: &[u8], preferred: Option<u8>) -> Option<usize> {
    let mask = rd32(buf, 0x04)?;
    let idx = preferred.unwrap_or_else(|| mask.trailing_zeros() as u8);
    super::gv100_pmu_tables::e32_contains(mask, idx).then_some(usize::from(idx))
}

/// Decodes GPU temperature in millidegrees Celsius from a `0x2080_853b` reply.
pub fn decode_thermal_channel_status(buf: &[u8], ch: Option<u8>) -> Option<i32> {
    if buf.len() < 0x28 + 0x38 {
        return None;
    }
    let base = 0x28 + selected_status_slot(buf, ch)? * 0x38;
    temp_millic(rd32(buf, base + 4)? as i32)
}

/// An `NvTemp` (signed 24.8 fixed point Celsius) as millidegrees, when it is a plausible reading.
fn temp_millic(raw: i32) -> Option<i32> {
    let mc = fxp24_8_to_millic_i64(raw);
    if (-40_000..=150_000).contains(&mc) && mc != 0 {
        Some(mc as i32)
    } else {
        None
    }
}

/// A power reading in mW as microwatts, when plausible.
fn power_uw(mw: u32) -> Option<u64> {
    (1..=2_000_000).contains(&mw).then(|| u64::from(mw) * 1000)
}

/// A power limit in mW as microwatts, when plausible.
fn power_cap_uw(mw: u32) -> Option<u64> {
    (1_000..=2_000_000)
        .contains(&mw)
        .then(|| u64::from(mw) * 1000)
}

/// A clock in kHz as MHz, when non-zero after the division.
fn clock_mhz(khz: u32) -> Option<u32> {
    let mhz = khz / 1000;
    (mhz > 0).then_some(mhz)
}

/// The P-state index (`0..=15`) of an `NV2080_CTRL_PERF_PSTATES_*` bit.
fn pstate_index(mask: u32) -> Option<u32> {
    if mask == 0 {
        return None;
    }
    let idx = mask.trailing_zeros();
    (idx <= 15).then_some(idx)
}

/// Decodes GPU edge, hotspot, and VRAM junction temperatures from a single `0x2080_853b` reply
/// into `out`, setting the corresponding `VALID_TEMP*` bits.
pub fn decode_thermal_channels_status(
    buf: &[u8],
    map: ThermalChannelMap,
    out: &mut HwmonSample,
) -> bool {
    let mut hit = false;
    if let Some(ch) = map.gpu_edge {
        if let Some(mc) = decode_thermal_channel_status(buf, Some(ch)) {
            out.temp_mc = mc;
            out.valid_mask |= VALID_TEMP;
            hit = true;
        }
    }
    if let Some(ch) = map.gpu_hotspot {
        if let Some(mc) = decode_thermal_channel_status(buf, Some(ch)) {
            out.temp_hotspot_mc = mc;
            out.valid_mask |= VALID_TEMP_HOTSPOT;
            hit = true;
        }
    }
    if let Some(ch) = map.vram_junc {
        if let Some(mc) = decode_thermal_channel_status(buf, Some(ch)) {
            out.temp_mem_mc = mc;
            out.valid_mask |= VALID_TEMP_MEM;
            hit = true;
        }
    }
    hit
}

/// Encodes a `0x2080_8546` (`THERMAL_EVENT_TEMP`) request for `event_id`.
pub fn encode_thermal_event_temp_req(buf: &mut [u8], event_id: u8) -> bool {
    if buf.len() < LEN_THERMAL_EVENT_TEMP {
        return false;
    }
    buf[0] = event_id;
    true
}

/// Decodes a thermal limit (m°C) from a `0x2080_8546` reply.
pub fn decode_thermal_event_temp(buf: &[u8]) -> Option<i32> {
    decode_thermal_limit(buf, 30_000..=150_000)
}

/// Boot historically validated the truncated whole degrees in 1..=150.
pub fn decode_boot_thermal_event_temp(buf: &[u8]) -> Option<i32> {
    decode_thermal_limit(buf, 1_000..=150_999)
}

fn decode_thermal_limit(buf: &[u8], range: core::ops::RangeInclusive<i64>) -> Option<i32> {
    let raw = rd32(buf, 0x04)? as i32;
    let mc = fxp24_8_to_millic_i64(raw);
    if range.contains(&mc) {
        Some(mc as i32)
    } else {
        None
    }
}

// GET_INFO and GET_CONTROL each select entries in their own 16-policy table.
// A valid discovery index alone cannot validate the later control slot.
fn selected_thermal_policy_mask(buf: &[u8], idx: u8) -> Option<u32> {
    let mask = rd32(buf, 0x08)?;
    (idx < 16 && super::gv100_pmu_tables::e32_contains(mask, idx)).then_some(mask)
}

/// Extracts `(objMask, gpuMaxIdx)` from a `0x2080_852a` reply (libnvidia-ml `0xb6240`):
/// `objMask` at `+0x08`, `policyIdxs[3]` (GPU max operating temp policy) at `+0x13`.
pub fn parse_thermal_policy_info(buf: &[u8]) -> Option<(u32, u8)> {
    let idx = *buf.get(0x13)?;
    Some((selected_thermal_policy_mask(buf, idx)?, idx))
}

/// Encodes a `0x2080_852c` request: `objMask` at `+0x08` (libnvidia-ml `0xb70a4`).
pub fn encode_thermal_policy_control_req(buf: &mut [u8], mask: u32) -> bool {
    if buf.len() < LEN_THERMAL_POLICY_GET_CONTROL || mask == 0 {
        return false;
    }
    wr32(buf, 0x08, mask);
    true
}

/// Decodes `(slowdown_mc, shutdown_mc)` from a `0x2080_852c` reply (`0x2080_852a` supplied
/// `gpu_max_idx`). The GPU max operating temp is the S24.8 value at `0x24 + 88 * idx`; the
/// header holds two T.Limit offsets (`+0x18`, `+0x1c`, S24.8 C, `0xff00` = unset) relative to
/// it (`T.Limit = max_op - T`), so the absolute threshold is `max_op - offset`. The offsets are
/// not labelled in the header, so the lower threshold is slowdown and the higher is shutdown.
pub fn decode_thermal_policy_limits(buf: &[u8], gpu_max_idx: u8) -> Option<(i32, i32)> {
    selected_thermal_policy_mask(buf, gpu_max_idx)?;
    let max_raw = rd32(buf, 0x24 + 88 * usize::from(gpu_max_idx))? as i32;
    if !(30_000..=150_000).contains(&fxp24_8_to_millic_i64(max_raw)) {
        return None;
    }
    let abs = |off: usize| -> Option<i64> {
        let raw = rd32(buf, off)? as i32;
        if raw == 0xff00 {
            return None;
        }
        // Subtract in S24.8 so rounding the offset cannot add a millidegree.
        Some(fxp24_8_to_millic_i64(max_raw.checked_sub(raw)?))
    };
    let (a, b) = (abs(0x18)?, abs(0x1c)?);
    let (lo, hi) = (a.min(b), a.max(b));
    ((30_000..=150_000).contains(&lo) && hi <= 150_000 && lo != hi)
        .then_some((lo as i32, hi as i32))
}

/// Extracts the power monitor channel mask from a `0x2080_a612` reply.
/// `NV2080_CTRL_PMGR_PWR_MONITOR_GET_INFO_PARAMS`: `channelMask` is at `+0x08`
/// (`super.objMask` after the 8-byte header).
pub fn parse_pwr_monitor_info(buf: &[u8]) -> Option<u32> {
    rd32(buf, 0x08).filter(|&mask| mask != 0)
}

/// Encodes a `0x2080_a613` (`PMGR_PWR_MONITOR_GET_STATUS`) request.
pub fn encode_pwr_monitor_status_req(buf: &mut [u8], channel_mask: u32) -> bool {
    if buf.len() < LEN_PMGR_PWR_MONITOR_GET_STATUS || channel_mask == 0 {
        return false;
    }
    wr32(buf, 0x00, 0xff);
    wr32(buf, 0x04, channel_mask);
    true
}

/// Decodes total GPU board power in microwatts from a `0x2080_a613` reply.
pub fn decode_pwr_monitor_status(buf: &[u8]) -> Option<u64> {
    power_uw(rd32(buf, 0x08)?)
}

/// Selects the `0x2080_a61f` request index the way libnvidia-ml 580.178.04 does
/// (`nvmlDeviceGetPowerManagementLimit`, `0xfee25`): `1` when `policyIdxs[0]` (`+0x28`) is
/// present, else `8` when `policyIdxs[2]` (`+0x2a`) is present, else `3` when
/// `policyIdxMap[3]` (`+0x47`) is present (`0xff` = absent). All are literal semantic indices.
pub fn parse_pwr_policy_info(buf: &[u8]) -> Option<u8> {
    if buf.len() < 0x30 {
        return None;
    }
    if buf[0x28] != 0xff {
        Some(0x01)
    } else if buf[0x2a] != 0xff {
        Some(0x08)
    } else if buf.len() > 0x47 && buf[0x47] != 0xff {
        Some(0x03)
    } else {
        None
    }
}

/// Encodes a `0x2080_a61f` (`PMGR_PWR_POLICY_IDX_LIMIT_ARB_OUTPUT_GET`) request.
pub fn encode_pwr_policy_limit_req(buf: &mut [u8], policy_idx: u8) -> bool {
    if buf.len() < LEN_PMGR_PWR_POLICY_LIMIT_GET || policy_idx >= 32 {
        return false;
    }
    buf[0] = policy_idx;
    true
}

/// Decodes active GPU power cap in microwatts from a `0x2080_a61f` reply.
pub fn decode_pwr_policy_limit(buf: &[u8]) -> Option<u64> {
    power_cap_uw(rd32(buf, 0x04)?)
}

/// Encodes a `0x2080_9004` (`CLK_GET_INFO_V2`) request for GPCCLK and MCLK.
pub fn encode_clk_get_info_v2_req(buf: &mut [u8]) -> bool {
    if buf.len() < LEN_CLK_GET_INFO_V2 {
        return false;
    }
    wr32(buf, 0x00, 0);
    wr32(buf, 0x04, 2);
    wr32(buf, 8 + 4, CLK_DOMAIN_GPCCLK);
    wr32(buf, 8 + 48 + 4, CLK_DOMAIN_MCLK);
    true
}

/// Decodes `(gpc_mhz, mem_mhz)` from a `0x2080_9004` reply (`None` if domain absent/zero).
pub fn decode_clk_get_info_v2(buf: &[u8]) -> (Option<u32>, Option<u32>) {
    let Some(count) = rd32(buf, 0x04) else {
        return (None, None);
    };
    let count = (count as usize).min(32);
    let mut gpc = None;
    let mut mem = None;
    for i in 0..count {
        let base = 8 + i * 48;
        if base + 12 > buf.len() {
            break;
        }
        let dom = rd32(buf, base + 4).unwrap_or(0);
        let Some(mhz) = clock_mhz(rd32(buf, base + 8).unwrap_or(0)) else {
            continue;
        };
        if dom == CLK_DOMAIN_GPCCLK {
            gpc = Some(mhz);
        } else if dom == CLK_DOMAIN_MCLK {
            mem = Some(mhz);
        }
    }
    (gpc, mem)
}

/// Encodes a `0x2080_a097` (`PERF_GET_UTILIZATION_V2`) request for GR and FB utilization.
pub fn encode_perf_util_v2_req(buf: &mut [u8]) -> bool {
    if buf.len() < LEN_PERF_GET_UTILIZATION_V2 {
        return false;
    }
    wr32(buf, 0x00, 2);
    wr32(buf, 0x04, UTIL_DOMAIN_GR);
    wr32(buf, 0x14, UTIL_DOMAIN_FB);
    true
}

/// Decodes `(gpu_util_pct, mem_util_pct)` from a `0x2080_a097` reply.
///
/// Both `GP100` stock 580.178.04 and `AD106M` GSP-RM 580.178.04 return a populated
/// `samplingPeriodUs` (`+0x488`, e.g. `167_000` / `200_000`) with `bValid` (`+0x48c`) set
/// to `0`, while `nvdriver`'s native handler sets `+0x48c = 1`. Reject only when both
/// trailing words are zero (untouched request buffer).
pub fn decode_perf_util_v2(buf: &[u8]) -> (Option<u32>, Option<u32>) {
    if rd32(buf, 0x488).unwrap_or(0) == 0 && rd32(buf, 0x48c).unwrap_or(0) == 0 {
        return (None, None);
    }
    let Some(n) = rd32(buf, 0x00) else {
        return (None, None);
    };
    let n = (n as usize).min(32);
    let mut gpu = None;
    let mut mem = None;
    for i in 0..n {
        let base = 4 + i * 16;
        if base + 8 > buf.len() {
            break;
        }
        let dom = rd32(buf, base).unwrap_or(0);
        let pct = rd32(buf, base + 4).unwrap_or(0).min(100);
        if dom == UTIL_DOMAIN_GR {
            gpu = Some(pct);
        } else if dom == UTIL_DOMAIN_FB {
            mem = Some(pct);
        }
    }
    (gpu, mem)
}

/// Decodes current P-state index (`0..=15`) from a `0x2080_2068` bitmask reply.
pub fn decode_current_pstate(buf: &[u8]) -> Option<u32> {
    pstate_index(rd32(buf, 0x00)?)
}

/// The largest polled RUSD section [`sample_from_rusd`] reads (`RUSD_CLK_PUBLIC_DOMAIN_INFOS`, 40 bytes in
/// 615.71.09 and 620.85.02); a profile with a larger one leaves that section out.
const RUSD_SECTION_MAX: usize = 64;

/// The RUSD sections [`sample_from_rusd`] reads, in [`RusdFreshness`] order: temperature, instantaneous power,
/// power limit, clocks, P-state.
const RUSD_SECTIONS: usize = 5;

/// How recently each section [`sample_from_rusd`] reads last changed. A section GSP-RM stopped updating keeps a valid
/// timestamp, so validity alone would serve its last values indefinitely: a section's fields are served only while
/// its `lastModifiedTimestamp` (or sequence number) has changed within the allowed age. A change is dated at the read
/// before the one that saw it, the earliest time it can have happened, so its age is never understated: after a read
/// gap longer than the allowed age a change is not served until the next one, while sections read more often than
/// that stay served. The first value seen after [`RusdFreshness::new`] (a GPU's RUSD buffer just linked, or linked
/// again) is a baseline of unknown age and is not served until it changes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RusdFreshness {
    seq: [Option<u64>; RUSD_SECTIONS],
    changed_ns: [Option<u64>; RUSD_SECTIONS],
    read_ns: [u64; RUSD_SECTIONS],
}

impl RusdFreshness {
    pub const fn new() -> Self {
        Self {
            seq: [None; RUSD_SECTIONS],
            changed_ns: [None; RUSD_SECTIONS],
            read_ns: [0; RUSD_SECTIONS],
        }
    }

    /// Records section `i`'s valid timestamp `seq` read at `now_ns`; the age of its last change when that is at most
    /// `max_age_ns`, counting the change from the previous read of the section.
    fn fresh(&mut self, i: usize, seq: u64, now_ns: u64, max_age_ns: u64) -> Option<u64> {
        match self.seq[i] {
            Some(last) if last == seq => {}
            Some(_) => {
                self.seq[i] = Some(seq);
                self.changed_ns[i] = Some(self.read_ns[i]);
            }
            None => self.seq[i] = Some(seq),
        }
        self.read_ns[i] = now_ns;
        self.changed_ns[i]
            .map(|t| now_ns.saturating_sub(t))
            .filter(|&age| age <= max_age_ns)
    }
}

/// When a section's fields are read: the freshness state, the section's index in it, the time of the read, the
/// allowed age of the section's last change, and the measurement time of the oldest section served so far.
struct RusdClock<'a> {
    fresh: &'a mut RusdFreshness,
    now_ns: u64,
    max_age_ns: u64,
    earliest_ns: Option<u64>,
}

impl RusdClock<'_> {
    /// A section measured at `measured` supplied a valid value: the sample is dated by its oldest such section. A
    /// section whose values all fail their plausibility check dates nothing.
    fn served(&mut self, measured: u64) {
        self.earliest_ns = Some(self.earliest_ns.map_or(measured, |e| e.min(measured)));
    }
}

/// Reads the RUSD section `(offset, bytes)` into `buf` and returns the u32 fields at the absolute buffer offsets
/// `at` (`None` for a field outside the section, or every field when the read fails or the section is not fresh,
/// [`RusdFreshness`]) and the time the section was measured, which [`RusdClock::served`] takes once a field passed.
fn rusd_fields<const N: usize>(
    read_section: &mut impl FnMut(u64, &mut [u8]) -> bool,
    buf: &mut [u8; RUSD_SECTION_MAX],
    clock: &mut RusdClock<'_>,
    index: usize,
    section: u32,
    bytes: u32,
    at: [u32; N],
) -> ([Option<u32>; N], u64) {
    let mut out = [None; N];
    let Some(len) = usize::try_from(bytes)
        .ok()
        .filter(|n| (8..=RUSD_SECTION_MAX).contains(n))
    else {
        return (out, 0);
    };
    let data = &mut buf[..len];
    if !read_section(u64::from(section), data) {
        return (out, 0);
    }
    let seq = crate::le::idx::u64(data, 0);
    let Some(age) = clock
        .fresh
        .fresh(index, seq, clock.now_ns, clock.max_age_ns)
    else {
        return (out, 0);
    };
    for (slot, off) in out.iter_mut().zip(at) {
        *slot = off
            .checked_sub(section)
            .and_then(|rel| usize::try_from(rel).ok())
            .and_then(|rel| crate::le::get::u32(data, rel));
    }
    // `fresh` never returns an age above `now_ns`
    (out, clock.now_ns.saturating_sub(age))
}

/// The hwmon sample of a GPU run by a GMCAPI-release GSP-RM, from its RM User Shared Data buffer, whose polled
/// sections GSP-RM writes (`cl00de.h`; the layout is the active driver profile's `rusd.telemetry`): the GPU
/// temperature (`temperatures[GPU]`, `NvTemp`), the instantaneous GPU power (`instPowerUsage.instGpuPower`, mW), the
/// enforced power limit (`powerLimitGpu.enforcedmW`), the graphics and memory clocks (`clkPublicDomainInfos`,
/// `actualClkKHz`, both from one read of the section) and the current P-state (`perfCurrentPstate`, the
/// `NV2080_CTRL_CMD_PERF_GET_CURRENT_PSTATE` value). The stock 615 kernel-side RM reads the temperature section the
/// same way (`subdevice_ctrl_gpu_kernel.c`, `THERMAL_SYSTEM_EXECUTE_V2`). A section without data (not polled yet)
/// leaves its fields invalid, and so does a section that has not changed within `max_age_ns` of `now_ns`
/// ([`RusdFreshness`]); the plausibility filters are the 580 decoders'. The power limit is measured like the other
/// fields ([`VALID_LIMITS_LIVE`]). The sample carries the measurement time of the oldest section it serves a valid
/// value from (a section whose values fail their plausibility check dates nothing) and that
/// time plus `max_age_ns` as its deadline, on the clock of `now_ns` ([`VALID_SOURCE_AGE`]), so the adapter serves no
/// value past the source's deadline whenever it copied it.
///
/// Not read: the utilisation (`perfDevUtil.gpuPercentBusy` / `memoryPercentBusy`: GSP-RM writes them and their unit
/// is not stated in the open sources), the voltage and the temperature limits (no RUSD section).
pub fn sample_from_rusd(
    access: &mut impl crate::rmapi::rusd::SectionAccess,
    fresh: &mut RusdFreshness,
    now_ns: u64,
    max_age_ns: u64,
) -> HwmonSample {
    let t = &crate::profile::current().rusd.telemetry;
    let rd = &mut |off: u64, out: &mut [u8]| crate::rmapi::rusd::read_section(access, off, out);
    let mut buf = [0u8; RUSD_SECTION_MAX];
    let clock = &mut RusdClock {
        fresh,
        now_ns,
        max_age_ns,
        earliest_ns: None,
    };
    let mut s = HwmonSample {
        valid_mask: VALID_LIMITS_LIVE,
        ..HwmonSample::default()
    };
    let ([temp], at) = rusd_fields(
        rd,
        &mut buf,
        clock,
        0,
        t.temp_gpu,
        t.temp_gpu_bytes,
        [t.temp_gpu_value],
    );
    if let Some(mc) = temp.and_then(|raw| temp_millic(raw as i32)) {
        s.temp_mc = mc;
        s.valid_mask |= VALID_TEMP;
        clock.served(at);
    }
    let ([power], at) = rusd_fields(
        rd,
        &mut buf,
        clock,
        1,
        t.inst_power,
        t.inst_power_bytes,
        [t.inst_power_gpu_mw],
    );
    if let Some(uw) = power.and_then(power_uw) {
        s.power_uw = uw;
        s.valid_mask |= VALID_POWER;
        clock.served(at);
    }
    let ([cap], at) = rusd_fields(
        rd,
        &mut buf,
        clock,
        2,
        t.power_limit,
        t.power_limit_bytes,
        [t.power_limit_enforced_mw],
    );
    if let Some(uw) = cap.and_then(power_cap_uw) {
        s.power_cap_uw = uw;
        s.valid_mask |= VALID_POWER_CAP;
        clock.served(at);
    }
    let ([gpc, mem], at) = rusd_fields(
        rd,
        &mut buf,
        clock,
        3,
        t.clk,
        t.clk_bytes,
        [t.clk_graphics_khz, t.clk_memory_khz],
    );
    if let Some(m) = gpc.and_then(clock_mhz) {
        s.gpc_mhz = m;
        s.valid_mask |= VALID_GPC_CLK;
        clock.served(at);
    }
    if let Some(m) = mem.and_then(clock_mhz) {
        s.mem_mhz = m;
        s.valid_mask |= VALID_MEM_CLK;
        clock.served(at);
    }
    let ([pstate], at) = rusd_fields(
        rd,
        &mut buf,
        clock,
        4,
        t.pstate,
        t.pstate_bytes,
        [t.pstate_current],
    );
    if let Some(ps) = pstate.and_then(pstate_index) {
        s.pstate = ps;
        s.valid_mask |= VALID_PSTATE;
        clock.served(at);
    }
    if let Some(measured) = clock.earliest_ns {
        s.set_source_age(measured, max_age_ns);
    }
    s
}

/// Static voltage discovery. The lowest rail may itself be labelled LOGIC,
/// so its index alone cannot distinguish a confirmed selection from a fallback.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VoltRailMap {
    pub mask: u32,
    pub primary: u8,
    pub is_logic: bool,
}

impl VoltRailMap {
    /// Prefer the first selected LOGIC `voltDomain` in a `0x2080_b201` reply.
    /// Otherwise use the lowest set bit in `railMask`.
    pub fn from_info(buf: &[u8]) -> Option<Self> {
        if buf.len() < LEN_VOLT_RAILS_GET_INFO {
            return None;
        }
        let mask = rd32(buf, 0x04)?;
        if mask == 0 {
            return None;
        }
        let logic = (0..32u8).find(|&idx| {
            super::gv100_pmu_tables::e32_contains(mask, idx)
                && buf[VOLT_RAIL_INFO_BASE
                    + usize::from(idx) * VOLT_RAIL_INFO_STRIDE
                    + VOLT_RAIL_INFO_DOMAIN_OFF]
                    == VOLT_RAIL_DOMAIN_LOGIC
        });
        Some(Self {
            mask,
            primary: logic.unwrap_or_else(|| mask.trailing_zeros() as u8),
            is_logic: logic.is_some(),
        })
    }
}

/// Extracts `(rail_mask, primary_rail_idx)` from one `VOLT_RAILS_GET_INFO` reply.
pub fn parse_volt_rails_info(buf: &[u8]) -> Option<(u32, u8)> {
    VoltRailMap::from_info(buf).map(|rails| (rails.mask, rails.primary))
}

/// Encodes a `0x2080_b202` (`VOLT_RAILS_GET_STATUS`) request for `rail_mask`.
pub fn encode_volt_rails_status_req(buf: &mut [u8], rail_mask: u32) -> bool {
    if buf.len() < LEN_VOLT_RAILS_GET_STATUS || rail_mask == 0 {
        return false;
    }
    wr32(buf, 0x00, 0xff);
    wr32(buf, 0x04, rail_mask);
    true
}

/// Decodes GPU core voltage in millivolts from a `0x2080_b202` reply.
pub fn decode_volt_rails_status_mv(buf: &[u8], rail_idx: Option<u8>) -> Option<u32> {
    if buf.len() < LEN_VOLT_RAILS_GET_STATUS {
        return None;
    }
    let idx = selected_status_slot(buf, rail_idx)?;
    let uv = rd32(buf, 0x24 + idx * 0x64)?;
    if (100_000..=2_500_000).contains(&uv) {
        Some(uv / 1000)
    } else {
        None
    }
}

/// Zero-extra-RPC reply sniffer: extracts any hwmon telemetry from a successful GSP-RM
/// `RM_CONTROL` reply already issued by an NVML/CUDA client.
///
/// For `CMD_THERMAL_CHANNEL_GET_STATUS` (`0x2080_853b`), only mirrors temperature when
/// `primary_therm_ch` is known (`Some(ch)`) and present in the reply's channel mask so
/// non-GPU thermal channels (e.g. VRAM/memory channel 28) never overwrite `temp1_input`.
#[inline(never)]
pub fn mirror_control_reply(
    cmd: u32,
    params: &[u8],
    primary_therm_ch: Option<u8>,
    out: &mut HwmonSample,
) -> bool {
    mirror_control_reply_with_volt(cmd, params, primary_therm_ch, None, out)
}

/// Variant of [`mirror_control_reply`] that also mirrors `0x2080_b202` (`VOLT_RAILS_GET_STATUS`)
/// using the discovered primary logic voltage rail index.
#[inline(never)]
pub fn mirror_control_reply_with_volt(
    cmd: u32,
    params: &[u8],
    primary_therm_ch: Option<u8>,
    primary_volt_rail: Option<u8>,
    out: &mut HwmonSample,
) -> bool {
    mirror_control_reply_with_channels(
        cmd,
        params,
        ThermalChannelMap {
            gpu_edge: primary_therm_ch,
            gpu_hotspot: None,
            vram_junc: None,
        },
        primary_volt_rail,
        out,
    )
}

/// Full zero-extra-RPC reply sniffer mirroring GPU edge, hotspot, and VRAM junction temperatures
/// alongside power, clocks, utilization, P-state, and core logic voltage.
#[inline(never)]
pub fn mirror_control_reply_with_channels(
    cmd: u32,
    params: &[u8],
    therm_map: ThermalChannelMap,
    primary_volt_rail: Option<u8>,
    out: &mut HwmonSample,
) -> bool {
    mirror_control_reply_with_rails(cmd, params, therm_map, primary_volt_rail, None, out)
}

/// Full zero-extra-RPC reply sniffer that additionally mirrors PMGR multi-rail current/voltage
/// tuples from `0x2080_a613` replies when `pwr_rails` is provided.
#[inline(never)]
pub fn mirror_control_reply_with_rails(
    cmd: u32,
    params: &[u8],
    therm_map: ThermalChannelMap,
    primary_volt_rail: Option<u8>,
    pwr_rails: Option<&super::hwmon_12vhpwr::PwrRailChannelMap>,
    out: &mut HwmonSample,
) -> bool {
    match cmd {
        CMD_THERMAL_CHANNEL_GET_STATUS => {
            if decode_thermal_channels_status(params, therm_map, out) {
                return true;
            }
        }
        CMD_PMGR_PWR_MONITOR_GET_STATUS => {
            let mut hit = false;
            if let Some(uw) = decode_pwr_monitor_status(params) {
                out.power_uw = uw;
                out.valid_mask |= VALID_POWER;
                hit = true;
            }
            if let Some(map) = pwr_rails {
                let snap = super::hwmon_12vhpwr::decode_pwr_monitor_rail_status(params, map);
                if out.apply_pin_telemetry(&snap) {
                    hit = true;
                }
            }
            return hit;
        }
        CMD_PMGR_PWR_POLICY_LIMIT_GET => {
            if let Some(uw) = decode_pwr_policy_limit(params) {
                out.power_cap_uw = uw;
                out.valid_mask |= VALID_POWER_CAP;
                return true;
            }
        }
        CMD_CLK_GET_INFO_V2 => {
            let (gpc, mem) = decode_clk_get_info_v2(params);
            let mut hit = false;
            if let Some(m) = gpc {
                out.gpc_mhz = m;
                out.valid_mask |= VALID_GPC_CLK;
                hit = true;
            }
            if let Some(m) = mem {
                out.mem_mhz = m;
                out.valid_mask |= VALID_MEM_CLK;
                hit = true;
            }
            return hit;
        }
        CMD_PERF_GET_UTILIZATION_V2 => {
            let (gpu, mem) = decode_perf_util_v2(params);
            let mut hit = false;
            if let Some(p) = gpu {
                out.gpu_util_pct = p;
                out.valid_mask |= VALID_GPU_UTIL;
                hit = true;
            }
            if let Some(p) = mem {
                out.mem_util_pct = p;
                out.valid_mask |= VALID_MEM_UTIL;
                hit = true;
            }
            return hit;
        }
        CMD_PERF_GET_CURRENT_PSTATE => {
            if let Some(ps) = decode_current_pstate(params) {
                out.pstate = ps;
                out.valid_mask |= VALID_PSTATE;
                return true;
            }
        }
        // GET_STATUS can select any subset of rails. Only GET_INFO identifies
        // which rail supplies in0_input, just as in the polling path.
        CMD_VOLT_RAILS_GET_STATUS if primary_volt_rail.is_some() => {
            if let Some(mv) = decode_volt_rails_status_mv(params, primary_volt_rail) {
                out.volt_mv = mv;
                out.valid_mask |= VALID_VOLT;
                return true;
            }
        }
        _ => {}
    }
    false
}

/// Discovery state for one static hwmon sensor metadata query (all-zero = `PROBE_PENDING`).
pub const PROBE_PENDING: u8 = 0;
pub const PROBE_READY: u8 = 1;
pub const PROBE_UNSUPPORTED: u8 = 2;

const MAX_PROBE_BACKOFF: u8 = 32;

/// Returns `true` for RM status codes indicating a control command or sub-object is permanently
/// unsupported on this GPU/VBIOS (as opposed to a transient RPC/transport/OOM/busy failure).
/// Values verified against NVIDIA 580.178.04 `common/inc/nvstatuscodes.h`.
pub const fn is_permanent_unsupported_rm_status(status: u32) -> bool {
    matches!(
        status,
        0x24 // NV_ERR_INVALID_COMMAND
        | 0x54 // NV_ERR_NOT_COMPATIBLE
        | 0x56 // NV_ERR_NOT_SUPPORTED
        | 0x57 // NV_ERR_OBJECT_NOT_FOUND
    )
}

/// Per-GPU static hwmon discovery state machine (valid all-zero).
///
/// Tracks each static query (`thermal_ch`, `temp_max`, `temp_crit`, `pwr_mon`, `pwr_policy`)
/// independently so a transient failure on one RPC never discards already-discovered sensors
/// or permanently disables discovery. Permanent unsupported responses are cached separately
/// and never retried; remaining transient failures retry with exponential backoff (1, 2, 4,
/// 8, 16, 32 polls).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct HwmonDiscovery {
    pub therm_ch_state: u8,
    /// A complete reply withdrew a previously usable map. Keep retrying an empty
    /// recheck with the shared discovery backoff.
    pub therm_ch_withdrawn: bool,
    pub temp_max_state: u8,
    pub temp_crit_state: u8,
    /// `0x2080_852a`/`0x2080_852c` fallback for chips whose `0x2080_8546` is unsupported.
    pub therm_pol_state: u8,
    pub pwr_mon_state: u8,
    pub pwr_pol_info_state: u8,
    pub pwr_pol_limit_state: u8,
    pub volt_rail_state: u8,
    pub backoff: u8,
    pub skip_remaining: u8,
}

impl HwmonDiscovery {
    pub const fn has_pending(&self) -> bool {
        self.therm_ch_state == PROBE_PENDING
            || self.temp_max_state == PROBE_PENDING
            || self.temp_crit_state == PROBE_PENDING
            || self.therm_pol_state == PROBE_PENDING
            || self.pwr_mon_state == PROBE_PENDING
            || self.pwr_pol_info_state == PROBE_PENDING
            || self.pwr_pol_limit_state == PROBE_PENDING
            || self.volt_rail_state == PROBE_PENDING
    }

    /// Returns `true` if a poll cycle should attempt still-pending static discovery queries now.
    pub fn should_probe(&mut self) -> bool {
        if !self.has_pending() {
            return false;
        }
        if self.skip_remaining > 0 {
            self.skip_remaining -= 1;
            return false;
        }
        true
    }

    /// Updates retry backoff after a discovery pass.
    pub fn finish_probe(&mut self, made_progress: bool) {
        if !self.has_pending() {
            self.backoff = 0;
            self.skip_remaining = 0;
            return;
        }
        if made_progress {
            self.backoff = 1;
            self.skip_remaining = 0;
        } else {
            let next = if self.backoff == 0 {
                1
            } else {
                self.backoff.saturating_mul(2).min(MAX_PROBE_BACKOFF)
            };
            self.backoff = next;
            self.skip_remaining = next;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use std::vec;

    #[test]
    fn thermal_info_status_and_event_limits_roundtrip() {
        let mut info = vec![0u8; LEN_THERMAL_CHANNEL_GET_INFO];
        info[0x24] = 2; // priChIdx[0] = 2
        assert_eq!(parse_thermal_channel_info(&info), Some(2));
        info[0x24] = 0xff;
        info[0x25] = 0xff;
        wr32(&mut info, 0x04, 0x10); // bit 4 fallback
        assert_eq!(parse_thermal_channel_info(&info), Some(4));

        let mut st = vec![0u8; LEN_THERMAL_CHANNEL_GET_STATUS];
        assert!(encode_thermal_channel_status_req(&mut st, 2));
        assert_eq!(rd32(&st, 0x04), Some(1 << 2));
        // 42.5 C = (42 << 8) + 128 = 0x2a80 -> 42500 mC
        wr32(&mut st, 0x28 + 2 * 0x38 + 4, 0x2a80);
        assert_eq!(decode_thermal_channel_status(&st, Some(2)), Some(42_500));
        assert_eq!(decode_thermal_channel_status(&st, None), Some(42_500));

        let mut ev = [0u8; LEN_THERMAL_EVENT_TEMP];
        assert!(encode_thermal_event_temp_req(
            &mut ev,
            THERMAL_EVENT_SLOWDOWN
        ));
        assert_eq!(ev[0], 0x0d);
        wr32(&mut ev, 0x04, 87 << 8);
        assert_eq!(decode_thermal_event_temp(&ev), Some(87_000));
    }

    #[test]
    fn thermal_status_only_reports_selected_channels() {
        // Seed every slot used by the TU102 and AD102 layouts, then vary only
        // the reply mask so unselected slots still contain plausible readings.
        let mut status = [0u8; LEN_THERMAL_CHANNEL_GET_STATUS];
        assert!(encode_thermal_channel_status_mask_req(&mut status, 0x83));
        assert_eq!(
            crate::rmapi::nvml_ctrl::thermal_channel_status(42, &mut status),
            nv_rs_abi::NvStatus::OK
        );
        for (vram_junc, memory_bit) in [(None, 0), (Some(7), VALID_TEMP_MEM)] {
            let map = ThermalChannelMap {
                gpu_edge: Some(0),
                gpu_hotspot: Some(1),
                vram_junc,
            };
            for (mask, expected) in [
                (0, 0),
                (1, VALID_TEMP),
                (2, VALID_TEMP_HOTSPOT),
                (0x80, memory_bit),
                (0x83, VALID_TEMP | VALID_TEMP_HOTSPOT | memory_bit),
            ] {
                wr32(&mut status, 4, mask);
                let mut sample = HwmonSample::default().with_pstate(8);
                let hit = mirror_control_reply_with_channels(
                    CMD_THERMAL_CHANNEL_GET_STATUS,
                    &status,
                    map,
                    None,
                    &mut sample,
                );
                assert_eq!(sample.valid_mask, VALID_PSTATE | expected, "mask {mask:#x}");
                assert_eq!(hit, expected != 0);
            }
        }
    }

    #[test]
    fn thermal_policy_limits_ad106m() {
        let mut info = vec![0u8; LEN_THERMAL_POLICY_GET_INFO];
        wr32(&mut info, 0x08, 0x3);
        info[0x13] = 1;
        assert_eq!(parse_thermal_policy_info(&info), Some((3, 1)));
        info[0x13] = 5; // not in objMask
        assert_eq!(parse_thermal_policy_info(&info), None);

        let mut req = vec![0u8; LEN_THERMAL_POLICY_GET_CONTROL];
        assert!(encode_thermal_policy_control_req(&mut req, 3));
        assert_eq!(rd32(&req, 8), Some(3));

        // AD106M: max op 87 C, T.Limit offsets -2 (slowdown) and -12 (shutdown).
        let mut rsp = vec![0u8; LEN_THERMAL_POLICY_GET_CONTROL];
        wr32(&mut rsp, 0x24 + 88, 87 << 8);
        wr32(&mut rsp, 0x18, (-12i32 * 256) as u32);
        wr32(&mut rsp, 0x1c, (-2i32 * 256) as u32);
        // Keep the same plausible bytes in slot 1 even when GET_CONTROL
        // returns only the other policy or none of the requested policies.
        for (mask, expected) in [
            (0, None),
            (1, None),
            (2, Some((89_000, 99_000))),
            (3, Some((89_000, 99_000))),
        ] {
            wr32(&mut rsp, 0x08, mask);
            assert_eq!(decode_thermal_policy_limits(&rsp, 1), expected, "{mask:#x}");
        }
        // Synthetic fractional offsets on the same layout. One S24.8 step
        // above a whole degree adds 3.90625 mC, truncated to 3 mC.
        wr32(&mut rsp, 0x08, 3);
        wr32(&mut rsp, 0x18, (-12i32 * 256 - 1) as u32);
        wr32(&mut rsp, 0x1c, 2 * 256 - 1);
        assert_eq!(
            decode_thermal_policy_limits(&rsp, 1),
            Some((85_003, 99_003))
        );
        wr32(&mut rsp, 0x1c, i32::MIN as u32);
        assert_eq!(decode_thermal_policy_limits(&rsp, 1), None);
        wr32(&mut rsp, 0x1c, 0xff00); // unset offset
        assert_eq!(decode_thermal_policy_limits(&rsp, 1), None);
        assert_eq!(decode_thermal_policy_limits(&rsp, 0), None); // max op 0
    }

    /// `power1_cap` stays read-only: hwmon only sees the a61f arbitrated output,
    /// so the decoder's plausibility window is the whole contract for the value.
    #[test]
    fn pwr_policy_limit_decode_bounds() {
        let mut cap = [0u8; LEN_PMGR_PWR_POLICY_LIMIT_GET];
        assert!(!encode_pwr_policy_limit_req(&mut cap, 32));
        assert!(!encode_pwr_policy_limit_req(&mut cap[..7], 1));
        for (mw, uw) in [
            (999, None),
            (1_000, Some(1_000_000)),
            (60_000, Some(60_000_000)),
            (2_000_000, Some(2_000_000_000)),
            (2_000_001, None),
        ] {
            wr32(&mut cap, 0x04, mw);
            assert_eq!(decode_pwr_policy_limit(&cap), uw, "{mw} mW");
        }
        assert_eq!(decode_pwr_policy_limit(&cap[..7]), None);
    }

    #[test]
    fn power_clocks_util_pstate_and_mirror_reply() {
        let mut mon_info = vec![0u8; 0x20];
        wr32(&mut mon_info, 0x08, 0x83);
        assert_eq!(parse_pwr_monitor_info(&mon_info), Some(0x83));

        let mut pol_info = vec![0xffu8; 0x58];
        assert_eq!(parse_pwr_policy_info(&pol_info), None);
        pol_info[0x47] = 2; // policyIdxMap[3] present -> semantic fallback 3
        assert_eq!(parse_pwr_policy_info(&pol_info), Some(3));
        pol_info[0x2a] = 4; // policyIdxs[2] present -> stock sends literal 8
        assert_eq!(parse_pwr_policy_info(&pol_info), Some(8));
        pol_info[0x28] = 7; // policyIdxs[0] present -> stock sends literal 1
        assert_eq!(parse_pwr_policy_info(&pol_info), Some(1));

        let mut pwr = vec![0u8; LEN_PMGR_PWR_MONITOR_GET_STATUS];
        assert!(encode_pwr_monitor_status_req(&mut pwr, 0x83));
        wr32(&mut pwr, 0x08, 45_250); // 45.25 W
        let mut sample = HwmonSample::default();
        assert!(mirror_control_reply(
            CMD_PMGR_PWR_MONITOR_GET_STATUS,
            &pwr,
            Some(2),
            &mut sample
        ));
        assert_eq!(sample.valid_mask & VALID_POWER, VALID_POWER);
        assert_eq!(sample.power_uw, 45_250_000);

        // Thermal channel mirroring must accept only the discovered primary GPU channel (2)
        // and ignore other channels such as memory channel 28 or an undiscovered channel.
        let mut mem_th = vec![0u8; LEN_THERMAL_CHANNEL_GET_STATUS];
        assert!(encode_thermal_channel_status_req(&mut mem_th, 28));
        wr32(&mut mem_th, 0x28 + 28 * 0x38 + 4, 88 << 8); // 88 C memory temp
        assert!(!mirror_control_reply(
            CMD_THERMAL_CHANNEL_GET_STATUS,
            &mem_th,
            Some(2),
            &mut sample
        ));
        assert!(!mirror_control_reply(
            CMD_THERMAL_CHANNEL_GET_STATUS,
            &mem_th,
            None,
            &mut sample
        ));
        assert_eq!(sample.valid_mask & VALID_TEMP, 0);
        let mut gpu_th = vec![0u8; LEN_THERMAL_CHANNEL_GET_STATUS];
        assert!(encode_thermal_channel_status_req(&mut gpu_th, 2));
        wr32(&mut gpu_th, 0x28 + 2 * 0x38 + 4, 54 << 8); // 54 C GPU temp
        assert!(mirror_control_reply(
            CMD_THERMAL_CHANNEL_GET_STATUS,
            &gpu_th,
            Some(2),
            &mut sample
        ));
        assert_eq!(sample.valid_mask & VALID_TEMP, VALID_TEMP);
        assert_eq!(sample.temp_mc, 54_000);

        let mut cap = [0u8; LEN_PMGR_PWR_POLICY_LIMIT_GET];
        assert!(encode_pwr_policy_limit_req(&mut cap, 0x12));
        wr32(&mut cap, 0x04, 60_000); // 60 W laptop TGP
        assert!(mirror_control_reply(
            CMD_PMGR_PWR_POLICY_LIMIT_GET,
            &cap,
            Some(2),
            &mut sample
        ));
        assert_eq!(sample.power_cap_uw, 60_000_000);

        let mut clk = vec![0u8; LEN_CLK_GET_INFO_V2];
        assert!(encode_clk_get_info_v2_req(&mut clk));
        wr32(&mut clk, 8 + 8, 1_500_000); // 1500 MHz GPC
        wr32(&mut clk, 8 + 48 + 8, 6_001_000); // 6001 MHz MCLK
        assert!(mirror_control_reply(
            CMD_CLK_GET_INFO_V2,
            &clk,
            Some(2),
            &mut sample
        ));
        assert_eq!((sample.gpc_mhz, sample.mem_mhz), (1500, 6001));

        let mut util = vec![0u8; LEN_PERF_GET_UTILIZATION_V2];
        assert!(encode_perf_util_v2_req(&mut util));
        wr32(&mut util, 0x48c, 1); // validity word non-zero
        wr32(&mut util, 8, 73);
        wr32(&mut util, 24, 41);
        assert!(mirror_control_reply(
            CMD_PERF_GET_UTILIZATION_V2,
            &util,
            Some(2),
            &mut sample
        ));
        assert_eq!((sample.gpu_util_pct, sample.mem_util_pct), (73, 41));

        // Zero validity word at 0x48c must reject echoed selectors even with 0% values.
        let mut util_invalid = vec![0u8; LEN_PERF_GET_UTILIZATION_V2];
        assert!(encode_perf_util_v2_req(&mut util_invalid));
        assert_eq!(decode_perf_util_v2(&util_invalid), (None, None));
        let mut s_invalid = HwmonSample::default();
        assert!(!mirror_control_reply(
            CMD_PERF_GET_UTILIZATION_V2,
            &util_invalid,
            Some(2),
            &mut s_invalid
        ));
        assert_eq!(s_invalid.valid_mask, 0);

        // Non-zero validity word or samplingPeriodUs with 0% utilization must report Some(0).
        wr32(&mut util_invalid, 0x48c, 1);
        assert_eq!(decode_perf_util_v2(&util_invalid), (Some(0), Some(0)));
        wr32(&mut util_invalid, 0x48c, 0);
        wr32(&mut util_invalid, 0x488, 200_000);
        wr32(&mut util_invalid, 8, 27);
        wr32(&mut util_invalid, 24, 11);
        assert_eq!(decode_perf_util_v2(&util_invalid), (Some(27), Some(11)));

        let mut ps = [0u8; LEN_PERF_GET_CURRENT_PSTATE];
        wr32(&mut ps, 0, 1 << 8); // P8
        assert!(mirror_control_reply(
            CMD_PERF_GET_CURRENT_PSTATE,
            &ps,
            Some(2),
            &mut sample
        ));
        assert_eq!(sample.pstate, 8);
        assert_ne!(sample.valid_mask & VALID_PSTATE, 0);
    }

    #[test]
    fn rejects_invalid_or_out_of_range_payloads() {
        let mut sample = HwmonSample::default();
        assert!(!mirror_control_reply(
            CMD_PMGR_PWR_MONITOR_GET_STATUS,
            &[0u8; 4],
            Some(2),
            &mut sample
        ));
        assert!(!mirror_control_reply(
            CMD_PERF_GET_CURRENT_PSTATE,
            &[0u8; 4],
            Some(2),
            &mut sample
        ));
        assert_eq!(sample.valid_mask, 0);
        let mut pwr = vec![0u8; 16];
        wr32(&mut pwr, 0x08, 0xffff_ffff); // bus-lost sentinel
        assert_eq!(decode_pwr_monitor_status(&pwr), None);

        // Raw S24.8 value that would wrap around i32 into a plausible ~32.7 C reading must be rejected.
        let overflow_raw = 1_099_520_000i32 as u32;
        let mut st = vec![0u8; LEN_THERMAL_CHANNEL_GET_STATUS];
        assert!(encode_thermal_channel_status_req(&mut st, 0));
        wr32(&mut st, 0x28 + 4, overflow_raw);
        assert_eq!(decode_thermal_channel_status(&st, Some(0)), None);
        let mut ev = [0u8; LEN_THERMAL_EVENT_TEMP];
        assert!(encode_thermal_event_temp_req(
            &mut ev,
            THERMAL_EVENT_SLOWDOWN
        ));
        wr32(&mut ev, 0x04, overflow_raw);
        assert_eq!(decode_thermal_event_temp(&ev), None);
    }

    #[test]
    fn clock_decoder_reads_slot_31_when_count_is_32() {
        let mut clk = vec![0u8; LEN_CLK_GET_INFO_V2];
        wr32(&mut clk, 0x04, 32);
        wr32(&mut clk, 8 + 4, CLK_DOMAIN_GPCCLK);
        wr32(&mut clk, 8 + 8, 1_800_000);
        let slot31 = 8 + 31 * 48;
        wr32(&mut clk, slot31 + 4, CLK_DOMAIN_MCLK);
        wr32(&mut clk, slot31 + 8, 7_000_000);
        assert_eq!(decode_clk_get_info_v2(&clk), (Some(1800), Some(7000)));
        // Counts > 32 clamp to 32 without out-of-bounds.
        wr32(&mut clk, 0x04, 99);
        assert_eq!(decode_clk_get_info_v2(&clk), (Some(1800), Some(7000)));
    }

    #[test]
    fn discovery_retries_transient_with_backoff_and_caches_permanent() {
        let mut d = HwmonDiscovery::default();
        assert!(d.has_pending());
        // Poll 1: total transient failure -> backoff becomes 1 (skip next 1 poll).
        assert!(d.should_probe());
        d.finish_probe(false);
        assert_eq!((d.backoff, d.skip_remaining), (1, 1));
        assert!(!d.should_probe()); // skipped
        assert!(d.should_probe()); // retried
                                   // Poll 2: still failing -> backoff doubles to 2.
        d.finish_probe(false);
        assert_eq!((d.backoff, d.skip_remaining), (2, 2));
        assert!(!d.should_probe());
        assert!(!d.should_probe());
        assert!(d.should_probe());
        // Poll 3: partial progress (thermal ready, temp limits unsupported; power still pending).
        d.therm_ch_state = PROBE_READY;
        d.temp_max_state = PROBE_UNSUPPORTED;
        d.temp_crit_state = PROBE_UNSUPPORTED;
        d.therm_pol_state = PROBE_UNSUPPORTED;
        d.finish_probe(true);
        assert_eq!((d.backoff, d.skip_remaining), (1, 0));
        assert!(d.has_pending());
        // Poll 4: remaining power slots resolve -> discovery completes and never runs again.
        assert!(d.should_probe());
        d.pwr_mon_state = PROBE_READY;
        d.pwr_pol_info_state = PROBE_UNSUPPORTED;
        d.pwr_pol_limit_state = PROBE_UNSUPPORTED;
        d.volt_rail_state = PROBE_READY;
        d.finish_probe(true);
        assert!(!d.has_pending());
        assert!(!d.should_probe());
        assert!(is_permanent_unsupported_rm_status(0x24)); // NV_ERR_INVALID_COMMAND
        assert!(is_permanent_unsupported_rm_status(0x54)); // NV_ERR_NOT_COMPATIBLE
        assert!(is_permanent_unsupported_rm_status(0x56)); // NV_ERR_NOT_SUPPORTED
        assert!(is_permanent_unsupported_rm_status(0x57)); // NV_ERR_OBJECT_NOT_FOUND
        assert!(!is_permanent_unsupported_rm_status(0x51)); // NV_ERR_NO_MEMORY (transient)
        assert!(!is_permanent_unsupported_rm_status(0x40)); // NV_ERR_GENERIC (transient)
    }

    #[test]
    fn from_optional_readings_masks_only_available_measurements() {
        // Clock-only poll must never fabricate temp, power, voltage, or utilization.
        let clk_only = HwmonSample::from_optional_readings(
            None,
            None,
            Some(1_800_000),
            Some(7_000_000),
            None,
            None,
        );
        assert_eq!(clk_only.valid_mask, VALID_GPC_CLK | VALID_MEM_CLK);
        assert_eq!(clk_only.gpc_mhz, 1800);
        assert_eq!(clk_only.mem_mhz, 7000);
        assert_eq!(clk_only.temp_mc, 0);
        assert_eq!(clk_only.power_uw, 0);
        assert_eq!(clk_only.volt_mv, 0);
        assert_eq!(
            clk_only.valid_mask & (VALID_TEMP | VALID_POWER | VALID_VOLT),
            0
        );

        // Zero util is valid when present; out-of-range temp/util clamp or reject safely.
        let full = HwmonSample::from_optional_readings(
            Some(62),
            Some(185_000),
            Some(2_100_000),
            None,
            Some(0),
            Some(150),
        );
        assert_eq!(
            full.valid_mask,
            VALID_TEMP | VALID_POWER | VALID_GPC_CLK | VALID_GPU_UTIL | VALID_MEM_UTIL
        );
        assert_eq!(full.temp_mc, 62_000);
        assert_eq!(full.power_uw, 185_000_000);
        assert_eq!(full.gpc_mhz, 2100);
        assert_eq!(full.gpu_util_pct, 0);
        assert_eq!(full.mem_util_pct, 100);
        assert_eq!(full.valid_mask & VALID_VOLT, 0);

        // Zero and sub-zero cold-ambient temperatures publish valid millidegrees C;
        // readings outside -40..=150 C stay masked out.
        let cold_zero = HwmonSample::from_optional_readings(Some(0), None, None, None, None, None);
        assert_eq!(cold_zero.valid_mask, VALID_TEMP);
        assert_eq!(cold_zero.temp_mc, 0);
        let cold_neg = HwmonSample::from_optional_readings(Some(-12), None, None, None, None, None);
        assert_eq!(cold_neg.valid_mask, VALID_TEMP);
        assert_eq!(cold_neg.temp_mc, -12_000);
        let too_cold = HwmonSample::from_optional_readings(Some(-41), None, None, None, None, None);
        assert_eq!(too_cold.valid_mask, 0);
        let too_hot = HwmonSample::from_optional_readings(Some(151), None, None, None, None, None);
        assert_eq!(too_hot.valid_mask, 0);
    }

    /// A RUSD buffer of the active profile's size in host memory.
    struct Rusd(std::vec::Vec<u8>);

    impl Rusd {
        fn put32(&mut self, off: u32, v: u32) {
            let o = off as usize;
            self.0[o..o + 4].copy_from_slice(&v.to_le_bytes());
        }
        fn put64(&mut self, off: u32, v: u64) {
            let o = off as usize;
            self.0[o..o + 8].copy_from_slice(&v.to_le_bytes());
        }
    }

    impl crate::rmapi::rusd::SectionAccess for Rusd {
        fn timestamp(&mut self, offset: u64) -> Result<u64, nv_rs_abi::NvStatus> {
            let o = offset as usize;
            Ok(u64::from_le_bytes(self.0[o..o + 8].try_into().unwrap()))
        }
        fn copy(&mut self, offset: u64, out: &mut [u8]) -> nv_rs_abi::NvStatus {
            let o = offset as usize;
            out.copy_from_slice(&self.0[o..o + out.len()]);
            crate::rmapi::status::OK
        }
    }

    const MS: u64 = 1_000_000;
    const MAX_AGE: u64 = 2000 * MS;

    /// Sets every section's timestamp the RUSD sample reads to `ts`.
    fn stamp_all(b: &mut Rusd, ts: u64) {
        let t = &crate::profile::current().rusd.telemetry;
        for sec in [t.temp_gpu, t.inst_power, t.power_limit, t.clk, t.pstate] {
            b.put64(sec, ts);
        }
    }

    fn filled_rusd() -> Rusd {
        let t = &crate::profile::current().rusd.telemetry;
        let mut b = Rusd(vec![0u8; crate::rmapi::rusd::shared_data_bytes() as usize]);
        b.put32(t.temp_gpu_value, 45 << 8); // NvTemp 45.0 C
        b.put32(t.inst_power_gpu_mw, 150_000);
        b.put32(t.power_limit_enforced_mw, 250_000);
        b.put32(t.clk_graphics_khz, 1_500_000);
        b.put32(t.clk_memory_khz, 9_501_000);
        b.put32(t.pstate_current, 1 << 8); // NV2080_CTRL_PERF_PSTATES_P8
        b
    }

    const ALL_RUSD: u32 =
        VALID_TEMP | VALID_POWER | VALID_POWER_CAP | VALID_GPC_CLK | VALID_MEM_CLK | VALID_PSTATE;
    /// Every section served: the fields, the live limits and the source age.
    const SERVED: u32 = ALL_RUSD | VALID_LIMITS_LIVE | VALID_SOURCE_AGE;

    #[test]
    fn rusd_sample_reads_the_polled_sections_of_the_profile() {
        let t = &crate::profile::current().rusd.telemetry;
        let mut b = filled_rusd();
        let mut fresh = RusdFreshness::new();
        // nothing polled yet: no field is valid (the limits are measured, so their absence is reported)
        assert_eq!(
            sample_from_rusd(&mut b, &mut fresh, 0, MAX_AGE).valid_mask,
            VALID_LIMITS_LIVE
        );
        // the first values seen are a baseline of unknown age
        stamp_all(&mut b, 0x100);
        assert_eq!(
            sample_from_rusd(&mut b, &mut fresh, 100 * MS, MAX_AGE).valid_mask,
            VALID_LIMITS_LIVE
        );
        // GSP-RM writes them again: served
        stamp_all(&mut b, 0x200);
        let s = sample_from_rusd(&mut b, &mut fresh, 600 * MS, MAX_AGE);
        assert_eq!(s.temp_mc, 45_000);
        assert_eq!(s.power_uw, 150_000_000);
        assert_eq!(s.power_cap_uw, 250_000_000);
        assert_eq!((s.gpc_mhz, s.mem_mhz), (1500, 9501));
        assert_eq!(s.pstate, 8);
        assert_eq!(s.valid_mask, SERVED);
        // a section still being written (an odd sequence number throughout) stays invalid
        b.put64(t.temp_gpu, crate::rmapi::rusd::SEQ_START | 1);
        assert_eq!(
            sample_from_rusd(&mut b, &mut fresh, 700 * MS, MAX_AGE).valid_mask & VALID_TEMP,
            0
        );
    }

    #[test]
    fn a_rusd_section_that_stops_changing_is_no_longer_served() {
        let mut b = filled_rusd();
        let mut fresh = RusdFreshness::new();
        stamp_all(&mut b, 0x100);
        let _ = sample_from_rusd(&mut b, &mut fresh, 0, MAX_AGE);
        stamp_all(&mut b, 0x200);
        assert_eq!(
            sample_from_rusd(&mut b, &mut fresh, 500 * MS, MAX_AGE).valid_mask,
            SERVED
        );
        // still valid but unchanged: the change is dated at the read before the one that saw it (0), so it is served
        // up to the allowed age from then, then not
        assert_eq!(
            sample_from_rusd(&mut b, &mut fresh, 2000 * MS, MAX_AGE).valid_mask,
            SERVED
        );
        assert_eq!(
            sample_from_rusd(&mut b, &mut fresh, 2001 * MS, MAX_AGE).valid_mask,
            VALID_LIMITS_LIVE
        );
        // GSP-RM writes again: dated at the previous read (2001 ms), served again
        stamp_all(&mut b, 0x300);
        assert_eq!(
            sample_from_rusd(&mut b, &mut fresh, 3000 * MS, MAX_AGE).valid_mask,
            SERVED
        );
        // a new link starts from a baseline: the unchanged values are not served
        let mut relinked = RusdFreshness::new();
        assert_eq!(
            sample_from_rusd(&mut b, &mut relinked, 3100 * MS, MAX_AGE).valid_mask,
            VALID_LIMITS_LIVE
        );
    }

    #[test]
    fn a_rusd_change_first_seen_after_a_long_read_gap_is_not_served() {
        let mut b = filled_rusd();
        let mut fresh = RusdFreshness::new();
        stamp_all(&mut b, 0x100);
        let _ = sample_from_rusd(&mut b, &mut fresh, 0, MAX_AGE);
        // the change happened at some point in the 2.5 s since the last read, possibly right after it: too old to serve
        stamp_all(&mut b, 0x200);
        assert_eq!(
            sample_from_rusd(&mut b, &mut fresh, 2500 * MS, MAX_AGE).valid_mask,
            VALID_LIMITS_LIVE
        );
        // a change seen by a read soon after is bounded by that gap and served
        stamp_all(&mut b, 0x300);
        assert_eq!(
            sample_from_rusd(&mut b, &mut fresh, 3000 * MS, MAX_AGE).valid_mask,
            SERVED
        );
    }

    #[test]
    fn a_rusd_sample_carries_the_measurement_time_of_its_oldest_section() {
        let t = &crate::profile::current().rusd.telemetry;
        let mut b = filled_rusd();
        let mut fresh = RusdFreshness::new();
        stamp_all(&mut b, 0x100);
        let _ = sample_from_rusd(&mut b, &mut fresh, 0, MAX_AGE);
        // every section changed after the read at 100 ms: dated at 100 ms, whenever the read sees it
        let _ = sample_from_rusd(&mut b, &mut fresh, 100 * MS, MAX_AGE);
        stamp_all(&mut b, 0x200);
        let s = sample_from_rusd(&mut b, &mut fresh, 500 * MS, MAX_AGE);
        assert_eq!(s.valid_mask, SERVED);
        assert_eq!((s.source_time_ms, s.source_deadline_ms), (100, 2100));
        // only the temperature changes again (dated at 500 ms): the other sections are still dated at 100 ms, the
        // oldest counts
        b.put64(t.temp_gpu, 0x300);
        let s = sample_from_rusd(&mut b, &mut fresh, 1200 * MS + 1, MAX_AGE);
        assert_eq!(s.valid_mask, SERVED);
        assert_eq!((s.source_time_ms, s.source_deadline_ms), (100, 2100));
        // nothing served: no dates either
        let mut relinked = RusdFreshness::new();
        let s = sample_from_rusd(&mut b, &mut relinked, 1300 * MS, MAX_AGE);
        assert_eq!(s.valid_mask, VALID_LIMITS_LIVE);
        assert_eq!((s.source_time_ms, s.source_deadline_ms), (0, 0));
    }

    #[test]
    fn a_rusd_section_without_a_valid_value_dates_nothing() {
        let t = &crate::profile::current().rusd.telemetry;
        let mut b = filled_rusd();
        let mut fresh = RusdFreshness::new();
        stamp_all(&mut b, 0x100);
        let _ = sample_from_rusd(&mut b, &mut fresh, 0, MAX_AGE);
        let _ = sample_from_rusd(&mut b, &mut fresh, 100 * MS, MAX_AGE);
        // the temperature changes to an implausible 0 (dated at 100 ms), later the power (dated at 500 ms)
        b.put32(t.temp_gpu_value, 0);
        b.put64(t.temp_gpu, 0x200);
        let _ = sample_from_rusd(&mut b, &mut fresh, 500 * MS, MAX_AGE);
        b.put64(t.inst_power, 0x200);
        let s = sample_from_rusd(&mut b, &mut fresh, 1200 * MS, MAX_AGE);
        // the rejected temperature neither serves nor dates the sample: the power keeps its own deadline
        assert_eq!(
            s.valid_mask,
            VALID_POWER | VALID_LIMITS_LIVE | VALID_SOURCE_AGE
        );
        assert_eq!((s.source_time_ms, s.source_deadline_ms), (500, 2500));
    }

    #[test]
    fn rusd_sections_lie_in_the_buffer_and_start_with_their_timestamp() {
        let t = &crate::profile::current().rusd.telemetry;
        let len = crate::rmapi::rusd::shared_data_bytes() as u32;
        for (sec, bytes, fields) in [
            (t.temp_gpu, t.temp_gpu_bytes, &[t.temp_gpu_value][..]),
            (t.inst_power, t.inst_power_bytes, &[t.inst_power_gpu_mw][..]),
            (
                t.power_limit,
                t.power_limit_bytes,
                &[t.power_limit_enforced_mw][..],
            ),
            (
                t.clk,
                t.clk_bytes,
                &[t.clk_graphics_khz, t.clk_memory_khz][..],
            ),
            (t.pstate, t.pstate_bytes, &[t.pstate_current][..]),
        ] {
            assert_eq!(sec % 8, 0);
            assert!(bytes as usize <= RUSD_SECTION_MAX && sec + bytes <= len);
            for &f in fields {
                assert!(f >= sec + 8 && f + 4 <= sec + bytes);
            }
        }
    }

    #[test]
    fn volt_rails_info_status_and_mirror_roundtrip() {
        let mut info = vec![0u8; LEN_VOLT_RAILS_GET_INFO];
        wr32(&mut info, 0x00, 0xff);
        wr32(&mut info, 0x04, 0b11);
        let mut st = vec![0u8; LEN_VOLT_RAILS_GET_STATUS];
        assert!(encode_volt_rails_status_req(&mut st, 0b11));
        wr32(&mut st, 0x24, 700_000);
        wr32(&mut st, 0x24 + 0x64, 670_000);

        // Before GET_INFO, the first selected rail is readable but its domain is unknown.
        assert_eq!(decode_volt_rails_status_mv(&st, None), Some(700));
        let before = HwmonSample::default().with_pstate(8);
        let mut sample = before;
        assert!(!mirror_control_reply_with_volt(
            CMD_VOLT_RAILS_GET_STATUS,
            &st,
            Some(0),
            None,
            &mut sample,
        ));
        assert_eq!(sample, before);

        // GET_INFO prefers the logic rail, falling back to its lowest rail if unlabelled.
        for (domain, expected_idx, mv) in [(VOLT_RAIL_DOMAIN_LOGIC, 1, 670), (0, 0, 700)] {
            info[VOLT_RAIL_INFO_BASE + VOLT_RAIL_INFO_STRIDE + VOLT_RAIL_INFO_DOMAIN_OFF] = domain;
            let (mask, primary) = parse_volt_rails_info(&info).unwrap();
            assert_eq!((mask, primary), (0b11, expected_idx));
            assert_eq!(decode_volt_rails_status_mv(&st, Some(primary)), Some(mv));
            assert!(mirror_control_reply_with_volt(
                CMD_VOLT_RAILS_GET_STATUS,
                &st,
                Some(0),
                Some(primary),
                &mut sample,
            ));
            assert_eq!(sample, before.with_volt_uv(mv * 1000));
        }

        // Out-of-range / zero voltage is rejected safely.
        wr32(&mut st, 0x24 + 0x64, 0);
        assert_eq!(decode_volt_rails_status_mv(&st, Some(1)), None);
        wr32(&mut st, 0x24 + 0x64, 5_000_000);
        assert_eq!(decode_volt_rails_status_mv(&st, Some(1)), None);
    }

    #[test]
    fn volt_status_requires_selected_rail() {
        // A plausible value can remain in a slot omitted from this reply.
        let mut status = [0u8; LEN_VOLT_RAILS_GET_STATUS];
        assert!(encode_volt_rails_status_req(&mut status, 1 << 31));
        wr32(&mut status, 0x24, 700_000);
        wr32(&mut status, 0x24 + 31 * 0x64, 825_000);
        assert_eq!(decode_volt_rails_status_mv(&status, Some(31)), Some(825));
        assert_eq!(decode_volt_rails_status_mv(&status, None), Some(825));
        assert_eq!(decode_volt_rails_status_mv(&status, Some(32)), None);

        let before = HwmonSample::default().with_pstate(8);
        for (mask, fallback) in [(1, Some(700)), (0, None)] {
            wr32(&mut status, 4, mask);
            assert_eq!(decode_volt_rails_status_mv(&status, None), fallback);
            let mut sample = before;
            assert!(!mirror_control_reply_with_volt(
                CMD_VOLT_RAILS_GET_STATUS,
                &status,
                None,
                Some(31),
                &mut sample,
            ));
            assert_eq!(sample, before);
        }
    }

    #[test]
    fn with_volt_uv_and_with_pstate_validate_and_mask_channels() {
        let base = HwmonSample::from_optional_readings(
            Some(54),
            Some(120_000),
            Some(1_835_000),
            Some(4_104_000),
            Some(42),
            Some(17),
        );
        // Sub-millivolt readings and out-of-range pstate indices stay masked out.
        let rejected = base.with_volt_uv(999).with_pstate(16);
        assert_eq!(rejected.valid_mask & (VALID_VOLT | VALID_PSTATE), 0);
        assert_eq!(rejected.volt_mv, 0);
        assert_eq!(rejected.pstate, 0);

        // Valid microvolts and P0/P8/P15 set their masks and converted values.
        let p0 = base.with_volt_uv(1_050_000).with_pstate(0);
        assert_eq!(
            p0.valid_mask,
            VALID_TEMP
                | VALID_POWER
                | VALID_VOLT
                | VALID_GPC_CLK
                | VALID_MEM_CLK
                | VALID_GPU_UTIL
                | VALID_MEM_UTIL
                | VALID_PSTATE
        );
        assert_eq!(p0.volt_mv, 1050);
        assert_eq!(p0.pstate, 0);

        let p8 = HwmonSample::default().with_volt_uv(u32::MAX).with_pstate(8);
        assert_eq!(p8.valid_mask, VALID_VOLT | VALID_PSTATE);
        assert_eq!(p8.volt_mv, u32::MAX / 1000);
        assert_eq!(p8.pstate, 8);

        let p15 = HwmonSample::default().with_pstate(15);
        assert_eq!(p15.valid_mask, VALID_PSTATE);
        assert_eq!(p15.pstate, 15);
    }

    #[test]
    fn thermal_edge_fallback_never_relabels_memory_or_board_sensors() {
        use crate::rmapi::nvml_ctrl::{thermal_channel_info_with_tables, VbiosThermalChannel};

        let mut channels = VbiosThermalChannel::EMPTY;
        channels.channel_mask = 1 << 9;
        channels.pri_ch_idx[3] = 9;
        channels.entries[9].ch_type = 1;
        channels.entries[9].rel_loc = THERM_CH_TYPE_MEMORY;
        let mut info = [0u8; LEN_THERMAL_CHANNEL_GET_INFO];
        assert_eq!(
            thermal_channel_info_with_tables(Some(&channels), None, None, &mut info),
            nv_rs_abi::NvStatus::OK
        );
        let mut status = [0u8; LEN_THERMAL_CHANNEL_GET_STATUS];
        assert!(encode_thermal_channel_status_req(&mut status, 9));
        wr32(&mut status, 0x28 + 9 * 0x38 + 4, 86 << 8);

        // Identify memory from the primary index alone, then from its descriptor alone.
        for primary_only in [true, false] {
            let map = if primary_only {
                parse_thermal_channels(&info[..0x28])
            } else {
                info[0x27] = 0xff;
                parse_thermal_channels(&info)
            };
            assert_eq!(map.gpu_edge, None);
            assert_eq!(map.vram_junc, Some(9));
            assert_eq!(map.poll_mask(), 1 << 9);
            let mut sample = HwmonSample::default();
            assert!(mirror_control_reply_with_channels(
                CMD_THERMAL_CHANNEL_GET_STATUS,
                &status,
                map,
                None,
                &mut sample,
            ));
            assert_eq!(sample.valid_mask, VALID_TEMP_MEM);
            assert_eq!(sample.temp_mem_mc, 86_000);
        }

        // An explicitly identified board channel cannot be the GPU fallback either.
        info[0x26] = 2;
        wr32(&mut info, 4, 1 << 2);
        assert!(parse_thermal_channels(&info).is_empty());
        // Keep the mask-only fallback for a different, unlabelled channel.
        wr32(&mut info, 4, (1 << 2) | (1 << 4));
        assert_eq!(parse_thermal_channel_info(&info), Some(4));
    }

    #[test]
    fn thermal_edge_uses_average_descriptor_before_primary_max() {
        use crate::rmapi::nvml_ctrl::{thermal_channel_info_with_tables, VbiosThermalChannel};

        // Synthetic TU102 and AD102 layouts. Only the average primary is
        // missing on rediscovery. The labelled channel is still advertised.
        for memory in [None, Some(7)] {
            let expected = ThermalChannelMap {
                gpu_edge: Some(0),
                gpu_hotspot: Some(1),
                vram_junc: memory,
            };
            let mut channels = VbiosThermalChannel::EMPTY;
            channels.channel_mask = expected.poll_mask();
            channels.pri_ch_idx = [0, 1, 0xff, memory.unwrap_or(0xff), 0xff];
            for (idx, kind) in [
                (0, THERM_CH_TYPE_GPU_AVG),
                (1, THERM_CH_TYPE_GPU_MAX),
                (7, THERM_CH_TYPE_MEMORY),
            ] {
                channels.entries[idx].ch_type = 1;
                channels.entries[idx].rel_loc = kind;
            }
            let mut info = [0u8; LEN_THERMAL_CHANNEL_GET_INFO];
            assert_eq!(
                thermal_channel_info_with_tables(Some(&channels), None, None, &mut info),
                nv_rs_abi::NvStatus::OK
            );
            assert_eq!(parse_thermal_channels(&info), expected);
            info[0x24] = 0xff;
            assert_eq!(parse_thermal_channels(&info), expected);
            let target = THERM_INFO_CHANNELS_OFF + 2;
            assert_eq!(parse_thermal_channel_info(&info[..target]), Some(1));

            // A conflicting primary board assignment excludes a stale AVG descriptor.
            info[0x26] = 0;
            assert_eq!(parse_thermal_channel_info(&info), Some(1));
            info[0x26] = 0xff;

            // Without a selected average, the maximum remains the sole GPU reading.
            wr32(&mut info, 4, channels.channel_mask & !1);
            let map = parse_thermal_channels(&info);
            assert_eq!(map.gpu_edge, Some(1));
            assert_eq!(map.gpu_hotspot, None);
            assert_eq!(map.vram_junc, memory);

            // Skip a remote average and keep scanning for a local one.
            info[target] = 1;
            wr32(&mut info, 4, channels.channel_mask);
            assert_eq!(parse_thermal_channels(&info), map);
            let local = THERM_INFO_CHANNELS_OFF + 2 * THERM_INFO_CHANNEL_STRIDE;
            info[local] = 1;
            info[local + 1] = THERM_CH_TYPE_GPU_AVG;
            wr32(&mut info, 4, channels.channel_mask | (1 << 2));
            let local_map = parse_thermal_channels(&info);
            assert_eq!(local_map.gpu_edge, Some(2));
            assert_eq!(local_map.gpu_hotspot, Some(1));
        }
    }

    #[test]
    fn thermal_descriptors_skip_primary_channels() {
        // Synthetic GET_INFO with a stale descriptor on a board or supply sensor.
        for primary in [0x26, 0x28] {
            for kind in [
                THERM_CH_TYPE_GPU_AVG,
                THERM_CH_TYPE_GPU_MAX,
                THERM_CH_TYPE_MEMORY,
            ] {
                let mut info = [0u8; LEN_THERMAL_CHANNEL_GET_INFO];
                info[0x24..=0x28].fill(0xff);
                info[primary] = 2;
                for ch in [2, 7] {
                    let off = THERM_INFO_CHANNELS_OFF + ch * THERM_INFO_CHANNEL_STRIDE;
                    info[off] = 1;
                    info[off + 1] = kind;
                }
                wr32(&mut info, 4, 1 << 2);
                assert!(parse_thermal_channels(&info).is_empty());

                // Keep searching past the reserved slot for a selected descriptor.
                wr32(&mut info, 4, (1 << 2) | (1 << 7));
                assert_eq!(parse_thermal_channels(&info).poll_mask(), 1 << 7);
            }
        }
    }

    #[test]
    fn thermal_edge_prefers_gpu_max_over_a_lower_unlabelled_channel() {
        let mut info = [0u8; LEN_THERMAL_CHANNEL_GET_INFO];
        info[0x24..=0x28].fill(0xff);
        wr32(&mut info, 4, (1 << 2) | (1 << 4));
        let off = THERM_INFO_CHANNELS_OFF + 4 * THERM_INFO_CHANNEL_STRIDE;
        info[off] = 1;
        info[off + 1] = THERM_CH_TYPE_GPU_MAX;
        let map = parse_thermal_channels(&info);
        assert_eq!(map.gpu_edge, Some(4));
        assert_eq!(map.gpu_hotspot, None);
        assert_eq!(map.poll_mask(), 1 << 4);
    }

    #[test]
    fn thermal_edge_skips_the_fifth_primary_when_present() {
        use crate::rmapi::nvml_ctrl::{thermal_channel_info_with_tables, VbiosThermalChannel};

        let mut channels = VbiosThermalChannel::EMPTY;
        channels.channel_mask = 1 << 2;
        channels.pri_ch_idx[4] = 2;
        let mut info = [0u8; LEN_THERMAL_CHANNEL_GET_INFO];
        assert_eq!(
            thermal_channel_info_with_tables(Some(&channels), None, None, &mut info),
            nv_rs_abi::NvStatus::OK
        );
        // Without the fifth index the existing short-header fallback still applies.
        assert_eq!(parse_thermal_channel_info(&info[..0x28]), Some(2));
        assert!(parse_thermal_channels(&info[..0x29]).is_empty());
        wr32(&mut info, 4, (1 << 2) | (1 << 4));
        assert_eq!(parse_thermal_channel_info(&info[..0x29]), Some(4));
    }

    #[test]
    fn thermal_channels_parse_edge_hotspot_and_vram_from_853a_and_decode_single_853b() {
        // Real stock GV100 0x2080_853a layout (channels 0=GPU_AVG, 1=GPU_MAX, 28=MEMORY).
        let mut gv100_info = [0u8; LEN_THERMAL_CHANNEL_GET_INFO];
        assert_eq!(
            crate::rmapi::nvml_ctrl::thermal_channel_info(&mut gv100_info),
            nv_rs_abi::NvStatus::OK
        );
        let map = parse_thermal_channels(&gv100_info);
        assert_eq!(
            map,
            ThermalChannelMap {
                gpu_edge: Some(0),
                gpu_hotspot: Some(1),
                vram_junc: Some(28),
            }
        );
        assert_eq!(map.poll_mask(), (1 << 0) | (1 << 1) | (1 << 28));

        // GP100 has GPU_AVG=0, GPU_MAX=1, no memory channel.
        let mut gp100_info = [0u8; LEN_THERMAL_CHANNEL_GET_INFO];
        assert_eq!(
            crate::rmapi::nvml_ctrl::thermal_channel_info_gp100(None, &mut gp100_info),
            nv_rs_abi::NvStatus::OK
        );
        let gp_map = parse_thermal_channels(&gp100_info);
        assert_eq!(
            gp_map,
            ThermalChannelMap {
                gpu_edge: Some(0),
                gpu_hotspot: Some(1),
                vram_junc: None,
            }
        );

        // Single-sensor card where pri_gpu_avg == pri_gpu_max must not duplicate hotspot.
        let mut single = [0xffu8; 0x30];
        wr32(&mut single, 0x04, 1 << 2);
        single[0x24] = 2;
        single[0x25] = 2;
        assert_eq!(
            parse_thermal_channels(&single),
            ThermalChannelMap {
                gpu_edge: Some(2),
                gpu_hotspot: None,
                vram_junc: None,
            }
        );

        // Table fallback when priChIdx[MEMORY] is 0xff but per-channel descriptor lists MEMORY.
        let mut fallback = [0u8; LEN_THERMAL_CHANNEL_GET_INFO];
        wr32(&mut fallback, 0x04, (1 << 0) | (1 << 4) | (1 << 9));
        fallback[0x24] = 0;
        fallback[0x25] = 0xff;
        fallback[0x27] = 0xff;
        fallback[0x30 + 4 * 0x2c] = 1;
        fallback[0x30 + 4 * 0x2c + 1] = THERM_CH_TYPE_GPU_MAX;
        fallback[0x30 + 9 * 0x2c] = 1;
        fallback[0x30 + 9 * 0x2c + 1] = THERM_CH_TYPE_MEMORY;
        let fb_map = parse_thermal_channels(&fallback);
        assert_eq!(
            fb_map,
            ThermalChannelMap {
                gpu_edge: Some(0),
                gpu_hotspot: Some(4),
                vram_junc: Some(9),
            }
        );

        // A stale MAX descriptor cannot displace an explicit memory primary.
        fallback[0x27] = 4;
        let reserved = parse_thermal_channels(&fallback);
        assert_eq!(reserved.gpu_hotspot, None);
        assert_eq!(reserved.vram_junc, Some(4));

        // Encode all three channels in one 0x2080_853b request and decode + mirror the reply.
        let mut req = [0u8; LEN_THERMAL_CHANNEL_GET_STATUS];
        assert!(encode_thermal_channel_status_mask_req(
            &mut req,
            map.poll_mask()
        ));
        assert_eq!(rd32(&req, 0x04), Some(map.poll_mask()));
        assert!(!encode_thermal_channel_status_mask_req(&mut req, 0));

        // Populate distinct edge (64.5 C), hotspot (79.25 C), and VRAM (86.0 C) readings.
        let slot_temp_off = |ch: usize| 0x28 + ch * 0x38 + 4;
        wr32(&mut req, slot_temp_off(0), (64u32 << 8) | 128);
        wr32(&mut req, slot_temp_off(1), (79u32 << 8) | 64);
        wr32(&mut req, slot_temp_off(28), 86u32 << 8);

        let mut sample = HwmonSample::default();
        assert!(mirror_control_reply_with_channels(
            CMD_THERMAL_CHANNEL_GET_STATUS,
            &req,
            map,
            None,
            &mut sample,
        ));
        assert_eq!(
            sample.valid_mask,
            VALID_TEMP | VALID_TEMP_HOTSPOT | VALID_TEMP_MEM
        );
        assert_eq!(sample.temp_mc, 64_500);
        assert_eq!(sample.temp_hotspot_mc, 79_250);
        assert_eq!(sample.temp_mem_mc, 86_000);

        // Out-of-range hotspot (200 C) is filtered while valid edge and VRAM still publish.
        wr32(&mut req, slot_temp_off(1), 200u32 << 8);
        let mut filtered = HwmonSample::default();
        assert!(decode_thermal_channels_status(&req, map, &mut filtered));
        assert_eq!(filtered.valid_mask, VALID_TEMP | VALID_TEMP_MEM);
        assert_eq!(filtered.temp_mc, 64_500);
        assert_eq!(filtered.temp_hotspot_mc, 0);
        assert_eq!(filtered.temp_mem_mc, 86_000);
    }
}
