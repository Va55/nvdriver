//! The clock table replies of a GM107 board in stock's form (version `0x20` of `0x2080a0a7`), made
//! from the VBIOS tables. NVML takes another path for this version, so the controls here and the
//! doubled domains of `0x20809064` and `0x20809001` change together (stock divergence SD-157).
//!
//! All words are those of stock 580.178.04 run offline [E]; those of `0x2080a0a7`, `0x20809064` and
//! `0x2080a060` were also recorded on a Tesla M10 [O].

use crate::gpu::gp100_clock_domains::{GPC2CLK, MCLK, SYS2CLK};
use crate::le::idx::{put_u32 as put, u32 as get};
use crate::rmapi::ctrl_common::zero_slice;
use crate::rmapi::status;
use nv_rs_abi::NvStatus;

/// The clocks of one P-state in kHz: GPC2CLK and SYS2CLK are minimum and maximum, twice the
/// clocks that NVML shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PstateClocks {
    pub mclk_khz: u32,
    pub gpc2_khz: [u32; 2],
    pub sys2_khz: [u32; 2],
}

/// A virtual P-state: the number of its VBIOS row and its clocks. Its P-state is P0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VirtualPstate {
    pub row: u8,
    pub gpc2_khz: u32,
    pub sys2_khz: u32,
}

/// The steps of the graphics clock that one P-state can use; `pstate` 0 is an unused row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StepRange {
    pub pstate: u8,
    pub first: u8,
    pub last: u8,
}

/// One step of the graphics clock. `stride` 26 means steps of 26 MHz down to the step before.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClockStep {
    pub mhz: u16,
    pub stride: u8,
    pub kind: u8,
}

/// More rows than any GM107 image looked at has (6 and 70).
pub const MAX_RANGES: usize = 8;
pub const MAX_STEPS: usize = 72;

/// What the replies need from the VBIOS. `nvml_ctrl::read_prom_gm107_clocks` fills it in place: it is
/// too large to go over the kernel stack.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gm107Clocks {
    /// P8, P5 and P0. Not each board has P5.
    pub pstates: [Option<PstateClocks>; 3],
    /// The virtual P-states `0x200`, `0x400` and `0x800`, as far as the VBIOS names them.
    pub virtual_pstates: [Option<VirtualPstate>; 3],
    pub range_count: u8,
    pub step_count: u8,
    pub ranges: [StepRange; MAX_RANGES],
    pub steps: [ClockStep; MAX_STEPS],
}

/// The clock domains that a client can set: MCLK, GPC2CLK, XBAR2CLK, SYS2CLK, HUB2CLK and PWRCLK.
const DOMAINS_PROGRAMMABLE: u32 = 0x9_d010;

/// `0x20809001` (`_nv057541rm`): all clock domains for type 0, those that a client can set for type 1.
/// The words are those of a Tesla M10 and a GTX 850M [O]; a board with a display has more bits.
///
/// libcuda looks here for the domains that `0x20809064` names. Without GPC2CLK in the mask it gives
/// `CUDA_ERROR_NOT_FOUND` for the clock rate, and the CUDA runtime does not start.
pub const fn clock_domains(kind: u32) -> u32 {
    match kind {
        0 => 0xd_d030,
        1 => DOMAINS_PROGRAMMABLE,
        _ => 0,
    }
}

/// The bits of P8, P5 and P0 in stock's masks, and their slots in `0x2080a0a7`.
const PSTATES: [(u32, usize); 3] = [(0x100, 0), (0x20, 1), (1, 3)];

impl Gm107Clocks {
    pub const EMPTY: Self = Self {
        pstates: [None; 3],
        virtual_pstates: [None; 3],
        range_count: 0,
        step_count: 0,
        ranges: [StepRange {
            pstate: 0,
            first: 0,
            last: 0,
        }; MAX_RANGES],
        steps: [ClockStep {
            mhz: 0,
            stride: 0,
            kind: 0,
        }; MAX_STEPS],
    };

    /// Makes `self` a copy of `other`, field by field: the kernel module must not call `memcpy`.
    pub fn copy_from(&mut self, other: &Self) {
        self.pstates[0] = other.pstates[0];
        self.pstates[1] = other.pstates[1];
        self.pstates[2] = other.pstates[2];
        self.virtual_pstates[0] = other.virtual_pstates[0];
        self.virtual_pstates[1] = other.virtual_pstates[1];
        self.virtual_pstates[2] = other.virtual_pstates[2];
        self.range_count = other.range_count;
        self.step_count = other.step_count;
        for (to, from) in self.ranges.iter_mut().zip(&other.ranges) {
            // hygiene-allow: black_box (prevent LLVM memcpy lowering for this array in kernel object)
            *to = core::hint::black_box(*from);
        }
        for (to, from) in self.steps.iter_mut().zip(&other.steps) {
            // hygiene-allow: black_box (prevent LLVM memcpy lowering for this array in kernel object)
            *to = core::hint::black_box(*from);
        }
    }

    fn pstate(&self, bit: u32) -> Option<&PstateClocks> {
        let i = PSTATES.iter().position(|&(known, _)| known == bit)?;
        self.pstates[i].as_ref()
    }

    /// The P-states of the board as in [`PSTATES`].
    fn present(&self) -> impl Iterator<Item = (u32, usize)> {
        let rows = PSTATES.into_iter().zip(&self.pstates);
        rows.filter_map(|(row, clocks)| clocks.map(|_| row))
    }

    /// GPC2CLK of virtual P-state `0x200`, the rated clock.
    pub fn rated_gpc2_khz(&self) -> Option<u32> {
        self.virtual_pstates[0].map(|rated| rated.gpc2_khz)
    }
}

/// `0x2080a0a7` (`_nv058503rm`): the P-states of the board. The flags word is `0x10000`, the slot,
/// and the place among the used slots. This rule fits all stock replies, but the code that makes the
/// word was not found.
#[inline(never)]
pub fn pstates_info(clocks: &Gm107Clocks, params: &mut [u8]) -> NvStatus {
    if params.len() < 14_988 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    put(params, 0, 2);
    put(params, 8, 0x20);
    for (place, (bit, slot)) in clocks.present().enumerate() {
        let slots = get(params, 4);
        put(params, 4, slots | 1 << slot);
        let at = 0xc + slot * 0x1d4;
        put(params, at, 1);
        put(params, at + 4, bit);
        put(params, at + 8, 0x80);
        put(
            params,
            at + 12,
            0x1_0000 | (slot as u32) << 8 | place as u32,
        );
    }
    status::OK
}

/// `0x2080a060`: the masks of the P-states, the virtual P-states and the clock domains. NVML asks
/// `0x2080a06b` only for what these masks have. Words 0, 0xc and 0x14 (the voltage rails) and bit
/// 0x40 of the domains differ from stock: they are different on two boards or have no source here.
#[inline(never)]
pub fn pstates_summary(clocks: &Gm107Clocks, params: &mut [u8]) -> NvStatus {
    let st = crate::rmapi::nvml_ctrl::perf_pstates20_boost(params);
    if st != status::OK {
        return st;
    }
    let pstates = clocks.present().fold(0, |mask, (bit, _)| mask | bit);
    let virtual_pstates = (0..3)
        .filter(|&i| clocks.virtual_pstates[i].is_some())
        .fold(0, |mask, i| mask | 0x200 << i);
    put(params, 4, pstates);
    put(params, 8, virtual_pstates);
    put(params, 0x10, DOMAINS_PROGRAMMABLE);
    put(params, 0x18, 0x1010);
    st
}

/// Whether stock takes this domain in `0x2080a026` and `0x2080a06b`, but nvdriver has no source for
/// its clock: the reply then has 0, as before.
fn has_no_source(domain: u32) -> bool {
    matches!(domain, 0x40 | 0x4000 | 0x1_0000 | 0x8_0000)
}

/// `0x2080a06b` (`_nv058419rm`): the clocks of the P-states asked for. A P-state or a domain that the
/// board does not have refuses the whole request. The voltage ranges and the ranges of the clock
/// offsets stay 0.
#[inline(never)]
pub fn pstate_clocks(clocks: &Gm107Clocks, params: &mut [u8]) -> NvStatus {
    const ENTRY: usize = 0xa08;
    const DOMAIN: usize = 0x2c;
    if params.len() < 42_264 {
        return status::INVALID_PARAM_STRUCT;
    }
    let [states, domains, rails] = [4, 8, 12].map(|at| get(params, at) as usize);
    if states > 0x10 || domains > 0x20 || rails > 0x20 {
        return status::INVALID_ARGUMENT;
    }
    // Stock skips a P-state of 0 and a domain of 0.
    for at in (0..states).map(|i| 0x10 + i * ENTRY) {
        let bit = get(params, at);
        if bit == 0 {
            continue;
        }
        let known = (0..domains)
            .map(|k| get(params, at + 8 + k * DOMAIN))
            .all(|domain| matches!(domain, 0 | MCLK | GPC2CLK | SYS2CLK) || has_no_source(domain));
        if clocks.pstate(bit).is_none() || !known {
            return status::INVALID_ARGUMENT;
        }
    }
    let mut any_p0 = 0;
    for at in (0..states).map(|i| 0x10 + i * ENTRY) {
        let bit = get(params, at);
        put(params, at + 4, 0);
        let Some(clock) = clocks.pstate(bit) else {
            continue;
        };
        for at_domain in (0..domains).map(|k| at + 8 + k * DOMAIN) {
            put(params, at_domain + 4, 0);
            if get(params, at_domain) == 0 {
                continue;
            }
            zero_slice(&mut params[at_domain + 4..at_domain + DOMAIN]);
            let (kind, [min, max]) = match get(params, at_domain) {
                MCLK => (1, [clock.mclk_khz, 0]),
                GPC2CLK => (2, clock.gpc2_khz),
                SYS2CLK => (3, clock.sys2_khz),
                _ => continue,
            };
            put(params, at_domain + 8, kind);
            put(params, at_domain + 0xc, min);
            put(params, at_domain + 0x10, max);
            put(params, at_domain + 0x14, u32::from(kind == 2));
            // Only P0 has a clock that a client can move.
            if bit == 1 && kind != 3 {
                put(params, at_domain + 4, 1);
                put(params, at + 4, 1);
                any_p0 = 1;
            }
        }
    }
    put(params, 0, any_p0);
    status::OK
}

/// `0x2080a026` (`_nv058431rm`): the clocks of a virtual P-state, by its selector or, for selector 0,
/// by its row. One that the VBIOS does not name gives `NOT_SUPPORTED` and writes nothing.
///
/// Bits 5, 6 and 16 to 19 of word 8 stay 0: the last have no known source.
#[inline(never)]
pub fn virtual_pstate_info(clocks: &Gm107Clocks, params: &mut [u8]) -> NvStatus {
    const ENTRIES: usize = 20;
    if params.len() < ENTRIES {
        return status::INVALID_PARAM_STRUCT;
    }
    let count = get(params, 16) as usize;
    if count > 32 || ENTRIES + count * 16 > params.len() {
        return status::INVALID_ARGUMENT;
    }
    let named = &clocks.virtual_pstates;
    let found = match get(params, 0) {
        0 => named
            .iter()
            .flatten()
            .find(|vpstate| vpstate.row == params[4]),
        0x200 => named[0].as_ref(),
        0x400 => named[1].as_ref(),
        0x800 => named[2].as_ref(),
        other if other.is_power_of_two() && other < 0x100_0000 => None,
        _ => return status::INVALID_ARGUMENT,
    };
    let (Some(vpstate), Some(p0)) = (found, &clocks.pstates[2]) else {
        return status::NOT_SUPPORTED;
    };
    let clock = |domain| match domain {
        GPC2CLK => Some((1, vpstate.gpc2_khz)),
        MCLK => Some((1, p0.mclk_khz)),
        SYS2CLK => Some((5, vpstate.sys2_khz)),
        0x2000 | 0x10_0000 => Some((0, 0)),
        _ if has_no_source(domain) => Some((0, 0)),
        _ => None,
    };
    for i in 0..count {
        if clock(get(params, ENTRIES + i * 16)).is_none() {
            return status::INVALID_ARGUMENT;
        }
    }
    params[4] = vpstate.row;
    let kept = get(params, 8) & 0x3000_0000;
    put(params, 8, 4 | kept);
    put(params, 12, 1);
    for at in (0..count).map(|i| ENTRIES + i * 16) {
        let (flags, khz) = clock(get(params, at)).unwrap_or((0, 0));
        put(params, at + 4, flags);
        put(params, at + 8, khz);
    }
    status::OK
}

/// `0x2080a0a0` (`_nv058543rm`): the number of step ranges and of steps, for `0x2080a0be`.
pub fn step_counts(clocks: &Gm107Clocks, params: &mut [u8]) -> NvStatus {
    if params.len() < 8 {
        return status::INVALID_PARAM_STRUCT;
    }
    put(params, 0, u32::from(clocks.range_count));
    put(params, 4, u32::from(clocks.step_count));
    status::OK
}

/// `0x2080a0be` (`_nv058541rm`): the step ranges and the steps asked for by number. NVML makes the
/// list of supported graphics clocks from them. The voltage words of a step stay 0.
#[inline(never)]
pub fn clock_steps(clocks: &Gm107Clocks, params: &mut [u8]) -> NvStatus {
    const STEPS: usize = 0xff4;
    const STEP: usize = 0x34;
    if params.len() < 17_348 {
        return status::INVALID_PARAM_STRUCT;
    }
    let (ranges, steps) = (get(params, 0) as usize, get(params, STEPS) as usize);
    let asked = |params: &[u8], first: usize, size: usize, asked: usize, known: u8| {
        asked <= 255 && (0..asked).all(|i| get(params, first + i * size) < u32::from(known))
    };
    if !asked(params, 4, 16, ranges, clocks.range_count)
        || !asked(params, STEPS + 4, STEP, steps, clocks.step_count)
    {
        return status::INVALID_ARGUMENT;
    }
    for at in (0..ranges).map(|i| 4 + i * 16) {
        let Some(range) = clocks.ranges.get(get(params, at) as usize) else {
            return status::INVALID_ARGUMENT;
        };
        let (pstate, domain) = match range.pstate {
            0 => (0x1_0000, 0),
            // The VBIOS counts from P15.
            byte => (1 << (15 - (byte & 15)), GPC2CLK),
        };
        put(params, at + 4, pstate);
        put(params, at + 8, domain);
        put(
            params,
            at + 12,
            u32::from(range.last) << 8 | u32::from(range.first),
        );
    }
    for at in (0..steps).map(|i| STEPS + 4 + i * STEP) {
        let Some(step) = clocks.steps.get(get(params, at) as usize) else {
            return status::INVALID_ARGUMENT;
        };
        let stride = match step.stride {
            1 => 1,
            mhz => u32::from(mhz) * 1000,
        };
        put(params, at + 4, u32::from(step.mhz) * 1000);
        put(params, at + 8, stride);
        put(params, at + 12, u32::from(step.kind));
        put(params, at + 16, 1);
        zero_slice(&mut params[at + 20..at + STEP]);
    }
    status::OK
}

/// `0x20809029` (`_nv057515rm`): no clock offsets. Stock writes only byte 0.
pub fn clock_offsets(params: &mut [u8]) -> NvStatus {
    let Some(first) = params.first_mut() else {
        return status::INVALID_PARAM_STRUCT;
    };
    *first = 0xff;
    status::OK
}

#[cfg(test)]
#[path = "gm107_clocks_tests.rs"]
pub(crate) mod tests;
