//! The two controls that `libnvidia-ml` needs, on GM107, to print "Clocks Event Reasons".
//!
//! Neither one sets a reason. NVML computes each reason itself, from these and other replies:
//! "Applications Clocks Setting" is active when the applications clocks limit is enforced and no
//! current clock is more than 5 MHz below its applications clock.

use crate::le::idx::{put_u32 as put, u32 as get};
use crate::rmapi::gpu::GpuFacts;
use crate::rmapi::status;
use nv_rs_abi::NvStatus;

/// Bytes of one entry of `0x20809014`, the first at byte 8.
const DOMAIN_ENTRY: usize = 20;
/// Bytes of one entry of `0x2080a079`, the first at byte 4.
const LIMIT_ENTRY: usize = 0x148;
/// Stock's limit id that holds the clocks at the rated TDP virtual P-state.
const LIMIT_RATED_TDP: u32 = 0x2a;
/// Stock's limit id of the applications clocks.
const LIMIT_APPLICATIONS_GPC: u32 = 0x3d;
/// The virtual P-state entry with the rated clock, in our `0x2080a0a4` as in stock's reply.
const RATED_ENTRY: u32 = 2;
/// The graphics clock as our `0x20809064` names it when the clock tables of the VBIOS were not read.
/// Else, as on stock, it names GPC2CLK.
const GPCCLK: u32 = 0x1;
const GPC2CLK: u32 = crate::gpu::gp100_clock_domains::GPC2CLK;

/// The rated TDP clock (the default applications clock) of a GM107 board whose VBIOS names that
/// P-state (`0x2080a080` bit 2): the graphics domain of our `0x20809064` and its clock in kHz.
pub(crate) fn rated_clock(gpu: &GpuFacts) -> Option<(u32, u32)> {
    if !matches!(gpu.arch(), [0x110, 7, _]) || gpu.vbios_perf_points? & 4 == 0 {
        return None;
    }
    if let Some(tables) = &gpu.vbios_gm107_clocks {
        let khz = tables.with_table(|clocks| clocks?.rated_gpc2_khz())?;
        return Some((GPC2CLK, khz));
    }
    let khz = gpu.vbios_clocks?.base_gpc_khz;
    (khz != 0).then_some((GPCCLK, khz))
}

/// `0x20809014` on GM107 (`_nv057525rm`): the clock that the domain gives for the clock asked.
/// The GM107 HAL (`_nv020083rm`) changes nothing, so each result is the clock asked. A count
/// outside 1 to 32 or a domain that stock does not take refuses the whole request.
///
/// Stock divergence SD-4868: GPCCLK is taken too.
#[inline(never)]
pub(crate) fn clock_of_domain(params: &mut [u8]) -> NvStatus {
    if params.len() < 8 + 32 * DOMAIN_ENTRY {
        return status::INVALID_PARAM_STRUCT;
    }
    let count = get(params, 4) as usize;
    if !(1..=32).contains(&count) {
        return status::INVALID_ARGUMENT;
    }
    for i in 0..count {
        let domain = get(params, 8 + i * DOMAIN_ENTRY + 4);
        if !matches!(
            domain,
            GPCCLK | 0x10 | 0x40 | 0x1000 | 0x4000 | 0x8000 | 0x10000 | 0x80000
        ) {
            return status::INVALID_ARGUMENT;
        }
    }
    for i in 0..count {
        let at = 8 + i * DOMAIN_ENTRY;
        let asked = get(params, at + 12);
        put(params, at + 8, asked);
    }
    status::OK
}

/// Whether stock has a GM107 limit of this id.
fn limit_exists(id: u32) -> bool {
    id <= 0xff
        && !matches!(
            id,
            0x09 | 0x0c..=0x0f | 0x12..=0x14 | 0x17 | 0x18 | 0x21 | 0x22 | 0x24 | 0x28 | 0x29
                | 0x2e | 0x30 | 0x32 | 0x34 | 0x3e | 0x3f | 0x50 | 0x64..=0x6e | 0xcd..=0xcf
                | 0xdb..=0xfe
        )
}

/// `0x2080a079` on GM107 (`_nv058435rm`): the state of each limit asked. Two are reported, both
/// from the rated TDP clock of the VBIOS: the rated TDP limit and the applications clocks. Every
/// other limit that stock has reads as not set. That includes `0x36` and `0x43`, which stock also sets
/// on an idle board and which change nothing that `nvidia-smi` prints.
///
/// Stock divergence SD-4868b.
#[inline(never)]
pub(crate) fn limits_status(rated: (u32, u32), params: &mut [u8]) -> NvStatus {
    let (graphics, rated_khz) = rated;
    if params.len() < 4 + 256 * LIMIT_ENTRY {
        return status::INVALID_PARAM_STRUCT;
    }
    let count = get(params, 0) as usize;
    if count > 0xff {
        return status::INVALID_ARGUMENT;
    }
    for i in 0..count {
        let at = 4 + i * LIMIT_ENTRY;
        let id = get(params, at);
        if !limit_exists(id) {
            put(params, at + 4, 0xffff_ffff);
            continue;
        }
        // (type, value, domain or second index, domain of the result, result, enabled)
        let (kind, value, domain, out_domain, out, enabled) = match id {
            LIMIT_RATED_TDP => (3, RATED_ENTRY, RATED_ENTRY, 0, RATED_ENTRY, 1u8),
            LIMIT_APPLICATIONS_GPC => (2, rated_khz, graphics, graphics, rated_khz, 1),
            _ => (0, 0, 0, 0, 0xffff_ffff, 0),
        };
        put(params, at + 4, kind);
        put(params, at + 0xc, value);
        put(params, at + 0x10, domain);
        put(params, at + 0x140, out_domain);
        put(params, at + 0x144, out);
        params[at + 0x13c] = enabled;
    }
    status::OK
}

#[cfg(test)]
#[path = "maxwell_limits_tests.rs"]
mod tests;
