//! Request layout for the GP107 single-rail FLL transition.

use super::{
    gp107_clock_domains::ClockDomains,
    gp107_clock_fll::{self, LUT_POINTS},
    gp107_clock_points::{evaluated_point, VfPair},
    gp107_clock_programs::ClockPrograms,
    gp107_clock_pstate::{ClockBounds, ClockPstates},
    gp10x_mclk_p0::PCI_ID_TESLA_P40,
};
use nv_rs_abi::NvStatus;

pub const REQUEST_BYTES: usize = 0xd8;

pub const GPC2CLK: u32 = 0x1000;
pub const XBAR2CLK: u32 = 0x4000;
pub const SYS2CLK: u32 = 0x8000;
const GPC_DOMAIN: u8 = 0;
const XBAR_DOMAIN: u8 = 1;
const MEMORY_DOMAIN: u8 = 2;
const SYS_DOMAIN: u8 = 3;
const VIDEO_DOMAIN: u8 = 7;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LogicRail {
    pub target_uv: u32,
    pub minimum_uv: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FllClocks {
    pub gpc_khz: u32,
    pub xbar_khz: u32,
    pub sys_khz: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OperatingPoint {
    pub clocks: FllClocks,
    pub rail: LogicRail,
}

/// Which VBIOS VPState 2.0 base-clock row anchors the rated operating point.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BoostAnchor {
    /// Prefer the second row (`turbo_boost_clock`) when present, else fall back to `boost_clock`.
    /// Used on GTX 1080 Ti (and GP107, which has no turbo row).
    TurboOrBase,
    /// Anchor on the first row (`boost_clock`) even when `turbo_boost_clock` is present.
    /// Used on Tesla P40, where `turbo_boost_clock` (3060 MHz GPC2) sits on the P0 ceiling (3062 MHz).
    BaseOnly,
}

#[derive(Clone, Copy)]
pub enum VoltageAction {
    Validate,
    Set,
}

fn write_u32(out: &mut [u8], offset: usize, value: u32) {
    for (destination, byte) in out[offset..offset + 4].iter_mut().zip(value.to_le_bytes()) {
        *destination = core::hint::black_box(byte);
    }
}

fn initialize(out: &mut [u8; REQUEST_BYTES], unit: u8, function: u8) {
    let zero = core::hint::black_box(0);
    for byte in &mut out[..] {
        *byte = core::hint::black_box(zero);
    }
    out[1] = unit;
    out[2] = function;
}

impl LogicRail {
    fn validate(self) -> Result<(), NvStatus> {
        if self.minimum_uv == 0 || self.target_uv < self.minimum_uv {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        Ok(())
    }

    fn write_record(self, out: &mut [u8], start: usize) {
        // The board has one logic rail at index zero.
        write_u32(out, start + 4, self.target_uv);
        write_u32(out, start + 8, self.minimum_uv);
    }

    /// The validation and apply RPCs use the same single-rail policy list.
    pub fn voltage_request(
        self,
        action: VoltageAction,
        out: &mut [u8; REQUEST_BYTES],
    ) -> Result<(), NvStatus> {
        self.validate()?;
        let function = match action {
            VoltageAction::Validate => 5,
            VoltageAction::Set => 2,
        };
        initialize(out, 0x0e, function);
        out[0x10] = 1; // Single-rail voltage policy client.
        out[0x14] = 1; // Active rail count.
        self.write_record(out, 0x18);
        for index in 1..8 {
            out[0x18 + index * 0x18] = u8::MAX;
        }
        Ok(())
    }
}

impl FllClocks {
    /// The three FLLs are programmed in opposite orders on up and down passes.
    pub fn clock_request(
        self,
        rail: LogicRail,
        ascending: bool,
        out: &mut [u8; REQUEST_BYTES],
    ) -> Result<(), NvStatus> {
        rail.validate()?;
        if self.gpc_khz == 0 || self.xbar_khz == 0 || self.sys_khz == 0 {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        initialize(out, 0x0d, 0x0b);
        out[0x10] = 3;
        let (gpc, sys) = if ascending { (0, 2) } else { (2, 0) };
        for (slot, domain, khz) in [
            (gpc, GPC2CLK, self.gpc_khz),
            (1, XBAR2CLK, self.xbar_khz),
            (sys, SYS2CLK, self.sys_khz),
        ] {
            let start = 0x14 + slot * 12;
            write_u32(out, start, domain);
            write_u32(out, start + 4, khz);
        }
        out[0xa4] = 1;
        rail.write_record(out, 0xa8);
        Ok(())
    }
}

fn point_at_or_above(
    domains: &ClockDomains<'_>,
    programs: &ClockPrograms<'_>,
    status: &[u8],
    domain_index: u8,
    requested_mhz: u16,
) -> Result<(u8, VfPair), NvStatus> {
    let (first, last) = domains
        .domains()
        .find(|domain| domain.index == domain_index)
        .and_then(|domain| domain.program_range)
        .ok_or(NvStatus::NOT_SUPPORTED)?;
    let mut chosen = None;
    programs.visit_vf_programs(domains, LUT_POINTS, |program| {
        if !(first..=last).contains(&program.program_index) {
            return Ok(());
        }
        for index in program.first..=program.last {
            let point = evaluated_point(status, usize::from(index))?;
            if point.frequency_mhz >= requested_mhz
                && chosen.is_none_or(|(_, old): (u8, VfPair)| {
                    (point.frequency_mhz, point.voltage_uv) < (old.frequency_mhz, old.voltage_uv)
                })
            {
                chosen = Some((program.program_index, point));
            }
        }
        Ok(())
    })?;
    chosen.ok_or(NvStatus::NOT_SUPPORTED)
}

/// Pick the highest evaluated point on a domain at or below `ceiling_mhz` (and at or above
/// `floor_mhz`), breaking ties by lower voltage. Used as a safe ceiling fallback for the P40
/// static boost when the live VFE curve has no point in the requested..ceiling window.
fn point_at_or_below(
    domains: &ClockDomains<'_>,
    programs: &ClockPrograms<'_>,
    status: &[u8],
    domain_index: u8,
    ceiling_mhz: u16,
    floor_mhz: u16,
) -> Result<(u8, VfPair), NvStatus> {
    let (first, last) = domains
        .domains()
        .find(|domain| domain.index == domain_index)
        .and_then(|domain| domain.program_range)
        .ok_or(NvStatus::NOT_SUPPORTED)?;
    let mut chosen = None;
    programs.visit_vf_programs(domains, LUT_POINTS, |program| {
        if !(first..=last).contains(&program.program_index) {
            return Ok(());
        }
        for index in program.first..=program.last {
            let point = evaluated_point(status, usize::from(index))?;
            if point.frequency_mhz <= ceiling_mhz
                && point.frequency_mhz >= floor_mhz
                && chosen.is_none_or(|(_, old): (u8, VfPair)| {
                    point.frequency_mhz > old.frequency_mhz
                        || (point.frequency_mhz == old.frequency_mhz
                            && point.voltage_uv < old.voltage_uv)
                })
            {
                chosen = Some((program.program_index, point));
            }
        }
        Ok(())
    })?;
    chosen.ok_or(NvStatus::NOT_SUPPORTED)
}

pub(crate) fn slave_frequency(
    fll: &[u8],
    mask: u32,
    master_mhz: u16,
    ratio: u8,
    bounds: ClockBounds,
) -> Result<u32, NvStatus> {
    let ratio_mhz = u32::from(master_mhz) * u32::from(ratio) / 100;
    let target = ratio_mhz.clamp(u32::from(bounds.min_mhz), u32::from(bounds.max_mhz));
    let frequency = gp107_clock_fll::frequency_scale(fll, mask, None)?.round_down(target as u16);
    if frequency == 0
        || !(u32::from(bounds.min_mhz)..=u32::from(bounds.max_mhz)).contains(&frequency)
    {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    Ok(frequency * 1000)
}

/// Derive GP107/GP102's active FLL target using the board's boost request and
/// the actual signed-firmware results, preferring `turbo_boost_clock` when present.
/// This does not program a clock.
/// Which VPState row the rated point comes from, per board.
///
/// On the GTX 1080 Ti the second row (turbo) is the right anchor. On the Tesla P40 the second row
/// sits on the ceiling, so the rated point must come from row 0 (`boost_clock`), which matches
/// stock's 1303 MHz default application clock and 1531 MHz maximum. Evidence: the P40 owner's
/// BPMP/PROM analysis and on-card runs in the #530 thread (2026-12-05/06).
pub const fn boost_anchor_for_pci_id(pci_id: u32) -> BoostAnchor {
    match pci_id {
        PCI_ID_TESLA_P40 => BoostAnchor::BaseOnly,
        _ => BoostAnchor::TurboOrBase,
    }
}

/// Tesla P40 opt-in static SM boost request (MHz). Selecting TurboOrBase picks the VBIOS
/// `turbo_boost_clock` row (3060 MHz GPC2 -> 3062 MHz = 1531 MHz SM).
pub const P40_STATIC_SM_MHZ: u32 = 1531;
/// Tesla P40 P0 GPC2 ceiling (3062 MHz GPC2 = 1531 MHz SM); the static request is refused above it.
pub const P40_MAX_GPC2_KHZ: u32 = 3_062_000;
/// Static P40 boost voltage ceiling: the VBIOS turbo row's VF point targets 875,000 uV;
/// the static request is refused if its operating point asks for more.
pub const P40_STATIC_MAX_UV: u32 = 875_000;

/// Board BoostAnchor with the opt-in static SM boost request.
///
/// Only the exact [`P40_STATIC_SM_MHZ`] selects `TurboOrBase` on `10de:1b38`; 0 and any other
/// value keep the board default (`BaseOnly` for the P40, `TurboOrBase` elsewhere).
pub const fn boost_anchor_for_board(pci_id: u32, p40_static_sm_mhz: u32) -> BoostAnchor {
    if pci_id == PCI_ID_TESLA_P40 && p40_static_sm_mhz == P40_STATIC_SM_MHZ {
        BoostAnchor::TurboOrBase
    } else {
        boost_anchor_for_pci_id(pci_id)
    }
}

pub fn boost_operating_point(
    rom: &[u8],
    fll: &[u8],
    status: &[u8],
) -> Result<OperatingPoint, NvStatus> {
    boost_operating_point_with_anchor(rom, fll, status, BoostAnchor::TurboOrBase)
}

/// Derive the active FLL target using an explicit per-board VPState anchor selection.
/// This does not program a clock.
pub fn boost_operating_point_with_anchor(
    rom: &[u8],
    fll: &[u8],
    status: &[u8],
    anchor: BoostAnchor,
) -> Result<OperatingPoint, NvStatus> {
    boost_operating_point_diag(rom, fll, status, anchor).map_err(|(status, _stage)| status)
}

/// Same as [`boost_operating_point_with_anchor`], adding a stage code on refusal
/// (1 pstates, 2 boost row, 3 state, 4 domains, 5 programs, 6 requested, 7 range,
/// 8 gpc point, 9 gpc ceiling, 10 memory point, 11 video point, 12 xbar, 13 sys).
pub fn boost_operating_point_diag(
    rom: &[u8],
    fll: &[u8],
    status: &[u8],
    anchor: BoostAnchor,
) -> Result<OperatingPoint, (NvStatus, u8)> {
    boost_operating_point_inner(rom, fll, status, anchor, false)
}

/// Tesla P40 opt-in static SM boost selection. When the live VFE curve has no GPC point in
/// `[requested, gpc.max_mhz]` (observed warm curve: 3037 MHz at 875 mV then 3088 MHz at
/// 881.25 mV with a 3062 MHz ceiling), select the highest GPC point at or below the P0 ceiling
/// instead of refusing the whole boost start. If that floor sits on the 875 mV cap and the
/// 3062 MHz ceiling is within the same half VFE step (the cold curve evaluates 3062 MHz at
/// 875 mV), recover the ceiling point within the cap. The resulting point is still subject to
/// the P40 ceiling checks in the PMU operating-point gate.
pub fn boost_operating_point_p40_static_diag(
    rom: &[u8],
    fll: &[u8],
    status: &[u8],
) -> Result<OperatingPoint, (NvStatus, u8)> {
    boost_operating_point_inner(rom, fll, status, BoostAnchor::TurboOrBase, true)
}

fn boost_operating_point_inner(
    rom: &[u8],
    fll: &[u8],
    status: &[u8],
    anchor: BoostAnchor,
    ceiling_fallback: bool,
) -> Result<OperatingPoint, (NvStatus, u8)> {
    let pstates = ClockPstates::from_rom(rom).map_err(|e| (e, 1))?;
    let boost = match anchor {
        BoostAnchor::TurboOrBase => pstates
            .turbo_boost_clock(0)
            .or_else(|| pstates.boost_clock(0)),
        BoostAnchor::BaseOnly => pstates.boost_clock(0),
    }
    .ok_or((NvStatus::NOT_SUPPORTED, 2))?;
    let active = pstates
        .state_by_id(boost.pstate_id)
        .ok_or((NvStatus::NOT_SUPPORTED, 3))?;
    let domains = ClockDomains::from_rom(rom).map_err(|e| (e, 4))?;
    let programs = ClockPrograms::from_rom(rom).map_err(|e| (e, 5))?;
    let gpc = active.clocks[usize::from(GPC_DOMAIN)];
    let requested_mhz =
        u16::try_from(boost.frequency_mhz).map_err(|_| (NvStatus::NOT_SUPPORTED, 6))?;
    if !(gpc.min_mhz..=gpc.max_mhz).contains(&requested_mhz) {
        return Err((NvStatus::NOT_SUPPORTED, 7));
    }
    let gpc_point =
        point_at_or_above(&domains, &programs, status, GPC_DOMAIN, requested_mhz)
            .map_err(|e| (e, 8))?;
    let gpc_point = if gpc_point.1.frequency_mhz > gpc.max_mhz {
        if ceiling_fallback {
            let floor = point_at_or_below(
                &domains,
                &programs,
                status,
                GPC_DOMAIN,
                gpc.max_mhz,
                gpc.min_mhz,
            )
            .map_err(|e| (e, 9))?;
            // The live VFE curve is temperature-dependent: at <=36 C the 875 mV
            // point evaluates to 3062 MHz, while at >=37 C it drops to 3037 MHz
            // and the next point is 3088 MHz at 881.25 mV (above the P40 static
            // voltage ceiling). Stock keeps the cold-evaluated 3062 MHz point.
            // Recover the VBIOS P0 ceiling within the 875 mV cap only when the
            // next VFE point is close enough (at most the same half-step) and
            // the floor sits on the voltage cap; otherwise keep the safe floor.
            let target_mhz = gpc.max_mhz;
            let target_khz = u32::from(target_mhz) * 1000;
            let floor_mhz = u32::from(floor.1.frequency_mhz);
            let above_mhz = u32::from(gpc_point.1.frequency_mhz);
            let within_half_step = target_mhz >= requested_mhz
                && target_khz <= P40_MAX_GPC2_KHZ
                && u32::from(target_mhz) >= floor_mhz
                && u32::from(target_mhz) - floor_mhz <= above_mhz - u32::from(target_mhz);
            if floor.1.voltage_uv == P40_STATIC_MAX_UV
                && floor.1.frequency_mhz < requested_mhz
                && within_half_step
            {
                (
                    floor.0,
                    VfPair {
                        frequency_mhz: target_mhz,
                        voltage_uv: floor.1.voltage_uv,
                    },
                )
            } else {
                floor
            }
        } else {
            return Err((NvStatus::NOT_SUPPORTED, 9));
        }
    } else {
        gpc_point
    };
    // The logic-rail floor also covers the independent video and memory
    // clock programs in NVIDIA's GP107 active descriptor.
    let memory = active.clocks[usize::from(MEMORY_DOMAIN)].nominal_mhz;
    let video = active.clocks[usize::from(VIDEO_DOMAIN)].max_mhz;
    let memory_point = point_at_or_above(&domains, &programs, status, MEMORY_DOMAIN, memory)
        .map_err(|e| (e, 10))?;
    let video_point = point_at_or_above(&domains, &programs, status, VIDEO_DOMAIN, video)
        .map_err(|e| (e, 11))?;
    let slave = |domain, mask| {
        let master_index = domains
            .domains()
            .find(|entry| entry.index == domain)
            .and_then(|entry| entry.master_index)
            .ok_or((NvStatus::NOT_SUPPORTED, 12u8))?;
        let (master, point) = match master_index {
            GPC_DOMAIN => gpc_point,
            MEMORY_DOMAIN => memory_point,
            VIDEO_DOMAIN => video_point,
            _ => return Err((NvStatus::NOT_SUPPORTED, 12)),
        };
        let ratio = programs
            .slave_ratio(master, domain)
            .ok_or((NvStatus::NOT_SUPPORTED, 12))?;
        slave_frequency(
            fll,
            mask,
            point.frequency_mhz,
            ratio,
            active.clocks[usize::from(domain)],
        )
        .map_err(|e| (e, 12))
    };
    let clocks = FllClocks {
        gpc_khz: u32::from(gpc_point.1.frequency_mhz) * 1000,
        xbar_khz: slave(XBAR_DOMAIN, XBAR2CLK)?,
        sys_khz: slave(SYS_DOMAIN, SYS2CLK).map_err(|(e, _)| (e, 13))?,
    };
    let minimum_uv = memory_point.1.voltage_uv.max(video_point.1.voltage_uv);
    let rail = LogicRail {
        target_uv: gpc_point.1.voltage_uv.max(minimum_uv),
        minimum_uv,
    };
    Ok(OperatingPoint { clocks, rail })
}

/// Restore FLL clocks and logic-rail voltage independently so a failed clock
/// restore never skips voltage restoration. Returns the first error seen.
pub fn restore_clock_and_voltage<C, F, V>(
    ctx: &mut C,
    clock_changed: &mut bool,
    voltage_changed: &mut bool,
    restore_clocks: F,
    restore_voltage: V,
) -> Result<(), NvStatus>
where
    F: FnOnce(&mut C) -> Result<(), NvStatus>,
    V: FnOnce(&mut C) -> Result<(), NvStatus>,
{
    let clock_err = if *clock_changed {
        match restore_clocks(ctx) {
            Ok(()) => {
                *clock_changed = false;
                None
            }
            Err(err) => Some(err),
        }
    } else {
        None
    };
    let voltage_err = if *voltage_changed {
        match restore_voltage(ctx) {
            Ok(()) => {
                *voltage_changed = false;
                None
            }
            Err(err) => Some(err),
        }
    } else {
        None
    };
    match clock_err.or(voltage_err) {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use crate::gpu::rom_bit;

    #[test]
    fn gpc_slave_rejects_unrepresentable_pstate_limits() {
        let mut fll = [0; gp107_clock_fll::GROUP_BYTES];
        fll[..3].copy_from_slice(&[1, 1, 4]);
        let xbar = &mut fll[0x30..0x70];
        xbar[0] = 1;
        xbar[5] = 16;
        xbar[0xa..0xc].copy_from_slice(&405u16.to_le_bytes());
        xbar[0xc] = 1;
        xbar[0x10..0x14].copy_from_slice(&XBAR2CLK.to_le_bytes());

        for (min_mhz, max_mhz, expected) in [
            (1, 10, Err(NvStatus::NOT_SUPPORTED)),
            (0, 10, Err(NvStatus::NOT_SUPPORTED)),
            (26, 49, Err(NvStatus::NOT_SUPPORTED)),
            (25, 40, Ok(25_000)),
        ] {
            let bounds = ClockBounds {
                nominal_mhz: min_mhz,
                min_mhz,
                max_mhz,
            };
            assert_eq!(slave_frequency(&fll, XBAR2CLK, 6, 100, bounds), expected);
        }
    }

    #[test]
    #[ignore = "requires GP107 transition requests from NVIDIA's driver"]
    fn gp107_clock_transition_matches_stock() {
        let fixture =
            std::path::PathBuf::from(std::env::var_os("GP107_STOCK_CLOCK_REQUESTS").unwrap());
        for (sequence, clocks, rail, ascending) in [
            (
                10,
                [278_000, 1_088_000, 1_088_000],
                [668_750, 668_750],
                false,
            ),
            (
                17,
                [2_430_000, 2_379_000, 2_176_000],
                [743_750, 706_250],
                true,
            ),
            (
                22,
                [1_215_000, 1_215_000, 1_215_000],
                [706_250, 706_250],
                false,
            ),
        ] {
            let clocks = FllClocks {
                gpc_khz: clocks[0],
                xbar_khz: clocks[1],
                sys_khz: clocks[2],
            };
            let rail = LogicRail {
                target_uv: rail[0],
                minimum_uv: rail[1],
            };
            let mut packet = [0u8; REQUEST_BYTES];
            rail.voltage_request(VoltageAction::Validate, &mut packet)
                .unwrap();
            assert_eq!(
                packet.as_slice(),
                std::fs::read(fixture.join(std::format!("rpc-{sequence:03}-0e-05.bin"))).unwrap(),
            );
            let set_number = sequence + if ascending { 2 } else { 1 };
            rail.voltage_request(VoltageAction::Set, &mut packet)
                .unwrap();
            assert_eq!(
                packet.as_slice(),
                std::fs::read(fixture.join(std::format!("rpc-{set_number:03}-0e-02.bin"))).unwrap(),
            );
            let clock_number = sequence + if ascending { 1 } else { 2 };
            clocks.clock_request(rail, ascending, &mut packet).unwrap();
            assert_eq!(
                packet.as_slice(),
                std::fs::read(fixture.join(std::format!("rpc-{clock_number:03}-0d-0b.bin")))
                    .unwrap(),
            );
        }
    }

    #[test]
    #[ignore = "requires the board ROM, the NVIDIA FLL group, and evaluated clock fixture"]
    fn gp107_boost_operating_point_matches_stock() {
        let file = |name| std::fs::read(std::env::var_os(name).unwrap()).unwrap();
        let mut rom = file("GP107_BOARD_ROM");
        let status = file("GP107_STOCK_VF_STATUS");
        let groups =
            std::path::PathBuf::from(std::env::var_os("GP107_STOCK_BOARD_GROUPS").unwrap());
        let fll = std::fs::read(groups.join("group_0d_04_07ebc0.bin")).unwrap();
        let point = boost_operating_point(&rom, &fll, &status).unwrap();
        let requests =
            std::path::PathBuf::from(std::env::var_os("GP107_STOCK_CLOCK_REQUESTS").unwrap());
        let expected = std::fs::read(requests.join("rpc-018-0d-0b.bin")).unwrap();
        let mut actual = [0; REQUEST_BYTES];
        point
            .clocks
            .clock_request(point.rail, true, &mut actual)
            .unwrap();
        assert_eq!(actual.as_slice(), expected);

        let bit = rom_bit::locate(&rom, 0).unwrap();
        let token = rom_bit::find_bit_token(&rom, bit.offset, rom_bit::BitTokenId::Clock)
            .unwrap()
            .unwrap();
        let tables = rom_bit::parse_bit_clock_ptrs(&rom, &token).unwrap();
        // VBIOS clock table v0x10 has 7 header bytes and 9 bytes per domain.
        let xbar_master = tables.clocks_table_ptr as usize + 7 + usize::from(XBAR_DOMAIN) * 9 + 3;
        rom[xbar_master] = MEMORY_DOMAIN;
        assert_eq!(
            boost_operating_point(&rom, &fll, &status),
            Err(NvStatus::NOT_SUPPORTED)
        );

        let memory = active_memory_point(&rom, &status);
        // The clock-program table has an 8-byte header and 27-byte entries.
        let program = tables.clock_programming_ptr as usize + 8 + usize::from(memory.0) * 27;
        rom[program] &= 0xf0; // VBIOS usage 0 is a ratio master.
        let ratio = program + 13;
        let memory_ratio = 60;
        rom[ratio..ratio + 3].copy_from_slice(&[XBAR_DOMAIN, memory_ratio, 0]);
        let updated = boost_operating_point(&rom, &fll, &status).unwrap();
        assert_ne!(updated.clocks.xbar_khz, point.clocks.xbar_khz);
        assert_eq!(updated.clocks.gpc_khz, point.clocks.gpc_khz);
        assert_eq!(updated.clocks.sys_khz, point.clocks.sys_khz);
        let scale = gp107_clock_fll::frequency_scale(&fll, XBAR2CLK, None).unwrap();
        assert_eq!(
            updated.clocks.xbar_khz,
            1000 * scale.round_down(
                (u32::from(memory.1.frequency_mhz) * u32::from(memory_ratio) / 100) as u16
            )
        );
    }

    fn active_memory_point(rom: &[u8], status: &[u8]) -> (u8, VfPair) {
        let pstates = ClockPstates::from_rom(rom).unwrap();
        let active = pstates
            .state_by_id(pstates.boost_clock(0).unwrap().pstate_id)
            .unwrap();
        point_at_or_above(
            &ClockDomains::from_rom(rom).unwrap(),
            &ClockPrograms::from_rom(rom).unwrap(),
            status,
            MEMORY_DOMAIN,
            active.clocks[usize::from(MEMORY_DOMAIN)].nominal_mhz,
        )
        .unwrap()
    }

    #[test]
    fn restore_attempts_voltage_even_when_fll_restore_fails() {
        let mut log = std::vec::Vec::new();
        let mut clock_changed = true;
        let mut voltage_changed = true;
        let fll_err = NvStatus(0x65);
        let result = restore_clock_and_voltage(
            &mut log,
            &mut clock_changed,
            &mut voltage_changed,
            |log| {
                log.push("fll");
                Err(fll_err)
            },
            |log| {
                log.push("volt");
                Ok(())
            },
        );
        assert_eq!(result, Err(fll_err));
        assert_eq!(log, std::vec!["fll", "volt"]);
        assert!(clock_changed);
        assert!(!voltage_changed);
    }

    #[test]
    fn restore_propagates_first_error_when_both_fail_and_clears_on_success() {
        let mut log = std::vec::Vec::new();
        let mut clock_changed = true;
        let mut voltage_changed = true;
        let fll_err = NvStatus(0x65);
        let volt_err = NvStatus(0x40);
        let result = restore_clock_and_voltage(
            &mut log,
            &mut clock_changed,
            &mut voltage_changed,
            |log| {
                log.push("fll");
                Err(fll_err)
            },
            |log| {
                log.push("volt");
                Err(volt_err)
            },
        );
        assert_eq!(result, Err(fll_err));
        assert_eq!(log, std::vec!["fll", "volt"]);
        assert!(clock_changed);
        assert!(voltage_changed);

        log.clear();
        let ok = restore_clock_and_voltage(
            &mut log,
            &mut clock_changed,
            &mut voltage_changed,
            |log| {
                log.push("fll");
                Ok(())
            },
            |log| {
                log.push("volt");
                Ok(())
            },
        );
        assert_eq!(ok, Ok(()));
        assert_eq!(log, std::vec!["fll", "volt"]);
        assert!(!clock_changed);
        assert!(!voltage_changed);

        // Voltage-only dirty (e.g. failure during raise before FLL write) skips FLL restore.
        log.clear();
        voltage_changed = true;
        assert_eq!(
            restore_clock_and_voltage(
                &mut log,
                &mut clock_changed,
                &mut voltage_changed,
                |log| {
                    log.push("fll");
                    Ok(())
                },
                |log| {
                    log.push("volt");
                    Ok(())
                },
            ),
            Ok(())
        );
        assert_eq!(log, std::vec!["volt"]);
        assert!(!voltage_changed);

        log.clear();
        assert_eq!(
            restore_clock_and_voltage(
                &mut log,
                &mut clock_changed,
                &mut voltage_changed,
                |log| {
                    log.push("fll");
                    Ok(())
                },
                |log| {
                    log.push("volt");
                    Ok(())
                },
            ),
            Ok(())
        );
        assert!(log.is_empty());
    }

    #[test]
    fn p40_anchor_selects_first_base_clock_row_without_affecting_turbo_path() {
        let mut rom = std::vec![0u8; 0x1000];
        let bit = 0x100usize;
        rom[bit..bit + 6].copy_from_slice(b"\xff\xb8BIT\x00");
        rom[bit + 6..bit + 8].copy_from_slice(&0x0100u16.to_le_bytes());
        rom[bit + 8] = 12;
        rom[bit + 9] = 6;
        rom[bit + 10] = 2;
        let sum = rom[bit..bit + 11]
            .iter()
            .fold(0u8, |acc, &b| acc.wrapping_add(b));
        rom[bit + 11] = 0u8.wrapping_sub(sum);

        // Token 'P' v2 @ 0x200, Token 'C' v2 @ 0x260.
        let t0 = bit + 12;
        rom[t0] = b'P';
        rom[t0 + 1] = 2;
        rom[t0 + 2..t0 + 4].copy_from_slice(&0x40u16.to_le_bytes());
        rom[t0 + 4..t0 + 6].copy_from_slice(&0x0200u16.to_le_bytes());
        let t1 = t0 + 6;
        rom[t1] = b'C';
        rom[t1 + 1] = 2;
        rom[t1 + 2..t1 + 4].copy_from_slice(&0x20u16.to_le_bytes());
        rom[t1 + 4..t1 + 6].copy_from_slice(&0x0260u16.to_le_bytes());

        // PState 5.0 @ 0x300 (P8 initial + P0 from Tesla P40 PROM 86.02.23.00.01).
        rom[0x200..0x204].copy_from_slice(&0x0300u32.to_le_bytes());
        rom[0x238..0x23c].copy_from_slice(&0x0480u32.to_le_bytes());
        rom[0x300..0x30a].copy_from_slice(&[0x50, 10, 3, 2, 6, 9, 0, 7, 0, 5]);
        rom[0x30a] = 7; // P8
        rom[0x30a + (3 + 9 * 6)] = 15; // P0
        let mut write_ps_dom = |slot: usize, dom: usize, nom: u16, mn: u16, mx: u16| {
            let co = 0x30a + slot * (3 + 9 * 6) + 3 + dom * 6;
            rom[co..co + 2].copy_from_slice(&nom.to_le_bytes());
            let lim = u32::from(mn) | (u32::from(mx) << 14);
            rom[co + 2..co + 6].copy_from_slice(&lim.to_le_bytes());
        };
        for d in 0..9 {
            write_ps_dom(0, d, 1088, 1088, 1088);
            write_ps_dom(1, d, 1088, 1088, 3062);
        }
        // P8 memory 405 MHz; P0 GPC2 1088/1139/3062, XBAR2 1417/1417/2986, MCLK 3615, SYS2 1316/1316/2759, video 1325, PCIe 3.
        write_ps_dom(0, 2, 405, 405, 405);
        write_ps_dom(1, 0, 1139, 1088, 3062);
        write_ps_dom(1, 1, 1417, 1417, 2986);
        write_ps_dom(1, 2, 3615, 3615, 3615);
        write_ps_dom(1, 3, 1316, 1316, 2759);
        write_ps_dom(1, 7, 1325, 405, 1325);
        write_ps_dom(1, 8, 3, 3, 3);

        // VPState 2.0 @ 0x480: row 0 = boost_clock (2604 GPC2), row 1 = turbo_boost_clock (3060 GPC2).
        rom[0x480..0x490].copy_from_slice(&[
            0x20, 0x10, 1, 2, 4, 10, 0, 1, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        ]);
        rom[0x490] = 15;
        rom[0x493..0x495].copy_from_slice(&(2604u16 / 4).to_le_bytes());
        let row1 = 0x490 + 41;
        rom[row1] = 15;
        rom[row1 + 3..row1 + 5].copy_from_slice(&(3060u16 / 4).to_le_bytes());

        // ClockDomains @ 0x600, ClockPrograms @ 0x680, FLL @ 0x800.
        rom[0x268..0x26c].copy_from_slice(&0x0600u32.to_le_bytes());
        rom[0x26c..0x270].copy_from_slice(&0x0680u32.to_le_bytes());
        rom[0x270..0x274].copy_from_slice(&0x0800u32.to_le_bytes());
        rom[0x600..0x607].copy_from_slice(&[0x10, 7, 9, 9, 2, 0xe8, 0x03]);
        for (i, (usage, prog, master)) in [
            (1u8, 0u8, 0u8), // 0 GPC2 -> prog 0 (FLL master)
            (2, 3, 0),       // 1 XBAR2 -> prog 3 (FLL slave, master 0)
            (1, 1, 0),       // 2 MCLK -> prog 1 (PLL master)
            (2, 4, 0),       // 3 SYS2 -> prog 4 (FLL slave, master 0)
            (2, 3, 7),
            (0, 0, 0),
            (0, 0, 0),
            (1, 2, 0), // 7 video -> prog 2 (PLL master)
            (2, 3, 2),
        ]
        .into_iter()
        .enumerate()
        {
            let o = 0x607 + i * 9;
            rom[o] = usage;
            rom[o + 1] = prog;
            rom[o + 2] = prog;
            rom[o + 3] = master;
        }

        // ClockPrograms @ 0x680: 5 rows including P40 FLL bytes 5..13 (`20 a1 07 00 2e 00 00 00`).
        let p40_fll_tail = [0x20u8, 0xa1, 0x07, 0x00, 0x2e, 0x00, 0x00, 0x00];
        rom[0x680..0x688].copy_from_slice(&[0x10, 8, 13, 5, 3, 4, 2, 1]);
        // prog 0: GPC master-ratio FLL (3822 MHz, XBAR 97%, SYS 90%)
        let p0 = 0x688usize;
        rom[p0] = 0xa0;
        rom[p0 + 1..p0 + 3].copy_from_slice(&3822u16.to_le_bytes());
        rom[p0 + 5..p0 + 13].copy_from_slice(&p40_fll_tail);
        rom[p0 + 13..p0 + 16].copy_from_slice(&[1, 97, 0]);
        rom[p0 + 16..p0 + 19].copy_from_slice(&[3, 90, 0]);
        rom[p0 + 19..p0 + 25].fill(0xff);
        rom[p0 + 25..p0 + 27].copy_from_slice(&[0x07, 0x4a]);
        // prog 1: MCLK PLL 3615 MHz
        let p1 = p0 + 27;
        rom[p1] = 0x81;
        rom[p1 + 1..p1 + 3].copy_from_slice(&3615u16.to_le_bytes());
        rom[p1 + 13..p1 + 25].fill(0xff);
        rom[p1 + 25..p1 + 27].copy_from_slice(&[0x33, 0xff]);
        // prog 2: video PLL 1325 MHz
        let p2 = p0 + 2 * 27;
        rom[p2] = 0x01;
        rom[p2 + 1..p2 + 3].copy_from_slice(&1325u16.to_le_bytes());
        rom[p2 + 13..p2 + 25].fill(0xff);
        rom[p2 + 25..p2 + 27].copy_from_slice(&[0x2e, 0xff]);
        // prog 3/4: XBAR/SYS slave FLL with P40 bytes 5..13
        for (idx, max_mhz) in [(3usize, 3695u16), (4, 3417)] {
            let ps = p0 + idx * 27;
            rom[ps] = 0x22;
            rom[ps + 1..ps + 3].copy_from_slice(&max_mhz.to_le_bytes());
            rom[ps + 5..ps + 13].copy_from_slice(&p40_fll_tail);
            rom[ps + 13..ps + 27].fill(0xff);
        }

        // FLL @ 0x800: GPC, SYS, XBAR controllers (ref=405, div=16).
        rom[0x800..0x806].copy_from_slice(&[0x10, 6, 15, 3, 0, 0]);
        for (slot, (dom, id)) in [(0u8, 3u8), (3, 0), (1, 2)].into_iter().enumerate() {
            let o = 0x806 + slot * 15;
            rom[o] = 1;
            rom[o + 1] = dom;
            rom[o + 2] = id;
            rom[o + 3] = 0x29;
            rom[o + 6] = 6;
            rom[o + 7] = 16;
            rom[o + 11..o + 13].copy_from_slice(&405u16.to_le_bytes());
        }

        let domains = ClockDomains::from_rom(&rom).unwrap();
        let mut fll = std::vec![0u8; gp107_clock_fll::GROUP_BYTES];
        gp107_clock_fll::serialize_group(&rom, &domains, &mut fll).unwrap();

        // Evaluated VF status: 80 GPC FLL points (1088..3062 MHz) + 1 MCLK (3615) + 1 video (1325).
        let mut status = std::vec![0u8; super::super::gp107_clock_points::STATUS_BYTES];
        status[0] = 5;
        status[1] = 0xff;
        status[2] = 5;
        let total = usize::from(LUT_POINTS) + 2;
        status[4..6].copy_from_slice(&(total as u16).to_le_bytes());
        for i in 0..usize::from(LUT_POINTS) {
            status[8 + i / 8] |= 1 << (i % 8);
            let off = 0x110 + i * 0xa0;
            status[off] = 3;
            let uv = 650_000u32 + (i as u32) * 6_250;
            let mhz = (1088u32 + (i as u32) * 25).min(3062) as u16;
            status[off + 12..off + 14].copy_from_slice(&mhz.to_le_bytes());
            status[off + 16..off + 20].copy_from_slice(&uv.to_le_bytes());
        }
        // Index 80: MCLK 3615 MHz @ 775 mV; index 81: video 1325 MHz @ 750 mV.
        for (idx, mhz, uv) in [
            (usize::from(LUT_POINTS), 3615u16, 775_000u32),
            (usize::from(LUT_POINTS) + 1, 1325, 750_000),
        ] {
            status[8 + idx / 8] |= 1 << (idx % 8);
            let off = 0x110 + idx * 0xa0;
            status[off] = 2;
            status[off + 12..off + 14].copy_from_slice(&mhz.to_le_bytes());
            status[off + 16..off + 20].copy_from_slice(&uv.to_le_bytes());
        }

        let base_pt =
            boost_operating_point_with_anchor(&rom, &fll, &status, BoostAnchor::BaseOnly).unwrap();
        // Lowest point >= 2604 MHz on the 1088 + 25*i curve is i=61 -> 2613 MHz.
        assert_eq!(base_pt.clocks.gpc_khz, 2_613_000);
        assert_eq!(base_pt.rail.minimum_uv, 775_000);
        assert!(base_pt.clocks.xbar_khz <= 2_986_000);
        assert!(base_pt.clocks.sys_khz <= 2_759_000);

        // TurboOrBase (and default boost_operating_point) keeps selecting the second row (3060 MHz -> 3062 MHz).
        let turbo_pt =
            boost_operating_point_with_anchor(&rom, &fll, &status, BoostAnchor::TurboOrBase)
                .unwrap();
        assert_eq!(turbo_pt.clocks.gpc_khz, 3_062_000);
        assert_eq!(
            boost_operating_point(&rom, &fll, &status).unwrap(),
            turbo_pt
        );

        // Opt-in Tesla P40 static SM boost: only 1531 selects TurboOrBase; defaults stay unchanged.
        assert_eq!(
            boost_anchor_for_pci_id(PCI_ID_TESLA_P40),
            BoostAnchor::BaseOnly
        );
        assert_eq!(
            boost_anchor_for_board(PCI_ID_TESLA_P40, 0),
            BoostAnchor::BaseOnly
        );
        assert_eq!(
            boost_anchor_for_board(PCI_ID_TESLA_P40, 999),
            BoostAnchor::BaseOnly
        );
        let static_anchor = boost_anchor_for_board(PCI_ID_TESLA_P40, P40_STATIC_SM_MHZ);
        assert_eq!(static_anchor, BoostAnchor::TurboOrBase);
        let static_pt =
            boost_operating_point_with_anchor(&rom, &fll, &status, static_anchor).unwrap();
        assert_eq!(static_pt.clocks.gpc_khz, 3_062_000);
        assert!(static_pt.clocks.gpc_khz <= P40_MAX_GPC2_KHZ);

        // Simulate the warm VFE curve: the 3038 MHz/875 mV point is the highest
        // under the ceiling and the next point is 3088 MHz/881.25 mV. The strict
        // parser refuses stage 9; the P40 static selector recovers the VBIOS P0
        // ceiling 3062 MHz within the 875 mV cap (stock's cold-curve point).
        let mut shifted = status.clone();
        for i in 0..usize::from(LUT_POINTS) {
            let off = 0x110 + i * 0xa0;
            let mhz = (1088u32 + (i as u32) * 25).min(3062) as u16;
            if mhz == 3062 {
                shifted[off + 12..off + 14].copy_from_slice(&3088u16.to_le_bytes());
                shifted[off + 16..off + 20].copy_from_slice(&881_250u32.to_le_bytes());
            } else if mhz == 3038 {
                shifted[off + 16..off + 20].copy_from_slice(&875_000u32.to_le_bytes());
            }
        }
        assert_eq!(
            boost_operating_point_diag(&rom, &fll, &shifted, BoostAnchor::TurboOrBase),
            Err((NvStatus::NOT_SUPPORTED, 9))
        );
        let recovered = boost_operating_point_p40_static_diag(&rom, &fll, &shifted).unwrap();
        assert_eq!(recovered.clocks.gpc_khz, 3_062_000);
        assert!(recovered.clocks.gpc_khz <= P40_MAX_GPC2_KHZ);
        assert_eq!(recovered.rail.target_uv, 875_000);

        // If the floor point is well below the ceiling (more than half of the
        // next VFE step away), keep the safe floor instead of forcing 3062 MHz.
        let mut far = shifted.clone();
        for i in 0..usize::from(LUT_POINTS) {
            let off = 0x110 + i * 0xa0;
            let mhz = (1088u32 + (i as u32) * 25).min(3062) as u16;
            if mhz == 3013 || mhz == 3038 {
                far[off + 12..off + 14].copy_from_slice(&3012u16.to_le_bytes());
                far[off + 16..off + 20].copy_from_slice(&875_000u32.to_le_bytes());
            }
        }
        let safe_floor = boost_operating_point_p40_static_diag(&rom, &fll, &far).unwrap();
        assert_eq!(safe_floor.clocks.gpc_khz, 3_012_000);
        assert!(safe_floor.clocks.gpc_khz <= P40_MAX_GPC2_KHZ);
        assert_eq!(safe_floor.rail.target_uv, 875_000);
        // The P40-only parameter never changes a 1b06 anchor.
        assert_eq!(
            boost_anchor_for_board(0x1b06_10de, 0),
            BoostAnchor::TurboOrBase
        );
        assert_eq!(
            boost_anchor_for_board(0x1b06_10de, P40_STATIC_SM_MHZ),
            BoostAnchor::TurboOrBase
        );
    }
}
