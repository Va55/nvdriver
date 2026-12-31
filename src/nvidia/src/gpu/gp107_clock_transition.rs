//! Request layout for the GP107 single-rail FLL transition.

use super::{
    gp107_clock_domains::ClockDomains,
    gp107_clock_fll::{self, LUT_POINTS},
    gp107_clock_points::{evaluated_point_with_kind, VfPair},
    gp107_clock_programs::{ClockPrograms, VfSource},
    gp107_clock_pstate::{ClockBounds, ClockPstates},
    gp107_clock_vfe::ClockVfe,
    gp107_voltage::ThermalVid,
};
use crate::le;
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

#[derive(Clone, Copy)]
pub enum VoltageAction {
    Validate,
    Set,
}

fn initialize(out: &mut [u8; REQUEST_BYTES], unit: u8, function: u8) {
    le::idx::zero(&mut out[..]);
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

    /// Validate that both the floor and target voltages lie within the board's
    /// PWM regulator range and fall on exact representable PWM steps.
    pub fn validate_for(self, regulator: &ThermalVid) -> Result<(), NvStatus> {
        self.validate()?;
        let _ = regulator.expected_duty(self.minimum_uv)?;
        let _ = regulator.expected_duty(self.target_uv)?;
        Ok(())
    }

    fn write_record(self, out: &mut [u8], start: usize) {
        // The board has one logic rail at index zero.
        le::idx::put_u32(out, start + 4, self.target_uv);
        le::idx::put_u32(out, start + 8, self.minimum_uv);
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
            le::idx::put_u32(out, start, domain);
            le::idx::put_u32(out, start + 4, khz);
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
    regulator: Option<&ThermalVid>,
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
        let expected_kind = match program.source {
            VfSource::FllVoltage => 3,
            VfSource::Frequency { .. } => 2,
        };
        let mut prev_fll_mhz: Option<u16> = None;
        for index in program.first..=program.last {
            let point = evaluated_point_with_kind(status, usize::from(index), Some(expected_kind))?;
            if matches!(program.source, VfSource::FllVoltage) {
                if prev_fll_mhz.is_some_and(|prev| point.frequency_mhz < prev) {
                    return Err(NvStatus::INVALID_ARGUMENT);
                }
                prev_fll_mhz = Some(point.frequency_mhz);
            }
            if let Some(expected_mhz) = program.expected_frequency_mhz(index)?
                && point.frequency_mhz != expected_mhz
            {
                return Err(NvStatus::INVALID_ARGUMENT);
            }
            let is_candidate = point.frequency_mhz >= requested_mhz
                && point.frequency_mhz > program.min_mhz
                && point.frequency_mhz <= program.max_mhz;
            if let Some(expected_uv) = program.expected_voltage_uv(index)? {
                // FLL V/F points are indexed by voltage (`LUT_MIN_UV + step * LUT_STEP_UV`):
                // the PMU quantizes the requested voltage upward onto the regulator PWM grid.
                // Reject any evaluated point whose voltage drops below its LUT input, or for
                // an in-range candidate point diverges from the regulator-quantized LUT input.
                if point.voltage_uv < expected_uv {
                    return Err(NvStatus::INVALID_ARGUMENT);
                }
                if is_candidate
                    && let Some(reg) = regulator
                    && let Ok(quantized_uv) = reg.round_up_uv(expected_uv)
                    && point.voltage_uv != quantized_uv
                {
                    return Err(NvStatus::INVALID_ARGUMENT);
                }
            }
            if is_candidate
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

pub(crate) fn slave_frequency(
    fll: &[u8],
    mask: u32,
    master_mhz: u16,
    ratio: u8,
    bounds: ClockBounds,
) -> Result<u32, NvStatus> {
    let ratio_mhz = u32::from(master_mhz) * u32::from(ratio) / 100;
    let target = ratio_mhz.clamp(u32::from(bounds.min_mhz), u32::from(bounds.max_mhz));
    let scale = gp107_clock_fll::frequency_scale(fll, mask, None)?;
    let mut frequency = scale.round_down(target as u16);
    if frequency == 0 || frequency < u32::from(bounds.min_mhz) {
        frequency = scale
            .round_up(bounds.min_mhz.max(1))
            .ok_or(NvStatus::NOT_SUPPORTED)?;
    }
    if frequency == 0
        || !(u32::from(bounds.min_mhz)..=u32::from(bounds.max_mhz)).contains(&frequency)
    {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    Ok(frequency * 1000)
}

/// Derive GP107's active FLL target using the board's boost request and
/// the actual signed-firmware results. This does not program a clock.
pub fn boost_operating_point(
    rom: &[u8],
    fll: &[u8],
    status: &[u8],
    vfe: &ClockVfe<'_>,
    regulator: &ThermalVid,
) -> Result<OperatingPoint, NvStatus> {
    let pstates = ClockPstates::from_rom(rom)?;
    let boost = pstates
        .turbo_boost_clock(0)
        .or_else(|| pstates.boost_clock(0))
        .ok_or(NvStatus::NOT_SUPPORTED)?;
    let active = pstates
        .state_by_id(boost.pstate_id)
        .ok_or(NvStatus::NOT_SUPPORTED)?;
    let domains = ClockDomains::from_rom(rom)?;
    let programs = ClockPrograms::from_rom(rom)?;
    programs.validate_vfe(vfe)?;
    let gpc = active.clocks[usize::from(GPC_DOMAIN)];
    let requested_mhz = u16::try_from(boost.frequency_mhz).map_err(|_| NvStatus::NOT_SUPPORTED)?;
    if !(gpc.min_mhz..=gpc.max_mhz).contains(&requested_mhz) {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    let gpc_point = point_at_or_above(
        &domains,
        &programs,
        status,
        Some(regulator),
        GPC_DOMAIN,
        requested_mhz,
    )?;
    if gpc_point.1.frequency_mhz > gpc.max_mhz {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    // The logic-rail floor also covers the independent video and memory
    // clock programs in NVIDIA's GP107 active descriptor.
    let memory = active.clocks[usize::from(MEMORY_DOMAIN)];
    let video = active.clocks[usize::from(VIDEO_DOMAIN)];
    let memory_point = point_at_or_above(
        &domains,
        &programs,
        status,
        Some(regulator),
        MEMORY_DOMAIN,
        memory.nominal_mhz,
    )?;
    if memory_point.1.frequency_mhz > memory.max_mhz {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    let video_point = point_at_or_above(
        &domains,
        &programs,
        status,
        Some(regulator),
        VIDEO_DOMAIN,
        video.max_mhz,
    )?;
    if video_point.1.frequency_mhz > video.max_mhz {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    let slave = |domain, mask| {
        let master_index = domains
            .domains()
            .find(|entry| entry.index == domain)
            .and_then(|entry| entry.master_index)
            .ok_or(NvStatus::NOT_SUPPORTED)?;
        let (master, point) = match master_index {
            GPC_DOMAIN => gpc_point,
            MEMORY_DOMAIN => memory_point,
            VIDEO_DOMAIN => video_point,
            _ => return Err(NvStatus::NOT_SUPPORTED),
        };
        let ratio = programs
            .slave_ratio(master, domain)
            .ok_or(NvStatus::NOT_SUPPORTED)?;
        slave_frequency(
            fll,
            mask,
            point.frequency_mhz,
            ratio,
            active.clocks[usize::from(domain)],
        )
    };
    // Confirm the FLL group carries a valid GPC controller and can represent the GPC target.
    let gpc_scale = gp107_clock_fll::frequency_scale(fll, GPC2CLK, None)?;
    if gpc_scale.round_down(gpc_point.1.frequency_mhz) != u32::from(gpc_point.1.frequency_mhz) {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    let clocks = FllClocks {
        gpc_khz: u32::from(gpc_point.1.frequency_mhz) * 1000,
        xbar_khz: slave(XBAR_DOMAIN, XBAR2CLK)?,
        sys_khz: slave(SYS_DOMAIN, SYS2CLK)?,
    };
    for uv in [
        gpc_point.1.voltage_uv,
        memory_point.1.voltage_uv,
        video_point.1.voltage_uv,
    ] {
        let _ = regulator.expected_duty(uv)?;
    }
    let minimum_uv = memory_point.1.voltage_uv.max(video_point.1.voltage_uv);
    let rail = LogicRail {
        target_uv: gpc_point.1.voltage_uv.max(minimum_uv),
        minimum_uv,
    };
    rail.validate_for(regulator)?;
    Ok(OperatingPoint { clocks, rail })
}

/// Restore the FLL clocks, then the logic-rail voltage. Clocks come first and gate the
/// rail: when the clock restore fails the clocks may still be above what the baseline
/// voltage supports, so the voltage restore is not attempted and both flags stay set for
/// the caller's retry or retirement. A rail that stays raised is safe; a rail lowered
/// under boost clocks is not.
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
    if *clock_changed {
        restore_clocks(ctx)?;
        *clock_changed = false;
    }
    if *voltage_changed {
        restore_voltage(ctx)?;
        *voltage_changed = false;
    }
    Ok(())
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
        fll[4] = 1;
        fll[8] = 1;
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
        // When the P-state range contains a representable FLL step (50 MHz in 26..=60 MHz),
        // clamping a low ratio target (6 MHz) rounds up to 50 MHz instead of rejecting.
        let representable = ClockBounds {
            nominal_mhz: 50,
            min_mhz: 26,
            max_mhz: 60,
        };
        assert_eq!(
            slave_frequency(&fll, XBAR2CLK, 10, 60, representable),
            Ok(50_000)
        );
        // Zero lower bound with a sub-step ratio target (6 MHz -> round_down = 0) must still
        // round up to the smallest nonzero step (25 MHz) inside 0..=60 MHz.
        let zero_floor = ClockBounds {
            nominal_mhz: 25,
            min_mhz: 0,
            max_mhz: 60,
        };
        assert_eq!(
            slave_frequency(&fll, XBAR2CLK, 10, 60, zero_floor),
            Ok(25_000)
        );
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
        let mut voltage_groups = std::vec![0u8; super::super::gp107_voltage::GROUP_BYTES];
        super::super::gp107_voltage::serialize_groups(&rom, &mut voltage_groups).unwrap();
        let regulator = ThermalVid::from_groups(&voltage_groups).unwrap();
        let point = {
            let vfe = ClockVfe::from_rom(&rom).unwrap();
            boost_operating_point(&rom, &fll, &status, &vfe, &regulator).unwrap()
        };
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
        let rom_bit::BitClockPtrs::V2 {
            clocks_table_ptr,
            clock_programming_ptr,
            ..
        } = rom_bit::parse_bit_clock_ptrs(&rom, &token).unwrap()
        else {
            panic!("expected a version 2 GP107 clock token");
        };
        // VBIOS clock table v0x10 has 7 header bytes and 9 bytes per domain.
        let xbar_master = clocks_table_ptr as usize + 7 + usize::from(XBAR_DOMAIN) * 9 + 3;
        rom[xbar_master] = MEMORY_DOMAIN;
        assert_eq!(
            boost_operating_point(
                &rom,
                &fll,
                &status,
                &ClockVfe::from_rom(&rom).unwrap(),
                &regulator
            ),
            Err(NvStatus::NOT_SUPPORTED)
        );

        let memory = active_memory_point(&rom, &status);
        // The clock-program table has an 8-byte header and 27-byte entries.
        let program = clock_programming_ptr as usize + 8 + usize::from(memory.0) * 27;
        rom[program] &= 0xf0; // VBIOS usage 0 is a ratio master.
        let ratio = program + 13;
        let memory_ratio = 60;
        rom[ratio..ratio + 3].copy_from_slice(&[XBAR_DOMAIN, memory_ratio, 0]);
        let updated = boost_operating_point(
            &rom,
            &fll,
            &status,
            &ClockVfe::from_rom(&rom).unwrap(),
            &regulator,
        )
        .unwrap();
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
            None,
            MEMORY_DOMAIN,
            active.clocks[usize::from(MEMORY_DOMAIN)].nominal_mhz,
        )
        .unwrap()
    }

    #[test]
    fn restore_keeps_the_rail_raised_when_the_fll_restore_fails() {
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
        assert_eq!(log, std::vec!["fll"]);
        assert!(clock_changed);
        assert!(voltage_changed);
    }

    #[test]
    fn restore_reports_a_voltage_failure_after_the_clocks_and_clears_on_success() {
        let mut log = std::vec::Vec::new();
        let mut clock_changed = true;
        let mut voltage_changed = true;
        let volt_err = NvStatus(0x40);
        let result = restore_clock_and_voltage(
            &mut log,
            &mut clock_changed,
            &mut voltage_changed,
            |log| {
                log.push("fll");
                Ok(())
            },
            |log| {
                log.push("volt");
                Err(volt_err)
            },
        );
        assert_eq!(result, Err(volt_err));
        assert_eq!(log, std::vec!["fll", "volt"]);
        assert!(!clock_changed);
        assert!(voltage_changed);

        // The retry finds the clocks restored and only lowers the rail.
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
        assert_eq!(log, std::vec!["volt"]);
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
    fn boost_operating_point_rejects_fll_group_missing_gpc_controller() {
        let mut rom =
            super::super::gp107_voltage::test_rom::synthetic_pascal_clock_and_perf_rom(0x40);

        for (dom, idx) in [(0usize, 0u8), (2, 1), (7, 2)] {
            let off = 0x307 + dom * 9;
            rom[off + 1] = idx;
            rom[off + 2] = idx;
        }
        rom[0x307 + 9 + 3] = 0;
        rom[0x307 + 3 * 9 + 3] = 0;

        rom[0x20c..0x210].copy_from_slice(&0x0400u32.to_le_bytes());
        rom[0x400..0x408].copy_from_slice(&[0x10, 8, 13, 3, 3, 4, 2, 1]);
        let p0 = &mut rom[0x408..0x408 + 27];
        p0[0] = 2 << 4; // MASTER_RATIO (0) | FLL (2)
        p0[1..3].copy_from_slice(&2000u16.to_le_bytes());
        p0[13..16].copy_from_slice(&[1, 50, 0]);
        p0[16..19].copy_from_slice(&[3, 50, 0]);
        let p1 = &mut rom[0x408 + 27..0x408 + 54];
        p1[0] = 0;
        p1[1..3].copy_from_slice(&3615u16.to_le_bytes());
        let p2 = &mut rom[0x408 + 54..0x408 + 81];
        p2[0] = 0;
        p2[1..3].copy_from_slice(&1600u16.to_le_bytes());

        rom.resize(0x800, 0);
        rom[0x240..0x244].copy_from_slice(&0x04a0u32.to_le_bytes());
        rom[0x240 + 0x38..0x240 + 0x3c].copy_from_slice(&0x0520u32.to_le_bytes());
        rom[0x4a0..0x4aa].copy_from_slice(&[0x50, 10, 3, 1, 6, 9, 0, 15, 0, 5]);
        rom[0x4aa] = 15;
        for d in 0..9usize {
            let co = 0x4aa + 3 + d * 6;
            let (nom, min, max): (u16, u16, u16) = match d {
                0 => (1500, 500, 2000),
                1 | 3 => (750, 250, 1200),
                2 => (3615, 405, 3615),
                7 => (1500, 400, 1600),
                _ => (1000, 500, 1500),
            };
            rom[co..co + 2].copy_from_slice(&nom.to_le_bytes());
            let lim = u32::from(min) | (u32::from(max) << 14);
            rom[co + 2..co + 6].copy_from_slice(&lim.to_le_bytes());
        }
        rom[0x520..0x528].copy_from_slice(&[0x20, 0x10, 1, 2, 4, 10, 0, 1]);
        for b in &mut rom[0x528..0x530] {
            *b = 0xff;
        }
        for (i, mhz) in [(0usize, 1400u32), (1, 1530)] {
            let off = 0x530 + i * 41;
            rom[off] = 15;
            let w = mhz | (mhz << 14);
            rom[off + 1..off + 5].copy_from_slice(&w.to_le_bytes());
        }

        // FLL table @ 0x600: XBAR (dom 1) and SYS (dom 3) ONLY — NO GPC (dom 0).
        rom[0x210..0x214].copy_from_slice(&0x0600u32.to_le_bytes());
        rom[0x600..0x606].copy_from_slice(&[0x10, 6, 15, 2, 0, 0]);
        for (idx, (dom, id)) in [(1u8, 1u8), (3, 2)].into_iter().enumerate() {
            let rec = &mut rom[0x606 + idx * 15..0x606 + (idx + 1) * 15];
            rec[0] = 1;
            rec[1] = dom;
            rec[2] = id;
            rec[5] = 0;
            rec[6] = 0;
            rec[7] = 1;
            rec[9] = 2;
            rec[11..13].copy_from_slice(&135u16.to_le_bytes());
        }

        let vfe_rom = super::super::gp107_voltage::test_rom::synthetic_vfe_rom(4, &[0, 2]);
        let vfe = ClockVfe::from_rom(&vfe_rom).unwrap();
        let domains = ClockDomains::from_rom(&rom).unwrap();
        let programs = ClockPrograms::from_rom(&rom).unwrap();
        let mut fll = std::vec![0u8; gp107_clock_fll::GROUP_BYTES];
        gp107_clock_fll::serialize_group(&rom, &domains, &vfe, &mut fll).unwrap();

        let mut pts = std::vec![0u8; super::super::gp107_clock_points::GROUP_BYTES];
        super::super::gp107_clock_points::serialize_group(&programs, &domains, &mut pts).unwrap();
        let mut status = std::vec![0u8; super::super::gp107_clock_points::STATUS_BYTES];
        super::super::gp107_clock_points::serialize_status(&pts, &mut status).unwrap();
        for i in 0..usize::from(LUT_POINTS) {
            let off = 0x110 + i * 0xa0;
            status[off] = 3;
            let mhz = 1000u16 + (i as u16) * 10;
            let uv = gp107_clock_fll::LUT_MIN_UV + (i as u32) * gp107_clock_fll::LUT_STEP_UV;
            status[off + 12..off + 14].copy_from_slice(&mhz.to_le_bytes());
            status[off + 16..off + 20].copy_from_slice(&uv.to_le_bytes());
        }
        for (idx, mhz, uv) in [(80usize, 3615u16, 950_000u32), (81, 1600, 900_000)] {
            let off = 0x110 + idx * 0xa0;
            status[off] = 2;
            status[off + 12..off + 14].copy_from_slice(&mhz.to_le_bytes());
            status[off + 16..off + 20].copy_from_slice(&uv.to_le_bytes());
        }

        // Synthetic ThermalVid: base=600 mV, scale=600 mV, period=120 -> 5 mV steps in [600 mV, 1200 mV].
        let regulator = super::super::gp107_voltage::test_rom::synthetic_thermal_vid(
            120, 600_000, 1_200_000, 600_000, 600_000,
        );

        // Without a GPC FLL controller, boost_operating_point must fail closed.
        assert_eq!(
            boost_operating_point(&rom, &fll, &status, &vfe, &regulator),
            Err(NvStatus::NOT_SUPPORTED)
        );

        // Add GPC (dom 0, id 0) to the FLL table -> boost_operating_point succeeds with turbo (1530 MHz).
        rom[0x600..0x606].copy_from_slice(&[0x10, 6, 15, 3, 0, 0]);
        let gpc_rec = &mut rom[0x606 + 2 * 15..0x606 + 3 * 15];
        gpc_rec[0] = 1;
        gpc_rec[1] = 0;
        gpc_rec[2] = 0;
        gpc_rec[5] = 0;
        gpc_rec[6] = 0;
        gpc_rec[7] = 1;
        gpc_rec[9] = 2;
        // First verify an unrepresentable GPC grid (135 MHz step cannot hit 1530 MHz) fails closed.
        gpc_rec[11..13].copy_from_slice(&135u16.to_le_bytes());
        let domains = ClockDomains::from_rom(&rom).unwrap();
        gp107_clock_fll::serialize_group(&rom, &domains, &vfe, &mut fll).unwrap();
        assert_eq!(
            boost_operating_point(&rom, &fll, &status, &vfe, &regulator),
            Err(NvStatus::NOT_SUPPORTED)
        );

        // Now set a 10 MHz GPC FLL grid (153 * 10 = 1530 MHz): succeeds cleanly.
        rom[0x606 + 2 * 15 + 11..0x606 + 2 * 15 + 13].copy_from_slice(&10u16.to_le_bytes());
        let domains = ClockDomains::from_rom(&rom).unwrap();
        gp107_clock_fll::serialize_group(&rom, &domains, &vfe, &mut fll).unwrap();

        let point = boost_operating_point(&rom, &fll, &status, &vfe, &regulator)
            .expect("synthetic GP102 turbo operating point");
        assert_eq!(point.clocks.gpc_khz, 1_530_000);
        assert_eq!(point.rail.minimum_uv, 950_000);
        assert_eq!(point.rail.target_uv, 980_000);

        // A stale, on-grid voltage (e.g. 950 mV or 1065 mV at point 53 whose LUT input is 980 mV)
        // must fail closed rather than silently targeting the wrong rail voltage.
        for stale_uv in [950_000u32, 1_065_000] {
            let mut stale_status = status.clone();
            let gpc_off = 0x110 + 53 * 0xa0;
            stale_status[gpc_off + 16..gpc_off + 20].copy_from_slice(&stale_uv.to_le_bytes());
            assert_eq!(
                boost_operating_point(&rom, &fll, &stale_status, &vfe, &regulator),
                Err(NvStatus::INVALID_ARGUMENT),
                "stale on-grid FLL voltage {stale_uv} uV must be rejected"
            );
        }

        // Non-monotonic FLL curve (point 50 jumped to 1530 MHz while point 51 drops back to 1510 MHz)
        // must be rejected rather than selecting the lower-voltage point 50.
        let mut non_mono = status.clone();
        let p50_off = 0x110 + 50 * 0xa0;
        non_mono[p50_off + 12..p50_off + 14].copy_from_slice(&1530u16.to_le_bytes());
        assert_eq!(
            boost_operating_point(&rom, &fll, &non_mono, &vfe, &regulator),
            Err(NvStatus::INVALID_ARGUMENT)
        );

        // Replacing a type-3 FLL VF status point with a type-2 Frequency point must be rejected.
        let mut wrong_kind = status.clone();
        wrong_kind[0x110 + 53 * 0xa0] = 2;
        assert_eq!(
            boost_operating_point(&rom, &fll, &wrong_kind, &vfe, &regulator),
            Err(NvStatus::INVALID_ARGUMENT)
        );

        // Out-of-range (u32::MAX, above max_uv, below min_uv) and off-grid voltages fail closed.
        let gpc_off = 0x110 + 53 * 0xa0;
        for bad_uv in [u32::MAX, 1_205_000, 595_000, 1_067_500] {
            let mut bad_status = status.clone();
            bad_status[gpc_off + 16..gpc_off + 20].copy_from_slice(&bad_uv.to_le_bytes());
            assert_eq!(
                boost_operating_point(&rom, &fll, &bad_status, &vfe, &regulator),
                Err(NvStatus::INVALID_ARGUMENT),
                "bad GPC voltage {bad_uv} uV must be rejected"
            );
        }
        // Off-grid floor voltage on the memory domain also fails closed even when GPC target is valid.
        let mut bad_floor = status.clone();
        let mem_off = 0x110 + 80 * 0xa0;
        bad_floor[mem_off + 16..mem_off + 20].copy_from_slice(&952_500u32.to_le_bytes());
        assert_eq!(
            boost_operating_point(&rom, &fll, &bad_floor, &vfe, &regulator),
            Err(NvStatus::INVALID_ARGUMENT)
        );

        // Disabled VFE equation referenced by program 0 (eq 0 disabled) fails closed.
        let bad_vfe_rom = super::super::gp107_voltage::test_rom::synthetic_vfe_rom(4, &[2]);
        let bad_vfe = ClockVfe::from_rom(&bad_vfe_rom).unwrap();
        assert_eq!(
            boost_operating_point(&rom, &fll, &status, &bad_vfe, &regulator),
            Err(NvStatus::NOT_SUPPORTED)
        );

        // Memory or video evaluated point exceeding active P-state max_mhz must fail closed.
        // Raise memory VF point (idx 80) above memory max_mhz (3615 -> 3700) and program max (3700).
        {
            let mut hi_mem_rom = rom.clone();
            hi_mem_rom[0x408 + 27 + 1..0x408 + 27 + 3].copy_from_slice(&3700u16.to_le_bytes());
            let mut hi_mem_status = status.clone();
            let mem_off = 0x110 + 80 * 0xa0;
            hi_mem_status[mem_off + 12..mem_off + 14].copy_from_slice(&3700u16.to_le_bytes());
            assert_eq!(
                boost_operating_point(&hi_mem_rom, &fll, &hi_mem_status, &vfe, &regulator),
                Err(NvStatus::NOT_SUPPORTED)
            );
        }
        // Raise video VF point (idx 81) above video max_mhz (1600 -> 1700) and program max (1700).
        {
            let mut hi_vid_rom = rom.clone();
            hi_vid_rom[0x408 + 54 + 1..0x408 + 54 + 3].copy_from_slice(&1700u16.to_le_bytes());
            let mut hi_vid_status = status.clone();
            let vid_off = 0x110 + 81 * 0xa0;
            hi_vid_status[vid_off + 12..vid_off + 14].copy_from_slice(&1700u16.to_le_bytes());
            assert_eq!(
                boost_operating_point(&hi_vid_rom, &fll, &hi_vid_status, &vfe, &regulator),
                Err(NvStatus::NOT_SUPPORTED)
            );
        }
    }

    #[test]
    fn point_at_or_above_enforces_program_max_mhz_across_multiple_programs() {
        let mut rom =
            super::super::gp107_voltage::test_rom::synthetic_pascal_clock_and_perf_rom(0x40);

        rom[0x307 + 1] = 0;
        rom[0x307 + 2] = 1;
        for (dom, idx) in [(2usize, 2u8), (7, 3)] {
            let off = 0x307 + dom * 9;
            rom[off + 1] = idx;
            rom[off + 2] = idx;
        }
        rom[0x307 + 9 + 3] = 0;
        rom[0x307 + 3 * 9 + 3] = 0;

        rom.resize(0x900, 0);
        rom[0x20c..0x210].copy_from_slice(&0x0400u32.to_le_bytes());
        rom[0x400..0x408].copy_from_slice(&[0x10, 8, 13, 4, 3, 4, 2, 1]);
        let p0 = &mut rom[0x408..0x408 + 27];
        p0[0] = 2 << 4;
        p0[1..3].copy_from_slice(&1000u16.to_le_bytes());
        p0[13..16].copy_from_slice(&[1, 25, 0]);
        p0[16..19].copy_from_slice(&[3, 25, 0]);
        let p1 = &mut rom[0x408 + 27..0x408 + 54];
        p1[0] = 2 << 4;
        p1[1..3].copy_from_slice(&2000u16.to_le_bytes());
        p1[13..16].copy_from_slice(&[1, 50, 0]);
        p1[16..19].copy_from_slice(&[3, 50, 0]);
        let p2 = &mut rom[0x408 + 54..0x408 + 81];
        p2[0] = 0;
        p2[1..3].copy_from_slice(&3615u16.to_le_bytes());
        let p3 = &mut rom[0x408 + 81..0x408 + 108];
        p3[0] = 0;
        p3[1..3].copy_from_slice(&1600u16.to_le_bytes());

        let domains = ClockDomains::from_rom(&rom).unwrap();
        let programs = ClockPrograms::from_rom(&rom).unwrap();
        let mut pts = std::vec![0u8; super::super::gp107_clock_points::GROUP_BYTES];
        super::super::gp107_clock_points::serialize_group(&programs, &domains, &mut pts).unwrap();
        let mut status = std::vec![0u8; super::super::gp107_clock_points::STATUS_BYTES];
        super::super::gp107_clock_points::serialize_status(&pts, &mut status).unwrap();

        for i in 0..usize::from(LUT_POINTS) {
            let off = 0x110 + i * 0xa0;
            status[off] = 3;
            let mhz = if i + 1 == usize::from(LUT_POINTS) {
                1530u16
            } else {
                500u16 + (i as u16) * 5
            };
            let uv = (gp107_clock_fll::LUT_MIN_UV + (i as u32) * gp107_clock_fll::LUT_STEP_UV)
                .max(800_000);
            status[off + 12..off + 14].copy_from_slice(&mhz.to_le_bytes());
            status[off + 16..off + 20].copy_from_slice(&uv.to_le_bytes());
        }
        for i in 0..usize::from(LUT_POINTS) {
            let off = 0x110 + (usize::from(LUT_POINTS) + i) * 0xa0;
            status[off] = 3;
            let mhz = 1000u16 + (i as u16) * 10;
            let uv = (gp107_clock_fll::LUT_MIN_UV + (i as u32) * gp107_clock_fll::LUT_STEP_UV)
                .max(900_000);
            status[off + 12..off + 14].copy_from_slice(&mhz.to_le_bytes());
            status[off + 16..off + 20].copy_from_slice(&uv.to_le_bytes());
        }

        let (prog_idx, pair) =
            point_at_or_above(&domains, &programs, &status, None, GPC_DOMAIN, 1530)
                .expect("program 1 point");
        assert_eq!(prog_idx, 1);
        assert_eq!(pair.frequency_mhz, 1530);
        assert_eq!(programs.slave_ratio(prog_idx, XBAR_DOMAIN), Some(50));

        // Program 1 owns (1000, 2000] MHz; an overlapping 900 MHz point inside program 1 with
        // lower voltage than program 0's 900 MHz must not steal selection from program 0.
        let p0_900 = 0x110 + 78 * 0xa0;
        status[p0_900 + 12..p0_900 + 14].copy_from_slice(&900u16.to_le_bytes());
        status[p0_900 + 16..p0_900 + 20].copy_from_slice(&1_230_000u32.to_le_bytes());
        let p1_overlap = 0x110 + usize::from(LUT_POINTS) * 0xa0;
        status[p1_overlap + 12..p1_overlap + 14].copy_from_slice(&900u16.to_le_bytes());
        status[p1_overlap + 16..p1_overlap + 20].copy_from_slice(&700_000u32.to_le_bytes());
        let (prog_idx, pair) =
            point_at_or_above(&domains, &programs, &status, None, GPC_DOMAIN, 900)
                .expect("program 0 point");
        assert_eq!(prog_idx, 0);
        assert_eq!(pair.frequency_mhz, 900);
        assert_eq!(pair.voltage_uv, 1_230_000);
        assert_eq!(programs.slave_ratio(prog_idx, XBAR_DOMAIN), Some(25));
    }

    #[test]
    fn point_at_or_above_rejects_stale_frequency_source_status_row() {
        let mut rom = super::super::gp107_voltage::test_rom::synthetic_pascal_clock_rom();
        rom.resize(0x800, 0);
        for (dom, first, last) in [(0usize, 0u8, 0u8), (2, 1, 1), (7, 2, 2)] {
            let off = 0x307 + dom * 9;
            rom[off + 1] = first;
            rom[off + 2] = last;
        }
        rom[0x20c..0x210].copy_from_slice(&0x0400u32.to_le_bytes());
        rom[0x400..0x408].copy_from_slice(&[0x10, 8, 13, 3, 3, 4, 2, 1]);
        for (slot, mhz) in [(0usize, 1600u16), (1, 3615), (2, 1600)] {
            let rec = &mut rom[0x408 + slot * 27..0x408 + (slot + 1) * 27];
            rec[0] = 0; // MASTER_RATIO, source = 0 (PLL), step_mhz = 0
            rec[1..3].copy_from_slice(&mhz.to_le_bytes());
        }
        let domains = ClockDomains::from_rom(&rom).unwrap();
        let programs = ClockPrograms::from_rom(&rom).unwrap();
        let mut pts = std::vec![0u8; super::super::gp107_clock_points::GROUP_BYTES];
        super::super::gp107_clock_points::serialize_group(&programs, &domains, &mut pts).unwrap();
        let mut status = std::vec![0u8; super::super::gp107_clock_points::STATUS_BYTES];
        super::super::gp107_clock_points::serialize_status(&pts, &mut status).unwrap();

        // Program 0 (GPC_DOMAIN) owns index 0 with serialized frequency 1600 MHz.
        // A stale status row claiming 1500 MHz must be rejected with INVALID_ARGUMENT.
        status[0x110] = 2;
        status[0x110 + 12..0x110 + 14].copy_from_slice(&1500u16.to_le_bytes());
        status[0x110 + 16..0x110 + 20].copy_from_slice(&900_000u32.to_le_bytes());
        assert_eq!(
            point_at_or_above(&domains, &programs, &status, None, GPC_DOMAIN, 1500).err(),
            Some(NvStatus::INVALID_ARGUMENT)
        );
        // Matching 1600 MHz row succeeds.
        status[0x110 + 12..0x110 + 14].copy_from_slice(&1600u16.to_le_bytes());
        let (prog_idx, pair) =
            point_at_or_above(&domains, &programs, &status, None, GPC_DOMAIN, 1500)
                .expect("1600 MHz");
        assert_eq!((prog_idx, pair.frequency_mhz), (0, 1600));
    }
}
