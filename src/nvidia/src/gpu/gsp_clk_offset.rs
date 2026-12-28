//! GSP-RM 580 programmable clock-domain VF offset parsing and patching.
//!
//! Matches NVML's live `nvmlDeviceSetGpcClkVfOffset` / `nvmlDeviceSetMemClkVfOffset`
//! sequence observed on Ada (`AD107`) GSP-RM 580.196.07:
//! - `0x2080_9029` (`NV2080_CTRL_CMD_CLK_CLK_DOMAINS_GET_INFO`, 904 B):
//!   - `+0x00`: `objMask: u32`
//!   - `+0x04`: `progMask: u32` (bitmask of programmable domains)
//!   - `+0x08 + i * 28` (`i in 0..32`): per-domain descriptor
//!     - `+0x04`: `domain: u32` (`0x01` = GPCCLK, `0x10` = MCLK)
//!     - `+0x10`: `freq_delta_max_khz: i32`
//!     - `+0x14`: `freq_delta_min_khz: i32`
//! - `0x2080_9030` (`NV2080_CTRL_CMD_CLK_CLK_DOMAINS_GET_CONTROL`, 1544 B) /
//!   `0x2080_d031` (`NV2080_CTRL_CMD_CLK_CLK_DOMAINS_SET_CONTROL`, 1544 B):
//!   - `+0x00`: `objMask: u32`, `+0x04`: `progMask: u32`
//!   - `+0x08 + i * 48`: per-domain control record
//!     - `+0x08`: `delta_khz: i32` (signed real clock offset in kHz)

use crate::gpu::hbm_clock::{parse_bdf_clock_override_bytes, parse_bdf_signed_override_bytes};
use crate::le::{get, idx, set};
use crate::rmapi::nvml_ctrl;

pub const CMD_CLK_DOMAINS_GET_INFO: u32 = 0x2080_9029;
pub const CMD_CLK_DOMAINS_GET_CONTROL: u32 = 0x2080_9030;
pub const CMD_CLK_DOMAINS_SET_CONTROL: u32 = 0x2080_d031;
pub const CMD_PERF_LIMITS_SET_STATUS_V2: u32 = 0x2080_e0af;
pub const CMD_PERF_LOCKED_CLOCKS_RESET: u32 = 0x2080_206f;

pub const GET_INFO_BYTES: usize = 904;
pub const CONTROL_BYTES: usize = 1544;
pub const PERF_LIMITS_SET_STATUS_V2_BYTES: usize = nvml_ctrl::PERF_LIMITS_SET_STATUS_V2_SIZE;
pub const PERF_LOCKED_CLOCKS_RESET_BYTES: usize = 12;
/// `NV2080_CTRL_PERF_SET_LOCKED_CLOCKS_MODE` client ID used by NVML (`nvidia-smi -rgc`).
pub const PERF_LOCKED_CLOCKS_RESET_CLIENT_NVML: u32 = 2;

/// Minimum non-zero GPC frequency ceiling accepted for `gpc_clk_max_mhz` (MHz).
pub const MIN_GPC_CLK_MAX_MHZ: u32 = 210;
/// Maximum non-zero GPC frequency ceiling accepted for `gpc_clk_max_mhz` (MHz).
pub const MAX_GPC_CLK_MAX_MHZ: u32 = 5_000;

const HEADER_BYTES: usize = 8;
const MAX_DOMAINS: usize = 32;
const INFO_STRIDE: usize = 28;
const CTRL_STRIDE: usize = 48;

pub const CLK_DOMAIN_GPCCLK: u32 = 0x0000_0001;
pub const CLK_DOMAIN_MCLK: u32 = 0x0000_0010;
pub const CLK_DOMAIN_GPC2CLK: u32 = 0x0000_1000;

// GV100 (`CLK_DOMAIN_GPCCLK`) and Tesla Pascal P4/P40 (`CLK_DOMAIN_GPC2CLK`) expose the graphics
// and memory domains through the client VF controls with static zero offset bounds.
const PRE_GSP_DOMAIN_COUNT: usize = 2;
const PRE_GSP_PROG_MASK: u32 = (1 << PRE_GSP_DOMAIN_COUNT) - 1;
const PRE_GSP_GROUP_TYPE: u8 = 0xff;
const DOMAIN_PRESENT: u16 = 0x0101;

/// Pre-GSP client clock-domain info (`_nv057515rm`, `0x20809029`), in the 580 layout, or the 620
/// one for a block of the 620 size (`r620_translate::SIZE_620_CLK_CLIENT_DOMAINS_INFO`).
#[inline(never)]
pub(crate) fn pre_gsp_clk_domains_info(gpc_domain: u32, params: &mut [u8]) -> nv_rs_abi::NvStatus {
    use crate::rmapi::status;
    if params.len() < GET_INFO_BYTES {
        return status::INVALID_PARAM_STRUCT;
    }
    params[0] = PRE_GSP_GROUP_TYPE;
    idx::put_u32(params, 4, PRE_GSP_PROG_MASK);
    let domains = [(gpc_domain, 1u32), (CLK_DOMAIN_MCLK, 4u32)];
    for (index, (domain, clock)) in domains.into_iter().enumerate() {
        let start = HEADER_BYTES + index * INFO_STRIDE;
        idx::put_u16(params, start, DOMAIN_PRESENT);
        idx::put_u32(params, start + 4, domain);
        idx::put_u32(params, start + 8, clock);
        idx::put_u32(params, start + 16, 0);
        idx::put_u32(params, start + 20, 0);
        // There are no linked client VF points (stock divergence SD-281).
        idx::put_u16(params, start + 24, u16::MAX);
    }
    // A 620 caller's block (908 B) has its records 4 bytes further on, and the byte at +0x08 says
    // whether the offsets go through the client controls. 620 has Pascal/GV100 disabled
    // (`g_hal_archimpl.h:65` of 620.85.02), so there is no stock answer to follow: it is set
    // because this driver answers `0x2080_9030` (`pre_gsp_clk_domains_control`).
    crate::rmapi::r620_translate::clk_client_domains_info_580_to_620(params);
    crate::rmapi::r620_translate::clk_client_domains_info_set_client_path(params, true);
    status::OK
}

/// Pre-GSP client clock-domain offsets (`_nv057514rm`, `0x20809030`).
#[inline(never)]
pub(crate) fn pre_gsp_clk_domains_control(params: &mut [u8]) -> nv_rs_abi::NvStatus {
    use crate::rmapi::status;
    if params.len() < CONTROL_BYTES {
        return status::INVALID_PARAM_STRUCT;
    }
    params[0] = PRE_GSP_GROUP_TYPE;
    let mask = idx::u32(params, 4);
    if mask & !PRE_GSP_PROG_MASK != 0 {
        return status::INVALID_DATA;
    }
    for index in 0..PRE_GSP_DOMAIN_COUNT {
        if mask & (1 << index) != 0 {
            let start = HEADER_BYTES + index * CTRL_STRIDE;
            idx::put_u16(params, start, DOMAIN_PRESENT);
            idx::put_u64(params, start + 4, 0);
        }
    }
    status::OK
}

/// One programmable clock domain entry extracted from `0x2080_9029`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DomainRange {
    pub index: u8,
    pub min_khz: i32,
    pub max_khz: i32,
}

impl DomainRange {
    /// Clamps `target_khz` to the VBIOS-advertised `[min_khz, max_khz]` range.
    #[inline]
    pub fn clamp_khz(self, target_khz: i64) -> i32 {
        let lo = i64::from(self.min_khz);
        let hi = i64::from(self.max_khz);
        if lo > hi {
            return 0;
        }
        target_khz.clamp(lo, hi) as i32
    }
}

/// Discovered programmable `GPCCLK` and `MCLK` slots from `0x2080_9029`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProgDomains {
    pub prog_mask: u32,
    pub gpc: Option<DomainRange>,
    pub mclk: Option<DomainRange>,
}

/// Result of patching a `0x2080_9030` control buffer for `0x2080_d031`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AppliedOffsets {
    pub gpc_khz: i32,
    pub mclk_khz: i32,
    /// Bit 0 = GPCCLK patched, bit 1 = MCLK patched.
    pub patched_mask: u32,
}

/// Parses `0x2080_9029` (`GET_INFO`, 904 B) and returns programmable GPCCLK/MCLK ranges.
#[inline(never)]
pub fn parse_prog_domains(info: &[u8]) -> Option<ProgDomains> {
    if info.len() < GET_INFO_BYTES {
        return None;
    }
    let obj_mask = get::u32(info, 0)?;
    let prog_mask = get::u32(info, 4)? & obj_mask;
    let mut out = ProgDomains {
        prog_mask,
        gpc: None,
        mclk: None,
    };
    let mut i = 0usize;
    while i < MAX_DOMAINS {
        if (prog_mask & (1u32 << i)) != 0 {
            let base = HEADER_BYTES + i * INFO_STRIDE;
            let domain = get::u32(info, base + 0x04)?;
            let max_khz = get::u32(info, base + 0x10)? as i32;
            let min_khz = get::u32(info, base + 0x14)? as i32;
            if min_khz <= max_khz {
                let range = DomainRange {
                    index: i as u8,
                    min_khz,
                    max_khz,
                };
                if domain == CLK_DOMAIN_GPCCLK && out.gpc.is_none() {
                    out.gpc = Some(range);
                } else if domain == CLK_DOMAIN_MCLK && out.mclk.is_none() {
                    out.mclk = Some(range);
                }
            }
        }
        i += 1;
    }
    Some(out)
}

/// Prepares a `0x2080_9030` (`GET_CONTROL`, 1544 B) request buffer with the
/// `progMask` from `0x2080_9029` at offset `+0x04` (required input for GSP-RM).
#[inline(never)]
pub fn prepare_get_control(domains: &ProgDomains, control: &mut [u8]) {
    crate::le::idx::zero(control);
    set::u32(control, 4, domains.prog_mask);
}

/// Effective per-GPU GSP-RM clock tuning targets resolved from global module parameters
/// and optional per-PCI-BDF override maps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClockOverrideTargets {
    pub gpc_offset_mhz: i32,
    pub mem_offset_mhz: i32,
    pub gpc_max_mhz: u32,
}

/// Clamps a requested `gpc_clk_max_mhz` ceiling (`0` = unlocked/clear, non-zero clamped to
/// `[MIN_GPC_CLK_MAX_MHZ, MAX_GPC_CLK_MAX_MHZ]`).
#[inline]
pub const fn clamp_gpc_clk_max_mhz(raw_mhz: u32) -> u32 {
    if raw_mhz == 0 {
        0
    } else if raw_mhz < MIN_GPC_CLK_MAX_MHZ {
        MIN_GPC_CLK_MAX_MHZ
    } else if raw_mhz > MAX_GPC_CLK_MAX_MHZ {
        MAX_GPC_CLK_MAX_MHZ
    } else {
        raw_mhz
    }
}

/// Resolves per-GPU effective clock offset and ceiling targets from global defaults and
/// per-PCI-BDF override maps.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub fn resolve_clock_override_targets(
    domain: u16,
    bus: u8,
    dev: u8,
    func: u8,
    global_gpc_offset_mhz: i32,
    gpc_offset_map: &[u8],
    global_mem_offset_mhz: i32,
    mem_offset_map: &[u8],
    global_gpc_max_mhz: u32,
    gpc_max_map: &[u8],
) -> ClockOverrideTargets {
    let gpc_offset_mhz = parse_bdf_signed_override_bytes(gpc_offset_map, domain, bus, dev, func)
        .unwrap_or(global_gpc_offset_mhz);
    let mem_offset_mhz = parse_bdf_signed_override_bytes(mem_offset_map, domain, bus, dev, func)
        .unwrap_or(global_mem_offset_mhz);
    let raw_max = parse_bdf_clock_override_bytes(gpc_max_map, domain, bus, dev, func)
        .unwrap_or(global_gpc_max_mhz);
    ClockOverrideTargets {
        gpc_offset_mhz,
        mem_offset_mhz,
        gpc_max_mhz: clamp_gpc_clk_max_mhz(raw_max),
    }
}

/// Patches a `0x2080_9030` (`GET_CONTROL`, 1544 B) reply buffer in place for `0x2080_d031`.
///
/// - `gpc_offset_mhz`: core offset in MHz (`1 MHz = 1000 kHz`).
/// - `mem_offset_mhz`: effective memory offset in MHz matching NVML
///   `nvmlDeviceSetMemClkVfOffset` (`1 MHz effective = 500 kHz` real MCLK).
///
/// A zero offset leaves that domain untouched unless `force_*_zero` is set (used when
/// reverting a previously applied live offset back to `0`). Non-zero offsets are clamped to
/// the VBIOS `[min_khz, max_khz]` range discovered from `0x2080_9029`.
#[inline(never)]
pub fn patch_control_offsets_with_reset(
    domains: &ProgDomains,
    control: &mut [u8],
    gpc_offset_mhz: i32,
    mem_offset_mhz: i32,
    force_gpc_zero: bool,
    force_mem_zero: bool,
) -> AppliedOffsets {
    let mut out = AppliedOffsets::default();
    if control.len() < CONTROL_BYTES {
        return out;
    }
    let obj_mask = get::u32(control, 0).unwrap_or(0);
    let prog_mask = get::u32(control, 4).unwrap_or(0) & obj_mask;
    if gpc_offset_mhz != 0 || force_gpc_zero {
        if let Some(gpc) = domains.gpc {
            let idx = usize::from(gpc.index);
            if idx < MAX_DOMAINS && (prog_mask & (1u32 << idx)) != 0 {
                if gpc_offset_mhz == 0 {
                    // Explicit zero reset: write 0 only if firmware's reported range admits 0.
                    if gpc.min_khz <= 0 && 0 <= gpc.max_khz {
                        set::u32(control, HEADER_BYTES + idx * CTRL_STRIDE + 0x08, 0);
                        out.gpc_khz = 0;
                        out.patched_mask |= 1;
                    } else {
                        // The range refuses 0: report the offset that stays, so a refused
                        // clear does not look like an applied one to the caller.
                        out.gpc_khz = get::u32(control, HEADER_BYTES + idx * CTRL_STRIDE + 0x08)
                            .unwrap_or(0) as i32;
                    }
                } else {
                    let khz = gpc.clamp_khz(i64::from(gpc_offset_mhz).saturating_mul(1000));
                    if khz != 0 || force_gpc_zero {
                        set::u32(control, HEADER_BYTES + idx * CTRL_STRIDE + 0x08, khz as u32);
                        out.gpc_khz = khz;
                        out.patched_mask |= 1;
                    }
                }
            }
        }
    }
    if mem_offset_mhz != 0 || force_mem_zero {
        if let Some(mclk) = domains.mclk {
            let idx = usize::from(mclk.index);
            if idx < MAX_DOMAINS && (prog_mask & (1u32 << idx)) != 0 {
                if mem_offset_mhz == 0 {
                    if mclk.min_khz <= 0 && 0 <= mclk.max_khz {
                        set::u32(control, HEADER_BYTES + idx * CTRL_STRIDE + 0x08, 0);
                        out.mclk_khz = 0;
                        out.patched_mask |= 2;
                    } else {
                        // Refused clear: report the offset that stays (as for GPCCLK).
                        out.mclk_khz = get::u32(control, HEADER_BYTES + idx * CTRL_STRIDE + 0x08)
                            .unwrap_or(0) as i32;
                    }
                } else {
                    let khz = mclk.clamp_khz(i64::from(mem_offset_mhz).saturating_mul(500));
                    if khz != 0 || force_mem_zero {
                        set::u32(control, HEADER_BYTES + idx * CTRL_STRIDE + 0x08, khz as u32);
                        out.mclk_khz = khz;
                        out.patched_mask |= 2;
                    }
                }
            }
        }
    }
    out
}

/// The `(min_khz, max_khz)` bounds that kept a requested offset from being applied in full, `(0, 0)` if the clock
/// domain is not programmable; `None` if all of it was applied.
pub fn limited_by(
    range: Option<DomainRange>,
    asked_khz: i64,
    applied_khz: i32,
) -> Option<(i32, i32)> {
    if asked_khz == i64::from(applied_khz) {
        return None;
    }
    Some(range.map_or((0, 0), |r| (r.min_khz, r.max_khz)))
}

/// Patches a `0x2080_9030` (`GET_CONTROL`, 1544 B) reply buffer in place for `0x2080_d031`,
/// leaving zero-offset domains untouched.
#[inline(never)]
pub fn patch_control_offsets(
    domains: &ProgDomains,
    control: &mut [u8],
    gpc_offset_mhz: i32,
    mem_offset_mhz: i32,
) -> AppliedOffsets {
    patch_control_offsets_with_reset(
        domains,
        control,
        gpc_offset_mhz,
        mem_offset_mhz,
        false,
        false,
    )
}

/// Reads the signed `delta_khz` for `domain_idx` from a `0x2080_d031` (`SET_CONTROL`) payload
/// when `control` covers `CONTROL_BYTES` and `domain_idx` is selected by `progMask` (masked by
/// `objMask` when non-zero). Returns `None` if `domain_idx` is not targeted by this request.
#[inline(never)]
pub fn read_control_domain_delta_khz(control: &[u8], domain_idx: u8) -> Option<i32> {
    let idx = usize::from(domain_idx);
    if control.len() < CONTROL_BYTES || idx >= MAX_DOMAINS {
        return None;
    }
    let obj_mask = get::u32(control, 0)?;
    let prog_mask = get::u32(control, 4)?;
    let eff_mask = if obj_mask != 0 {
        prog_mask & obj_mask
    } else {
        prog_mask
    };
    if (eff_mask & (1u32 << idx)) == 0 {
        return None;
    }
    Some(get::u32(control, HEADER_BYTES + idx * CTRL_STRIDE + 0x08)? as i32)
}

/// External `0x2080_e0af` action targeting `PERF_LIMIT_CLIENT_LOCKED_CLOCKS_MAX` (`0x76`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExternalCeilingAction {
    /// Payload does not touch `0x76`.
    None,
    /// Payload disables `0x76` (`INPUT_TYPE_DISABLED`) or is malformed (fail-safe yield).
    Disable,
    /// Payload installs an active `0x76` ceiling (`inputType != INPUT_TYPE_DISABLED`).
    SetActive,
}

/// Classifies whether a `0x2080_e0af` (`PERF_LIMITS_SET_STATUS_V2`) payload touches
/// `PERF_LIMIT_CLIENT_LOCKED_CLOCKS_MAX` (`0x76`) and whether it disables or installs an active
/// ceiling.
#[inline(never)]
pub fn perf_limits_gpc_max_action(params: &[u8]) -> ExternalCeilingAction {
    if params.len() < 8 {
        return ExternalCeilingAction::Disable;
    }
    let num_limits = match get::u32(params, 0) {
        Some(n) => usize::try_from(n).unwrap_or(usize::MAX),
        None => return ExternalCeilingAction::Disable,
    };
    if num_limits > 256 {
        return ExternalCeilingAction::Disable;
    }
    let mut action = ExternalCeilingAction::None;
    let mut i = 0usize;
    while i < num_limits {
        let off = 8 + i * nvml_ctrl::PERF_LIMIT_ENTRY_STRIDE;
        match get::u32(params, off) {
            Some(id) if id == nvml_ctrl::PERF_LIMIT_CLIENT_LOCKED_CLOCKS_MAX => {
                action = match get::u32(params, off + 4) {
                    Some(nvml_ctrl::PERF_LIMIT_INPUT_TYPE_DISABLED) | None => {
                        ExternalCeilingAction::Disable
                    }
                    Some(_) => ExternalCeilingAction::SetActive,
                };
            }
            Some(_) => {}
            None => return ExternalCeilingAction::Disable,
        }
        i += 1;
    }
    action
}

/// Returns `true` if a `0x2080_e0af` (`PERF_LIMITS_SET_STATUS_V2`) payload includes a
/// `PERF_LIMIT_CLIENT_LOCKED_CLOCKS_MAX` (`0x76`) entry, or cannot be validated (fail-safe).
#[inline(never)]
pub fn perf_limits_mentions_gpc_max(params: &[u8]) -> bool {
    perf_limits_gpc_max_action(params) != ExternalCeilingAction::None
}

/// Returns `true` if a `0x2080_206f` (`PERF_LOCKED_CLOCKS_RESET`) payload targets the NVML
/// locked-clocks client (`client == 2`).
#[inline]
pub fn is_nvml_locked_clocks_control(params: &[u8]) -> bool {
    params.len() >= PERF_LOCKED_CLOCKS_RESET_BYTES
        && get::u32(params, 0) == Some(PERF_LOCKED_CLOCKS_RESET_CLIENT_NVML)
}

/// Encodes `0x2080_e0af` (`NV2080_CTRL_CMD_PERF_LIMITS_SET_STATUS_V2`, 80,904 B) to apply or
/// clear the `CLIENT_LOCKED_CLOCKS_MAX` (`0x76`) GPCCLK frequency ceiling.
///
/// - `max_mhz == 0`: encodes `INPUT_TYPE_DISABLED` (`0`) to clear the ceiling and returns `Some(0)`.
/// - `max_mhz > 0`: clamps to `[MIN_GPC_CLK_MAX_MHZ, MAX_GPC_CLK_MAX_MHZ]`, encodes
///   `INPUT_TYPE_FREQ` (`2`) for `CLK_DOMAIN_GPC2CLK` (`0x1`), and returns `Some(freq_khz)`.
/// - Returns `None` if `buf.len() < PERF_LIMITS_SET_STATUS_V2_BYTES`.
#[inline(never)]
pub fn encode_gpc_clk_max_ceiling(buf: &mut [u8], max_mhz: u32) -> Option<u32> {
    if buf.len() < PERF_LIMITS_SET_STATUS_V2_BYTES {
        return None;
    }
    idx::zero(&mut buf[..PERF_LIMITS_SET_STATUS_V2_BYTES]);
    set::u32(buf, 0x00, 1);
    set::u32(buf, 0x04, 0);
    // Entry 0 at +0x08 (`NV2080_CTRL_PERF_LIMIT_SET_STATUS`, stride 0x13c):
    set::u32(buf, 0x08, nvml_ctrl::PERF_LIMIT_CLIENT_LOCKED_CLOCKS_MAX);
    let clamped = clamp_gpc_clk_max_mhz(max_mhz);
    if clamped == 0 {
        set::u32(buf, 0x0c, nvml_ctrl::PERF_LIMIT_INPUT_TYPE_DISABLED);
        return Some(0);
    }
    let freq_khz = clamped.saturating_mul(1_000);
    set::u32(buf, 0x0c, nvml_ctrl::PERF_LIMIT_INPUT_TYPE_FREQ);
    set::u32(buf, 0x08 + 0x0c, freq_khz);
    set::u32(buf, 0x08 + 0x10, nvml_ctrl::CLK_DOMAIN_GPC2CLK);
    Some(freq_khz)
}

/// Encodes the 12-byte `0x2080_206f` locked-clocks reset companion (`client=2, mode=0, flags=0`)
/// matching `nvidia-smi -rgc` / `nvmlDeviceResetGpuLockedClocks`.
#[inline(never)]
pub fn encode_gpc_clk_lock_reset(buf: &mut [u8]) -> bool {
    if buf.len() < PERF_LOCKED_CLOCKS_RESET_BYTES {
        return false;
    }
    idx::zero(&mut buf[..PERF_LOCKED_CLOCKS_RESET_BYTES]);
    set::u32(buf, 0x00, PERF_LOCKED_CLOCKS_RESET_CLIENT_NVML);
    set::u32(buf, 0x04, 0);
    set::u32(buf, 0x08, 0);
    true
}

/// Classification of an external `0x2080_d031` (`SET_CONTROL`) domain delta against sysfs's
/// tracked domain state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExternalDeltaMatch {
    /// External delta matches our applied value or a recorded uncertain candidate (echo only).
    Unchanged,
    /// External delta differs from every possible sysfs state (definite external change).
    Changed,
    /// Uncertain-attempt buffer overflowed and `delta_khz` did not match the tracked subset;
    /// caller must reconcile against authoritative firmware `GET_CONTROL` state before yielding.
    Inconclusive,
}

/// Tracks sysfs clock-offset ownership and all uncertain attempted kHz values for one clock
/// domain so read-modify-write external `SET_CONTROL` calls that echo any prior sysfs candidate
/// never clear sysfs ownership (all-zero valid for `Heap::zeroed()`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClkDomainTracker {
    pub applied_mhz: i32,
    pub applied_khz: i32,
    pub uncertain: bool,
    overflow: bool,
    attempt_len: u8,
    attempts_khz: [i32; 4],
    suppressed_valid: bool,
    suppressed_target_mhz: i32,
}

impl ClkDomainTracker {
    /// True when sysfs owns this domain (nonzero confirmed offset or unsettled uncertain state).
    #[inline]
    pub const fn is_owned(&self) -> bool {
        self.applied_mhz != 0 || self.uncertain
    }

    /// True when a sysfs sync needs to write `target_mhz` to this domain (respecting per-domain
    /// target suppression latched by a confirmed external write).
    #[inline]
    pub const fn needs_sync(&self, target_mhz: i32) -> bool {
        if self.suppresses_target(target_mhz) {
            return false;
        }
        self.uncertain || target_mhz != self.applied_mhz
    }

    /// True when `target_mhz` (nonzero) matches the unchanged per-GPU effective target that was
    /// superseded by a confirmed external write on this domain.
    #[inline]
    pub const fn suppresses_target(&self, target_mhz: i32) -> bool {
        self.suppressed_valid && target_mhz != 0 && self.suppressed_target_mhz == target_mhz
    }

    /// Clears target suppression once this GPU's effective target for this domain actually changes.
    #[inline]
    pub fn clear_suppression_if_target_changed(&mut self, target_mhz: i32) {
        if self.suppressed_valid && self.suppressed_target_mhz != target_mhz {
            self.suppressed_valid = false;
        }
    }

    /// Records a confirmed `Ok(0)` sysfs write, settling all uncertain candidates.
    #[inline]
    pub fn record_confirmed(&mut self, mhz: i32, khz: i32) {
        self.applied_mhz = mhz;
        self.applied_khz = khz;
        self.uncertain = false;
        self.overflow = false;
        self.attempt_len = 0;
        self.suppressed_valid = false;
    }

    /// Records an ambiguous sysfs write (`ST_TIMEOUT` or post-publication transport error),
    /// retaining every distinct attempted kHz candidate until a confirmed reply settles it.
    #[inline]
    pub fn record_ambiguous(&mut self, attempted_khz: i32) {
        self.uncertain = true;
        if attempted_khz == self.applied_khz {
            return;
        }
        let len = self.attempt_len as usize;
        let mut i = 0usize;
        while i < len {
            if self.attempts_khz[i] == attempted_khz {
                return;
            }
            i += 1;
        }
        if len < self.attempts_khz.len() {
            self.attempts_khz[len] = attempted_khz;
            self.attempt_len = (len + 1) as u8;
        } else {
            self.overflow = true;
        }
    }

    /// Clears unsettled state without altering confirmed applied offset (e.g. clamped no-op).
    #[inline]
    pub fn clear_uncertain(&mut self) {
        self.uncertain = false;
        self.overflow = false;
        self.attempt_len = 0;
    }

    /// Handles an ambiguous external write targeting this domain: preserves sysfs ownership and
    /// candidate values so a subsequent sysfs clear-to-zero still resets the old offset if GSP-RM
    /// never executed the external request.
    #[inline]
    pub fn mark_external_ambiguous(&mut self) {
        if self.is_owned() {
            self.uncertain = true;
        }
    }

    /// Yields sysfs ownership without suppressing a target (e.g. domain absent in `GET_INFO`).
    #[inline]
    pub fn yield_ownership(&mut self) {
        self.applied_mhz = 0;
        self.applied_khz = 0;
        self.uncertain = false;
        self.overflow = false;
        self.attempt_len = 0;
    }

    /// Suppresses replaying nonzero `target_mhz` on retries or unrelated sweeps while keeping any
    /// existing ownership/clear obligation intact (used when overflow reconciliation failed).
    #[inline]
    pub fn suppress_replay_for_target(&mut self, target_mhz: i32) {
        if target_mhz != 0 {
            self.suppressed_valid = true;
            self.suppressed_target_mhz = target_mhz;
        }
    }

    /// Yields sysfs ownership after a confirmed `Ok(0)` external write changed this domain and
    /// suppresses replaying the unchanged per-GPU `target_mhz` until that domain's target changes.
    #[inline]
    pub fn yield_ownership_for_target(&mut self, target_mhz: i32) {
        self.yield_ownership();
        self.suppress_replay_for_target(target_mhz);
    }

    /// Classifies an external `SET_CONTROL` writing `delta_khz` against sysfs's owned state (or
    /// pending nonzero target `pending_target_mhz` before the first SET has completed).
    #[inline]
    pub fn classify_external_delta(
        &self,
        delta_khz: i32,
        pending_target_mhz: i32,
    ) -> ExternalDeltaMatch {
        if !self.is_owned() {
            if pending_target_mhz != 0 && !self.suppresses_target(pending_target_mhz) {
                return ExternalDeltaMatch::Changed;
            }
            return ExternalDeltaMatch::Unchanged;
        }
        if delta_khz == self.applied_khz {
            return ExternalDeltaMatch::Unchanged;
        }
        if self.uncertain {
            let len = self.attempt_len as usize;
            let mut i = 0usize;
            while i < len {
                if self.attempts_khz[i] == delta_khz {
                    return ExternalDeltaMatch::Unchanged;
                }
                i += 1;
            }
            if self.overflow {
                return ExternalDeltaMatch::Inconclusive;
            }
        }
        ExternalDeltaMatch::Changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rtx4060_info_fixture() -> [u8; GET_INFO_BYTES] {
        let mut buf = [0u8; GET_INFO_BYTES];
        // Observed RTX 4060 (AD107) 0x2080_9029 reply
        set::u32(&mut buf, 0x00, 0x0000_00ff);
        set::u32(&mut buf, 0x04, 0x0000_0003);
        // Domain 0: GPCCLK [-1000 MHz, +1000 MHz]
        set::u32(&mut buf, 0x08, 0x0000_0101);
        set::u32(&mut buf, 0x0c, CLK_DOMAIN_GPCCLK);
        set::u32(&mut buf, 0x10, 0x0000_0001);
        set::u32(&mut buf, 0x18, 1_000_000u32);
        set::u32(&mut buf, 0x1c, (-1_000_000i32) as u32);
        // Domain 1: MCLK [-1000 MHz real, +3000 MHz real] ([-2000, +6000] effective)
        set::u32(&mut buf, 0x24, 0x0000_0101);
        set::u32(&mut buf, 0x28, CLK_DOMAIN_MCLK);
        set::u32(&mut buf, 0x2c, 0x0000_0004);
        set::u32(&mut buf, 0x34, 3_000_000u32);
        set::u32(&mut buf, 0x38, (-1_000_000i32) as u32);
        buf
    }

    fn rtx4060_ctrl_fixture() -> [u8; CONTROL_BYTES] {
        let mut buf = [0u8; CONTROL_BYTES];
        set::u32(&mut buf, 0x00, 0x0000_00ff);
        set::u32(&mut buf, 0x04, 0x0000_0003);
        set::u32(&mut buf, 0x08, 0x0000_0101);
        set::u32(&mut buf, 0x38, 0x0000_0101);
        buf
    }

    #[test]
    fn parses_rtx4060_domains_and_patches_exact_nvml_offsets() {
        let info = rtx4060_info_fixture();
        let domains = parse_prog_domains(&info).expect("valid 904-byte info");
        assert_eq!(
            domains.gpc,
            Some(DomainRange {
                index: 0,
                min_khz: -1_000_000,
                max_khz: 1_000_000,
            })
        );
        assert_eq!(
            domains.mclk,
            Some(DomainRange {
                index: 1,
                min_khz: -1_000_000,
                max_khz: 3_000_000,
            })
        );

        assert_eq!(domains.prog_mask, 0x0000_0003);
        let mut req = [0xffu8; CONTROL_BYTES];
        prepare_get_control(&domains, &mut req);
        assert_eq!(get::u32(&req, 0), Some(0));
        assert_eq!(get::u32(&req, 4), Some(0x0000_0003));
        assert_eq!(get::u32(&req, 8), Some(0));

        let mut ctrl = rtx4060_ctrl_fixture();
        let applied = patch_control_offsets(&domains, &mut ctrl, 150, 500);
        assert_eq!(applied.gpc_khz, 150_000);
        assert_eq!(applied.mclk_khz, 250_000);
        assert_eq!(applied.patched_mask, 3);
        // Must match exact observed NVML diff offsets: 0x0010 and 0x0040.
        assert_eq!(get::u32(&ctrl, 0x0010), Some(150_000));
        assert_eq!(get::u32(&ctrl, 0x0040), Some(250_000));
    }

    #[test]
    fn clamps_extreme_and_negative_offsets_to_vbios_bounds() {
        let info = rtx4060_info_fixture();
        let domains = parse_prog_domains(&info).unwrap();
        assert_eq!(domains.prog_mask, 0x0000_0003);
        let mut req = [0xffu8; CONTROL_BYTES];
        prepare_get_control(&domains, &mut req);
        assert_eq!(get::u32(&req, 0), Some(0));
        assert_eq!(get::u32(&req, 4), Some(0x0000_0003));
        assert_eq!(get::u32(&req, 8), Some(0));

        let mut ctrl = rtx4060_ctrl_fixture();
        let applied = patch_control_offsets(&domains, &mut ctrl, 5000, -9000);
        assert_eq!(applied.gpc_khz, 1_000_000);
        assert_eq!(applied.mclk_khz, -1_000_000);
        assert_eq!(applied.patched_mask, 3);
        assert_eq!(get::u32(&ctrl, 0x0010), Some(1_000_000));
        assert_eq!(get::u32(&ctrl, 0x0040), Some((-1_000_000i32) as u32));
    }

    #[test]
    fn rejects_short_buffers_and_noop_zero_offsets() {
        assert!(parse_prog_domains(&[0u8; 64]).is_none());
        let info = rtx4060_info_fixture();
        let domains = parse_prog_domains(&info).unwrap();
        assert_eq!(domains.prog_mask, 0x0000_0003);
        let mut req = [0xffu8; CONTROL_BYTES];
        prepare_get_control(&domains, &mut req);
        assert_eq!(get::u32(&req, 0), Some(0));
        assert_eq!(get::u32(&req, 4), Some(0x0000_0003));
        assert_eq!(get::u32(&req, 8), Some(0));

        let mut ctrl = rtx4060_ctrl_fixture();
        let applied = patch_control_offsets(&domains, &mut ctrl, 0, 0);
        assert_eq!(applied, AppliedOffsets::default());
        assert_eq!(get::u32(&ctrl, 0x0010), Some(0));
        assert_eq!(get::u32(&ctrl, 0x0040), Some(0));
    }

    #[test]
    fn zero_bounds_parse_and_clamp_offsets_to_noop() {
        // TU102 VBIOS/GFW bounds observed via 0x2080_9029: GPCCLK idx0 [0, 0 kHz],
        // MCLK idx1 [0, 0 kHz] -> any offset request is clamped to 0 and nothing is patched.
        let mut info = [0u8; GET_INFO_BYTES];
        set::u32(&mut info, 0x00, 0x0000_00ff);
        set::u32(&mut info, 0x04, 0x0000_0003);
        set::u32(&mut info, 0x08, 0x0000_0101);
        set::u32(&mut info, 0x0c, CLK_DOMAIN_GPCCLK);
        set::u32(&mut info, 0x10, 0x0000_0001);
        set::u32(&mut info, 0x18, 0);
        set::u32(&mut info, 0x1c, 0);
        set::u32(&mut info, 0x24, 0x0000_0101);
        set::u32(&mut info, 0x28, CLK_DOMAIN_MCLK);
        set::u32(&mut info, 0x2c, 0x0000_0004);
        set::u32(&mut info, 0x34, 0);
        set::u32(&mut info, 0x38, 0);
        let domains = parse_prog_domains(&info).expect("valid 904-byte info");
        assert_eq!(
            domains.gpc,
            Some(DomainRange {
                index: 0,
                min_khz: 0,
                max_khz: 0,
            })
        );
        assert_eq!(
            domains.mclk,
            Some(DomainRange {
                index: 1,
                min_khz: 0,
                max_khz: 0,
            })
        );
        let mut ctrl = rtx4060_ctrl_fixture();
        let before = ctrl;
        let applied = patch_control_offsets(&domains, &mut ctrl, 100, 500);
        assert_eq!(applied, AppliedOffsets::default());
        assert_eq!(applied.patched_mask, 0);
        assert_eq!(ctrl, before);
    }

    #[test]
    fn limited_by_names_the_bounds_of_a_shortened_or_refused_offset() {
        let range = |min_khz, max_khz| {
            Some(DomainRange {
                index: 1,
                min_khz,
                max_khz,
            })
        };
        assert_eq!(
            limited_by(range(-1_000_000, 3_000_000), 250_000, 250_000),
            None
        );
        assert_eq!(
            limited_by(range(-1_000_000, 3_000_000), 4_000_000, 3_000_000),
            Some((-1_000_000, 3_000_000))
        );
        // A Quadro RTX 6000 allows no offset at all.
        assert_eq!(limited_by(range(0, 0), 250_000, 0), Some((0, 0)));
        assert_eq!(limited_by(None, 250_000, 0), Some((0, 0)));
        assert_eq!(limited_by(range(0, 0), 0, 0), None);
    }

    #[test]
    fn patch_control_offsets_with_reset_explicitly_zeros_reverted_domain() {
        let info = rtx4060_info_fixture();
        let domains = parse_prog_domains(&info).unwrap();
        let mut ctrl = rtx4060_ctrl_fixture();
        set::u32(&mut ctrl, 0x0010, 180_000);
        set::u32(&mut ctrl, 0x0040, 250_000);

        let applied = patch_control_offsets_with_reset(&domains, &mut ctrl, 0, 0, true, false);
        assert_eq!(applied.patched_mask, 1);
        assert_eq!(applied.gpc_khz, 0);
        assert_eq!(get::u32(&ctrl, 0x0010), Some(0));
        // Untouched MCLK stays intact when only GPCCLK is reset.
        assert_eq!(get::u32(&ctrl, 0x0040), Some(250_000));

        let applied = patch_control_offsets_with_reset(&domains, &mut ctrl, 0, 0, false, true);
        assert_eq!(applied.patched_mask, 2);
        assert_eq!(applied.mclk_khz, 0);
        assert_eq!(get::u32(&ctrl, 0x0040), Some(0));
    }

    #[test]
    fn patch_control_offsets_with_reset_reports_a_zero_reset_the_range_refuses() {
        let domains = ProgDomains {
            prog_mask: 1,
            gpc: Some(DomainRange {
                index: 0,
                min_khz: 10_000,
                max_khz: 100_000,
            }),
            mclk: None,
        };
        let mut ctrl = rtx4060_ctrl_fixture();
        set::u32(&mut ctrl, 0x0010, 50_000);

        // The range admits no 0, so the clear cannot be patched; the value that stays must be
        // reported, not a 0 that would read as if the clear had been applied.
        let applied = patch_control_offsets_with_reset(&domains, &mut ctrl, 0, 0, true, false);
        assert_eq!(applied.patched_mask, 0);
        assert_eq!(applied.gpc_khz, 50_000);
        assert_eq!(get::u32(&ctrl, 0x0010), Some(50_000));
        assert_eq!(
            limited_by(domains.gpc, 0, applied.gpc_khz),
            Some((10_000, 100_000))
        );
    }

    #[test]
    fn encode_gpc_clk_max_ceiling_and_reset_match_580_wire_layout() {
        extern crate std;
        use crate::gpu::gv100_p0_boost::LockedGpcRange;
        use crate::rmapi::status;

        let mut short = [0u8; 64];
        assert_eq!(encode_gpc_clk_max_ceiling(&mut short, 2550), None);
        assert!(!encode_gpc_clk_lock_reset(&mut [0u8; 8]));

        let mut buf = std::vec![0xaau8; PERF_LIMITS_SET_STATUS_V2_BYTES];
        assert_eq!(encode_gpc_clk_max_ceiling(&mut buf, 2550), Some(2_550_000));
        let mut locked = LockedGpcRange::UNLOCKED;
        assert_eq!(
            nvml_ctrl::perf_limits_set_status_v2(&mut locked, &mut buf),
            status::OK
        );
        assert_eq!(locked.min_khz, None);
        assert_eq!(locked.max_khz, Some(2_550_000));

        // Clamping extreme requests keeps ceilings within safe bounds.
        assert_eq!(
            encode_gpc_clk_max_ceiling(&mut buf, 50),
            Some(MIN_GPC_CLK_MAX_MHZ * 1_000)
        );
        assert_eq!(
            encode_gpc_clk_max_ceiling(&mut buf, 9999),
            Some(MAX_GPC_CLK_MAX_MHZ * 1_000)
        );

        // Zero clears CLIENT_LOCKED_CLOCKS_MAX (`INPUT_TYPE_DISABLED`).
        assert_eq!(encode_gpc_clk_max_ceiling(&mut buf, 0), Some(0));
        assert_eq!(
            nvml_ctrl::perf_limits_set_status_v2(&mut locked, &mut buf),
            status::OK
        );
        assert_eq!(locked, LockedGpcRange::UNLOCKED);

        let mut rst = [0xffu8; PERF_LOCKED_CLOCKS_RESET_BYTES];
        assert!(encode_gpc_clk_lock_reset(&mut rst));
        assert_eq!(get::u32(&rst, 0), Some(2));
        assert_eq!(get::u32(&rst, 4), Some(0));
        assert_eq!(get::u32(&rst, 8), Some(0));
    }

    #[test]
    fn resolve_clock_override_targets_prefers_per_bdf_maps_over_globals() {
        let t0 = resolve_clock_override_targets(
            0,
            0x01,
            0,
            0,
            100,
            b"0000:01:00.0=+180,02:00.0=-50",
            200,
            b"01:00.0=500",
            0,
            b"0000:01:00.0=2550,02:00.0=100",
        );
        assert_eq!(
            t0,
            ClockOverrideTargets {
                gpc_offset_mhz: 180,
                mem_offset_mhz: 500,
                gpc_max_mhz: 2550,
            }
        );

        let t1 = resolve_clock_override_targets(
            0,
            0x02,
            0,
            0,
            100,
            b"0000:01:00.0=+180,02:00.0=-50",
            200,
            b"01:00.0=500",
            2400,
            b"0000:01:00.0=2550,02:00.0=100",
        );
        assert_eq!(
            t1,
            ClockOverrideTargets {
                gpc_offset_mhz: -50,
                mem_offset_mhz: 200,
                gpc_max_mhz: MIN_GPC_CLK_MAX_MHZ,
            }
        );

        let t2 = resolve_clock_override_targets(0, 0x03, 0, 0, 75, b"", -100, b"", 2600, b"");
        assert_eq!(
            t2,
            ClockOverrideTargets {
                gpc_offset_mhz: 75,
                mem_offset_mhz: -100,
                gpc_max_mhz: 2600,
            }
        );
    }

    #[test]
    fn reads_external_domain_deltas_and_gpc_max_limit_presence() {
        let mut ctrl = rtx4060_ctrl_fixture();
        // Select only domain 0 (GPCCLK) with +75_000 kHz; domain 1 (MCLK) is not in progMask.
        set::u32(&mut ctrl, 0x04, 0x0000_0001);
        set::u32(&mut ctrl, HEADER_BYTES + 0x08, 75_000u32);
        set::u32(&mut ctrl, HEADER_BYTES + CTRL_STRIDE + 0x08, 250_000u32);
        assert_eq!(read_control_domain_delta_khz(&ctrl, 0), Some(75_000));
        assert_eq!(read_control_domain_delta_khz(&ctrl, 1), None);

        // Select both domains (GET_CONTROL -> edit GPC -> SET_CONTROL pattern).
        set::u32(&mut ctrl, 0x04, 0x0000_0003);
        assert_eq!(read_control_domain_delta_khz(&ctrl, 0), Some(75_000));
        assert_eq!(read_control_domain_delta_khz(&ctrl, 1), Some(250_000));

        // 0x2080_e0af with only LOCKED_CLOCKS_MIN does not touch GPC max ceiling.
        let mut lim = [0u8; 8 + nvml_ctrl::PERF_LIMIT_ENTRY_STRIDE];
        set::u32(&mut lim, 0, 1);
        set::u32(&mut lim, 8, nvml_ctrl::PERF_LIMIT_CLIENT_LOCKED_CLOCKS_MIN);
        assert!(!perf_limits_mentions_gpc_max(&lim));
        set::u32(&mut lim, 8, nvml_ctrl::PERF_LIMIT_CLIENT_LOCKED_CLOCKS_MAX);
        assert!(perf_limits_mentions_gpc_max(&lim));
    }

    #[test]
    fn domain_tracker_keeps_all_uncertain_candidates_and_survives_ambiguous_external_writes() {
        let mut t = ClkDomainTracker::default();
        assert!(!t.is_owned());

        // Two sequential ambiguous sysfs writes (+100 MHz, then +200 MHz) retain both candidates.
        t.record_ambiguous(100_000);
        t.record_ambiguous(200_000);
        assert!(t.is_owned());
        assert!(t.needs_sync(0));
        // Echoing baseline (0), first ambiguous (+100 MHz), or latest (+200 MHz) keeps ownership.
        assert_eq!(
            t.classify_external_delta(0, 200),
            ExternalDeltaMatch::Unchanged
        );
        assert_eq!(
            t.classify_external_delta(100_000, 200),
            ExternalDeltaMatch::Unchanged
        );
        assert_eq!(
            t.classify_external_delta(200_000, 200),
            ExternalDeltaMatch::Unchanged
        );
        // A genuinely different external delta is detected as a domain change.
        assert_eq!(
            t.classify_external_delta(150_000, 200),
            ExternalDeltaMatch::Changed
        );

        // Confirmed sysfs apply settles all prior uncertain candidates.
        t.record_confirmed(100, 100_000);
        assert!(!t.needs_sync(100));
        assert!(t.needs_sync(0));
        assert_eq!(
            t.classify_external_delta(100_000, 100),
            ExternalDeltaMatch::Unchanged
        );
        assert_eq!(
            t.classify_external_delta(200_000, 100),
            ExternalDeltaMatch::Changed
        );

        // Ambiguous external write to a different value keeps sysfs clear obligation intact.
        t.mark_external_ambiguous();
        assert!(t.is_owned());
        assert!(t.needs_sync(0));
        assert!(t.needs_sync(100));

        // Confirmed external takeover yields ownership and suppresses unchanged target (+100 MHz)
        // across unrelated sweeps, while a new target (+150 MHz) reclaims ownership.
        t.yield_ownership_for_target(100);
        assert!(!t.is_owned());
        assert!(!t.needs_sync(100));
        assert!(!t.needs_sync(0));
        assert!(t.suppresses_target(100));
        t.clear_suppression_if_target_changed(100);
        assert!(t.suppresses_target(100));
        t.clear_suppression_if_target_changed(150);
        assert!(!t.suppresses_target(150));
        assert!(t.needs_sync(150));

        // Unowned domain with a pending nonzero target still detects external writes.
        let unowned = ClkDomainTracker::default();
        assert_eq!(
            unowned.classify_external_delta(50_000, 100),
            ExternalDeltaMatch::Changed
        );

        // Overflowing 4+ distinct uncertain attempts keeps known echoes Unchanged and flags
        // unknown external values Inconclusive; suppressing replay preserves explicit zero clear.
        for k in [10_000, 20_000, 30_000, 40_000, 50_000] {
            t.record_ambiguous(k);
        }
        assert_eq!(
            t.classify_external_delta(10_000, 50),
            ExternalDeltaMatch::Unchanged
        );
        assert_eq!(
            t.classify_external_delta(60_000, 50),
            ExternalDeltaMatch::Inconclusive
        );
        t.suppress_replay_for_target(50);
        assert!(!t.needs_sync(50));
        assert!(t.needs_sync(0));
        t.record_confirmed(0, 0);
        assert!(!t.is_owned());
    }

    #[test]
    fn clamped_to_zero_update_patches_zero_when_domain_was_owned() {
        // Asymmetric VBIOS bounds [-200 MHz, 0 MHz] on GPC and MCLK.
        let mut info = rtx4060_info_fixture();
        set::u32(&mut info, 0x18, 0); // GPC max_khz = 0
        set::u32(&mut info, 0x1c, (-200_000i32) as u32); // GPC min_khz = -200_000
        set::u32(&mut info, 0x34, 0); // MCLK max_khz = 0
        set::u32(&mut info, 0x38, (-200_000i32) as u32); // MCLK min_khz = -200_000
        let domains = parse_prog_domains(&info).expect("valid asymmetric bounds");

        // Pre-populate control reply with previously active -100 MHz offsets.
        let mut ctrl = rtx4060_ctrl_fixture();
        set::u32(&mut ctrl, 0x0010, (-100_000i32) as u32);
        set::u32(&mut ctrl, 0x0040, (-50_000i32) as u32);

        // Requesting +100 MHz clamps to 0 kHz; with force_*_zero (domain previously owned),
        // both domains must be patched explicitly back to 0 rather than leaving -100 MHz active.
        let applied = patch_control_offsets_with_reset(&domains, &mut ctrl, 100, 100, true, true);
        assert_eq!(applied.patched_mask, 3);
        assert_eq!(applied.gpc_khz, 0);
        assert_eq!(applied.mclk_khz, 0);
        assert_eq!(get::u32(&ctrl, 0x0010), Some(0));
        assert_eq!(get::u32(&ctrl, 0x0040), Some(0));

        // Without prior ownership (force_*_zero = false), clamping +100 MHz to 0 stays a no-op.
        let mut ctrl2 = rtx4060_ctrl_fixture();
        set::u32(&mut ctrl2, 0x0010, (-100_000i32) as u32);
        let noop = patch_control_offsets_with_reset(&domains, &mut ctrl2, 100, 100, false, false);
        assert_eq!(noop.patched_mask, 0);
        assert_eq!(get::u32(&ctrl2, 0x0010), Some((-100_000i32) as u32));

        // Explicit zero reset must never clamp 0 into a nonzero positive min_khz.
        let mut pos_info = rtx4060_info_fixture();
        set::u32(&mut pos_info, 0x18, 100_000);
        set::u32(&mut pos_info, 0x1c, 10_000);
        set::u32(&mut pos_info, 0x34, 100_000);
        set::u32(&mut pos_info, 0x38, 10_000);
        let pos_domains = parse_prog_domains(&pos_info).expect("valid positive-only bounds");
        let mut ctrl3 = rtx4060_ctrl_fixture();
        set::u32(&mut ctrl3, 0x0010, 50_000);
        set::u32(&mut ctrl3, 0x0040, 50_000);
        let unavail = patch_control_offsets_with_reset(&pos_domains, &mut ctrl3, 0, 0, true, true);
        assert_eq!(unavail.patched_mask, 0);
        assert_eq!(get::u32(&ctrl3, 0x0010), Some(50_000));
        assert_eq!(get::u32(&ctrl3, 0x0040), Some(50_000));

        // External 0x2080_e0af distinguishes disable vs active lock, and 0x2080_206f checks NVML client.
        extern crate std;
        let mut set_buf = std::vec![0u8; PERF_LIMITS_SET_STATUS_V2_BYTES];
        assert_eq!(
            encode_gpc_clk_max_ceiling(&mut set_buf, 2400),
            Some(2_400_000)
        );
        assert_eq!(
            perf_limits_gpc_max_action(&set_buf),
            ExternalCeilingAction::SetActive
        );
        assert_eq!(encode_gpc_clk_max_ceiling(&mut set_buf, 0), Some(0));
        assert_eq!(
            perf_limits_gpc_max_action(&set_buf),
            ExternalCeilingAction::Disable
        );
        let mut rst_buf = [0u8; PERF_LOCKED_CLOCKS_RESET_BYTES];
        assert!(encode_gpc_clk_lock_reset(&mut rst_buf));
        assert!(is_nvml_locked_clocks_control(&rst_buf));
        set::u32(&mut rst_buf, 0, 1);
        assert!(!is_nvml_locked_clocks_control(&rst_buf));
    }

    #[test]
    fn parse_masks_domains_by_obj_mask_and_drops_unusable_slots() {
        // objMask admits only domain 0; progMask names both 0 and 1. The MCLK entry at
        // index 1 is present in the buffer but must not be discovered or patched.
        let mut info = [0u8; GET_INFO_BYTES];
        set::u32(&mut info, 0x00, 0x1);
        set::u32(&mut info, 0x04, 0x3);
        set::u32(&mut info, 0x0c, CLK_DOMAIN_GPCCLK);
        set::u32(&mut info, 0x18, 500_000);
        set::u32(&mut info, 0x1c, (-500_000i32) as u32);
        set::u32(&mut info, 0x28, CLK_DOMAIN_MCLK);
        set::u32(&mut info, 0x34, 3_000_000);
        set::u32(&mut info, 0x38, (-1_000_000i32) as u32);
        let domains = parse_prog_domains(&info).expect("valid 904-byte info");
        assert_eq!(domains.prog_mask, 0x1);
        assert_eq!(
            domains.gpc,
            Some(DomainRange {
                index: 0,
                min_khz: -500_000,
                max_khz: 500_000,
            })
        );
        assert_eq!(domains.mclk, None);
        let mut req = [0xffu8; CONTROL_BYTES];
        prepare_get_control(&domains, &mut req);
        assert_eq!(get::u32(&req, 4), Some(0x1));

        // Even a control buffer naming domain 1 in both masks cannot patch it.
        let mut ctrl = [0u8; CONTROL_BYTES];
        set::u32(&mut ctrl, 0, 0x3);
        set::u32(&mut ctrl, 4, 0x3);
        set::u32(&mut ctrl, 8 + CTRL_STRIDE + 0x08, 0x1111_2222);
        let applied = patch_control_offsets(&domains, &mut ctrl, 200, 500);
        assert_eq!(applied.gpc_khz, 200_000);
        assert_eq!(applied.mclk_khz, 0);
        assert_eq!(applied.patched_mask, 1);
        assert_eq!(get::u32(&ctrl, 0x10), Some(200_000));
        assert_eq!(get::u32(&ctrl, 8 + CTRL_STRIDE + 0x08), Some(0x1111_2222));

        // min > max is unusable: the slot is skipped, and clamp_khz itself returns 0.
        let mut inverted = [0u8; GET_INFO_BYTES];
        set::u32(&mut inverted, 0x00, 0xff);
        set::u32(&mut inverted, 0x04, 0x1);
        set::u32(&mut inverted, 0x0c, CLK_DOMAIN_GPCCLK);
        set::u32(&mut inverted, 0x18, 100_000);
        set::u32(&mut inverted, 0x1c, 200_000);
        let bad = parse_prog_domains(&inverted).expect("valid 904-byte info");
        assert_eq!(bad.prog_mask, 1);
        assert_eq!(bad.gpc, None);
        assert_eq!(
            DomainRange {
                index: 0,
                min_khz: 200_000,
                max_khz: 100_000,
            }
            .clamp_khz(150_000),
            0
        );
        let mut ctrl = rtx4060_ctrl_fixture();
        let before = ctrl;
        assert_eq!(
            patch_control_offsets(&bad, &mut ctrl, 100, 500),
            AppliedOffsets::default()
        );
        assert_eq!(ctrl, before);

        // Only the first valid slot of each domain type is kept.
        let mut duplicate = [0u8; GET_INFO_BYTES];
        set::u32(&mut duplicate, 0x00, 0x7);
        set::u32(&mut duplicate, 0x04, 0x7);
        let slot = |i: usize| HEADER_BYTES + i * INFO_STRIDE;
        for (i, domain, max_khz) in [
            (0, CLK_DOMAIN_GPCCLK, 100_000u32),
            (1, CLK_DOMAIN_MCLK, 100_000),
            (2, CLK_DOMAIN_GPCCLK, 500_000),
        ] {
            let base = slot(i);
            set::u32(&mut duplicate, base + 0x04, domain);
            set::u32(&mut duplicate, base + 0x10, max_khz);
            set::u32(&mut duplicate, base + 0x14, 0);
        }
        let first = parse_prog_domains(&duplicate).expect("valid 904-byte info");
        assert_eq!(first.prog_mask, 0x7);
        assert_eq!(
            first.gpc,
            Some(DomainRange {
                index: 0,
                min_khz: 0,
                max_khz: 100_000,
            })
        );
        assert_eq!(
            first.mclk,
            Some(DomainRange {
                index: 1,
                min_khz: 0,
                max_khz: 100_000,
            })
        );
    }

    #[test]
    fn last_slot_domains_patch_only_their_delta_fields() {
        // Index 31 is the last 28-byte GET_INFO descriptor and the last 48-byte control
        // record that still fits: 8 + 31*48 + 8 = 1504 (4 bytes through 1507 < 1544).
        let mut info = [0u8; GET_INFO_BYTES];
        set::u32(&mut info, 0x00, 0xc000_0000);
        set::u32(&mut info, 0x04, 0xc000_0000);
        let info_base_31 = HEADER_BYTES + 31 * INFO_STRIDE;
        assert_eq!(info_base_31 + INFO_STRIDE, GET_INFO_BYTES);
        assert_eq!(info_base_31 + 0x14 + 4, GET_INFO_BYTES - 4);
        set::u32(&mut info, info_base_31 + 0x04, CLK_DOMAIN_GPCCLK);
        set::u32(&mut info, info_base_31 + 0x10, 200_000);
        set::u32(&mut info, info_base_31 + 0x14, (-100_000i32) as u32);
        let info_base_30 = HEADER_BYTES + 30 * INFO_STRIDE;
        set::u32(&mut info, info_base_30 + 0x04, CLK_DOMAIN_MCLK);
        set::u32(&mut info, info_base_30 + 0x10, 400_000);
        set::u32(&mut info, info_base_30 + 0x14, (-200_000i32) as u32);
        let domains = parse_prog_domains(&info).expect("valid last-slot info");
        assert_eq!(domains.prog_mask, 0xc000_0000);
        assert_eq!(
            domains.gpc,
            Some(DomainRange {
                index: 31,
                min_khz: -100_000,
                max_khz: 200_000,
            })
        );
        assert_eq!(
            domains.mclk,
            Some(DomainRange {
                index: 30,
                min_khz: -200_000,
                max_khz: 400_000,
            })
        );

        let mut ctrl = [0x5au8; CONTROL_BYTES];
        set::u32(&mut ctrl, 0, 0xc000_0000);
        set::u32(&mut ctrl, 4, 0xc000_0000);
        // Snapshot the initialized request: only the two delta fields may change.
        let before = ctrl;
        let applied = patch_control_offsets(&domains, &mut ctrl, 125, 600);
        assert_eq!(applied.gpc_khz, 125_000);
        assert_eq!(applied.mclk_khz, 300_000);
        assert_eq!(applied.patched_mask, 3);
        let gpc_off = 8 + 31 * CTRL_STRIDE + 0x08;
        let mclk_off = 8 + 30 * CTRL_STRIDE + 0x08;
        assert_eq!(gpc_off + 4, 1508);
        assert!(gpc_off >= CONTROL_BYTES - 40);
        assert_eq!(get::u32(&ctrl, gpc_off), Some(125_000));
        assert_eq!(get::u32(&ctrl, mclk_off), Some(300_000));
        // The control masks (bytes 0-7) are not cleared or rewritten by the patch.
        assert_eq!(get::u32(&ctrl, 0), Some(0xc000_0000));
        assert_eq!(get::u32(&ctrl, 4), Some(0xc000_0000));
        // Every byte outside the two 4-byte delta fields, masks included, stays as initialized.
        for (i, &b) in ctrl.iter().enumerate() {
            if (gpc_off..gpc_off + 4).contains(&i) || (mclk_off..mclk_off + 4).contains(&i) {
                continue;
            }
            assert_eq!(b, before[i], "byte {i:#x}");
        }
    }

    #[test]
    fn control_masks_gate_patching_and_bad_inputs_are_untouched() {
        let info = rtx4060_info_fixture();
        let domains = parse_prog_domains(&info).unwrap();
        let gpc_off = 0x10;
        let mclk_off = 0x40;

        // Control buffer objMask omits domain 1: MCLK is not patched even though its
        // progMask bit is set and the discovered MCLK range is present.
        let mut ctrl = [0u8; CONTROL_BYTES];
        set::u32(&mut ctrl, 0, 0x1);
        set::u32(&mut ctrl, 4, 0x3);
        set::u32(&mut ctrl, mclk_off, 0x1111_2222);
        let applied = patch_control_offsets(&domains, &mut ctrl, 100, 500);
        assert_eq!(applied.patched_mask, 1);
        assert_eq!(applied.mclk_khz, 0);
        assert_eq!(get::u32(&ctrl, gpc_off), Some(100_000));
        assert_eq!(get::u32(&ctrl, mclk_off), Some(0x1111_2222));

        // Control buffer progMask omits domain 1: same result even with objMask = 0x3.
        let mut ctrl = [0u8; CONTROL_BYTES];
        set::u32(&mut ctrl, 0, 0x3);
        set::u32(&mut ctrl, 4, 0x1);
        set::u32(&mut ctrl, mclk_off, 0x3333_4444);
        let applied = patch_control_offsets(&domains, &mut ctrl, 100, 500);
        assert_eq!(applied.patched_mask, 1);
        assert_eq!(applied.mclk_khz, 0);
        assert_eq!(get::u32(&ctrl, gpc_off), Some(100_000));
        assert_eq!(get::u32(&ctrl, mclk_off), Some(0x3333_4444));

        // A short control buffer is refused without touching any byte.
        let mut short = [0x5au8; CONTROL_BYTES - 1];
        let before = short;
        assert_eq!(
            patch_control_offsets(&domains, &mut short, 100, 500),
            AppliedOffsets::default()
        );
        assert_eq!(short, before);

        // Zero offsets leave pre-existing nonzero delta bytes alone.
        let mut ctrl = rtx4060_ctrl_fixture();
        set::u32(&mut ctrl, gpc_off, 0x1234_5678);
        set::u32(&mut ctrl, mclk_off, 0x9abc_def0);
        let before = ctrl;
        assert_eq!(
            patch_control_offsets(&domains, &mut ctrl, 0, 0),
            AppliedOffsets::default()
        );
        assert_eq!(ctrl, before);

        // Saturated i32 MHz requests clamp to the advertised kHz bounds without overflow.
        let mut ctrl = rtx4060_ctrl_fixture();
        let applied = patch_control_offsets(&domains, &mut ctrl, i32::MAX, i32::MIN);
        assert_eq!(applied.gpc_khz, 1_000_000);
        assert_eq!(applied.mclk_khz, -1_000_000);
        assert_eq!(applied.patched_mask, 3);

        // prepare_get_control zeroes its whole buffer and tolerates tiny buffers.
        let mut tiny = [0xffu8; 4];
        prepare_get_control(&domains, &mut tiny);
        assert_eq!(tiny, [0u8; 4]);
        let mut big = [0xffu8; CONTROL_BYTES + 8];
        prepare_get_control(&domains, &mut big);
        assert_eq!(get::u32(&big, 4), Some(0x3));
        assert!(big[..4].iter().all(|&b| b == 0));
        assert!(big[8..].iter().all(|&b| b == 0));
    }
}
