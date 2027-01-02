//! Kepler GK104 EVO supervisor sequencing, following MIT-licensed `nouveau`
//! `engine/disp/gf119.c` (`gf119_disp_intr`, `gf119_disp_super`) and `nv50.c`
//! (`nv50_disp_super_*`).
//!
//! Offline clean-room module — nothing calls it yet, and Kepler runtime
//! admission remains fail-closed (`-EOPNOTSUPP`).
//!
//! A modeset `UPDATE` on the core channel stops three times (`SV1`/`SV2`/`SV3`)
//! and waits for the driver. This module decodes those stops, calls
//! [`SupervisorSteps`] in `nouveau`'s order, and releases the engine via
//! [`super::evo_pushbuf::restart_supervisor`].

use nv_rs_abi::NvStatus;

use super::bar0_poll::read32_checked;
use super::evo_pushbuf::{irq_regs, restart_supervisor, EVO_MAX_HEADS, EVO_MAX_SORS};
use super::registers::RegisterIo;

const SUPERVISOR_HEAD: u32 = 0x0061_01d4;
const HEAD_STRIDE: u32 = 0x0800;
/// Per-head change bits in `SUPERVISOR_HEAD`.
const HEAD_OUTPUT_CHANGE: u32 = 0x0000_1000;
const HEAD_CLOCK_CHANGE: u32 = 0x0001_0000;
/// Armed state is here; assembled (pending) state is `ASSEMBLY` above it.
const SOR_CONTROL: u32 = 0x0064_0200;
const HEAD_PIXEL_CLOCK: u32 = 0x0064_0450;
const ASSEMBLY: u32 = 0x0002_0000;
const RG_CLOCK: u32 = 0x0061_2200;
const SOR_CLOCK: u32 = 0x0061_2300;
const DP_WATERMARK: u32 = 0x0061_6610;

pub const HEADS: u8 = EVO_MAX_HEADS as u8;
pub const SORS: u8 = EVO_MAX_SORS as u8;

/// The work `nouveau` does at each supervisor stop, per head.
pub trait SupervisorSteps<I: RegisterIo> {
    /// Stop 1, then again at stop 2: detach the output (`OffInt1`, `OffInt2`).
    fn detach(&mut self, io: &mut I, head: u8, stage: u8) -> Result<(), NvStatus>;
    /// Stop 2: program the head's pixel clock.
    fn set_pixel_clock(&mut self, io: &mut I, head: u8, khz: u32) -> Result<(), NvStatus>;
    /// Stop 2: attach the output (`OnInt2`, dividers, DP configuration).
    fn attach(&mut self, io: &mut I, head: u8, khz: u32) -> Result<(), NvStatus>;
    /// Stop 3: finish the attach (`OnInt3`).
    fn finish(&mut self, io: &mut I, head: u8, khz: u32) -> Result<(), NvStatus>;
}

/// Reads `reg` via `read32_checked`, clears bits in `clear`, ORs in `set`, and writes back.
/// Mirrors `nouveau` `nvkm_mask(dev, reg, clear, set)`.
pub(crate) fn mask(
    io: &mut impl RegisterIo,
    reg: u32,
    clear: u32,
    set: u32,
) -> Result<(), NvStatus> {
    let value = read32_checked(io, reg)?;
    io.write32(reg, (value & !clear) | set)
}

fn record_err(dst: &mut Result<(), NvStatus>, res: Result<(), NvStatus>) {
    if dst.is_ok() {
        *dst = res;
    }
}

/// Acknowledges the lowest pending supervisor stop in `NV_PDISP_DSI_RM_INTR_SV`
/// (`0x6100ac`), W1C-clearing any non-SV bits as `gf119_disp_intr` does, and
/// returns that single stop bit (`SV1`, `SV2`, or `SV3`) or `0`. Any higher
/// simultaneously pending SV stop bits remain latched in hardware for the next
/// interrupt pass; note that carrying a second latched stop across passes assumes
/// hardware repopulates `SUPERVISOR_HEAD` change masks after restart (unverified
/// on hardware — if false, masks must be preserved across passes before runtime
/// wiring).
pub fn ack_supervisor_irq(io: &mut impl RegisterIo) -> Result<u32, NvStatus> {
    let dispatch = read32_checked(io, irq_regs::NV_PDISP_DSI_RM_INTR_DISPATCH)?;
    if (dispatch & irq_regs::DISPATCH_SV_BIT) == 0 {
        return Ok(0);
    }
    let status = read32_checked(io, irq_regs::NV_PDISP_DSI_RM_INTR_SV)?;
    let pending = status & irq_regs::SV_INTR_ALL;
    // Non-SV bits go first: if this write fails, the SV stops stay pending in
    // hardware and the interrupt fires again, so the pending mask is not lost.
    let other = status & !irq_regs::SV_INTR_ALL;
    if other != 0 {
        io.write32(irq_regs::NV_PDISP_DSI_RM_INTR_SV, other)?;
    }
    let stop = pending.isolate_lowest_one();
    if stop != 0 {
        io.write32(irq_regs::NV_PDISP_DSI_RM_INTR_SV, stop)?;
    }
    Ok(stop)
}

/// Pixel clock of `head` in the assembled state, in kHz (`0` when off).
pub fn assembled_pixel_khz(io: &mut impl RegisterIo, head: u8) -> Result<u32, NvStatus> {
    if head >= HEADS {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let reg = HEAD_PIXEL_CLOCK + ASSEMBLY + u32::from(head) * 0x300;
    Ok(read32_checked(io, reg)? / 1000)
}

/// `SOR_SET_CONTROL` of one SOR.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SorControl {
    /// One bit per head driving this SOR.
    pub heads: u8,
    /// EVO protocol: 1/2/5 TMDS, 8/9 DisplayPort link A/B.
    pub protocol: u8,
}

pub fn sor_control(
    io: &mut impl RegisterIo,
    sor: u8,
    assembled: bool,
) -> Result<SorControl, NvStatus> {
    if sor >= SORS {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let base = SOR_CONTROL + if assembled { ASSEMBLY } else { 0 };
    let ctrl = read32_checked(io, base + u32::from(sor) * 0x20)?;
    Ok(SorControl {
        heads: (ctrl & 0xf) as u8,
        protocol: ((ctrl >> 8) & 0xf) as u8,
    })
}

fn detach_changed_heads<I: RegisterIo>(
    io: &mut I,
    changes: &[u32; HEADS as usize],
    stage: u8,
    steps: &mut impl SupervisorSteps<I>,
    result: &mut Result<(), NvStatus>,
) -> [bool; HEADS as usize] {
    let mut failed = [false; HEADS as usize];
    for head in 0..HEADS {
        if (changes[usize::from(head)] & HEAD_OUTPUT_CHANGE) != 0 {
            let res = steps.detach(io, head, stage);
            if res.is_err() {
                failed[usize::from(head)] = true;
            }
            record_err(result, res);
        }
    }
    failed
}

fn for_changed_heads<I: RegisterIo>(
    io: &mut I,
    changes: &[u32; HEADS as usize],
    skip: &[bool; HEADS as usize],
    result: &mut Result<(), NvStatus>,
    mut f: impl FnMut(&mut I, u8, u32) -> Result<(), NvStatus>,
) {
    for head in 0..HEADS {
        let idx = usize::from(head);
        if !skip[idx] && (changes[idx] & HEAD_OUTPUT_CHANGE) != 0 {
            match assembled_pixel_khz(io, head) {
                Ok(khz) => record_err(result, f(io, head, khz)),
                Err(err) => record_err(result, Err(err)),
            }
        }
    }
}

/// Handles the lowest pending stop in `pending` (`SV1`/`SV2`/`SV3`), then releases the engine.
///
/// If no supervisor stop bit (`0x7`) is set in `pending`, returns `Ok(())` without touching
/// registers. Otherwise the engine is always released (`SUPERVISOR_HEAD = 0` +
/// `restart_supervisor`) even when a read or step fails, so it is not left stalled; the first
/// failure is returned.
pub fn run_supervisor<I: RegisterIo>(
    io: &mut I,
    pending: u32,
    steps: &mut impl SupervisorSteps<I>,
) -> Result<(), NvStatus> {
    if (pending & irq_regs::SV_INTR_ALL) == 0 {
        return Ok(());
    }

    let mut result = Ok(());
    let mut changes = [0u32; HEADS as usize];
    for head in 0..HEADS {
        match read32_checked(io, SUPERVISOR_HEAD + u32::from(head) * HEAD_STRIDE) {
            Ok(v) => changes[usize::from(head)] = v,
            Err(err) => {
                record_err(&mut result, Err(err));
                break;
            }
        }
    }

    // `nouveau` handles one stop per pass, lowest first.
    if result.is_ok() {
        if (pending & irq_regs::SV_INTR_SV1) != 0 {
            let _ = detach_changed_heads(io, &changes, 1, steps, &mut result);
        } else if (pending & irq_regs::SV_INTR_SV2) != 0 {
            let mut head_failed = detach_changed_heads(io, &changes, 2, steps, &mut result);
            for head in 0..HEADS {
                let idx = usize::from(head);
                if !head_failed[idx] && (changes[idx] & HEAD_CLOCK_CHANGE) != 0 {
                    match assembled_pixel_khz(io, head) {
                        Ok(0) => {}
                        Ok(khz) => {
                            let res = steps.set_pixel_clock(io, head, khz);
                            if res.is_err() {
                                head_failed[idx] = true;
                            }
                            record_err(&mut result, res);
                        }
                        Err(err) => {
                            head_failed[idx] = true;
                            record_err(&mut result, Err(err));
                        }
                    }
                }
            }
            for_changed_heads(io, &changes, &head_failed, &mut result, |io, head, khz| {
                steps.attach(io, head, khz)
            });
        } else if (pending & irq_regs::SV_INTR_SV3) != 0 {
            let none_failed = [false; HEADS as usize];
            for_changed_heads(io, &changes, &none_failed, &mut result, |io, head, khz| {
                steps.finish(io, head, khz)
            });
        }
    }

    for head in 0..HEADS {
        let reg = SUPERVISOR_HEAD + u32::from(head) * HEAD_STRIDE;
        record_err(&mut result, io.write32(reg, 0));
    }
    record_err(&mut result, restart_supervisor(io));
    result
}

/// Raster generator clock divider (`gf119_head_rgclk`).
pub fn set_rg_divider(io: &mut impl RegisterIo, head: u8, divider: u8) -> Result<(), NvStatus> {
    if head >= HEADS || divider > 0xf {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let reg = RG_CLOCK + u32::from(head) * HEAD_STRIDE;
    mask(io, reg, 0xf, u32::from(divider))
}

/// DisplayPort dividers of the SOR clock (`gf119_sor_clock`): both are set only
/// for dual link, which DisplayPort does not use.
pub fn set_sor_dp_clock(io: &mut impl RegisterIo, sor: u8) -> Result<(), NvStatus> {
    if sor >= SORS {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    mask(io, SOR_CLOCK + u32::from(sor) * HEAD_STRIDE, 0x0000_0707, 0)
}

/// DisplayPort watermark (`nv50_disp_super_2_2_dp` with the GF119 transfer unit
/// of 64). `lanes` (valid DisplayPort counts: `1`, `2`, or `4`) and `link_bw`
/// (DPCD code, e.g. `0x06`, `0x0a`, `0x14`) come from link training. Returns
/// `None` when inputs are invalid or the link cannot carry the mode.
pub fn dp_watermark(khz: u32, bits_per_pixel: u32, lanes: u8, link_bw: u8) -> Option<u32> {
    const SYMBOL: u64 = 100_000;
    if khz == 0 || bits_per_pixel == 0 || !matches!(lanes, 1 | 2 | 4) || link_bw == 0 {
        return None;
    }
    let link_kbps = u64::from(link_bw) * 27_000;
    let lanes_u64 = u64::from(lanes);
    let max_rate = link_kbps * 8 * lanes_u64;
    let mode_rate = u64::from(khz) * u64::from(bits_per_pixel);
    // Compare before the integer division so truncation cannot hide an excess.
    if mode_rate > max_rate {
        return None;
    }
    let data_rate = mode_rate / (8 * lanes_u64);
    let ratio = data_rate * SYMBOL / link_kbps;
    let value = (SYMBOL - ratio) * 64 * ratio / SYMBOL / SYMBOL + 6;
    Some(value as u32)
}

pub fn set_dp_watermark(
    io: &mut impl RegisterIo,
    head: u8,
    watermark: u32,
) -> Result<(), NvStatus> {
    if head >= HEADS || watermark > 0x3f {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let reg = DP_WATERMARK + u32::from(head) * HEAD_STRIDE;
    mask(io, reg, 0x0800_003f, 0x0800_0000 | watermark)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rmapi::status::INVALID_STATE;

    const LOG: usize = 16;

    struct Mock {
        dispatch: u32,
        status: u32,
        changes: [u32; 4],
        clock_hz: u32,
        clock_hz_head1: u32,
        sor: u32,
        writes: [(u32, u32); LOG],
        count: usize,
    }

    impl Mock {
        fn new() -> Self {
            Self {
                dispatch: 0,
                status: 0,
                changes: [0; 4],
                clock_hz: 154_000_000,
                clock_hz_head1: 0,
                sor: 0,
                writes: [(0, 0); LOG],
                count: 0,
            }
        }

        fn written(&self) -> &[(u32, u32)] {
            &self.writes[..self.count]
        }
    }

    impl RegisterIo for Mock {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            Ok(match offset {
                irq_regs::NV_PDISP_DSI_RM_INTR_DISPATCH => self.dispatch,
                irq_regs::NV_PDISP_DSI_RM_INTR_SV => self.status,
                0x0061_01d4 => self.changes[0],
                0x0061_09d4 => self.changes[1],
                0x0061_11d4 => self.changes[2],
                0x0061_19d4 => self.changes[3],
                0x0066_0450 => self.clock_hz,
                0x0066_0750 => self.clock_hz_head1,
                0x0066_0240 => self.sor,
                _ => 0,
            })
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.writes[self.count] = (offset, value);
            self.count += 1;
            if offset == irq_regs::NV_PDISP_DSI_RM_INTR_SV {
                self.status &= !value;
            } else if offset >= SUPERVISOR_HEAD
                && (offset - SUPERVISOR_HEAD).is_multiple_of(HEAD_STRIDE)
            {
                let head = ((offset - SUPERVISOR_HEAD) / HEAD_STRIDE) as usize;
                if head < self.changes.len() {
                    self.changes[head] = value;
                }
            }
            Ok(())
        }
    }

    /// Records `(step, head, stage or kHz)`.
    #[derive(Default)]
    struct Steps {
        calls: [(u8, u8, u32); 8],
        count: usize,
        fail_detach: bool,
        fail_clock: bool,
    }

    impl Steps {
        fn push(&mut self, step: u8, head: u8, arg: u32) {
            self.calls[self.count] = (step, head, arg);
            self.count += 1;
        }
    }

    impl SupervisorSteps<Mock> for Steps {
        fn detach(&mut self, _: &mut Mock, head: u8, stage: u8) -> Result<(), NvStatus> {
            self.push(b'd', head, u32::from(stage));
            if self.fail_detach {
                return Err(NvStatus(0x56));
            }
            Ok(())
        }
        fn set_pixel_clock(&mut self, _: &mut Mock, head: u8, khz: u32) -> Result<(), NvStatus> {
            self.push(b'c', head, khz);
            if self.fail_clock {
                return Err(NvStatus(0x57));
            }
            Ok(())
        }
        fn attach(&mut self, _: &mut Mock, head: u8, khz: u32) -> Result<(), NvStatus> {
            self.push(b'a', head, khz);
            Ok(())
        }
        fn finish(&mut self, _: &mut Mock, head: u8, khz: u32) -> Result<(), NvStatus> {
            self.push(b'f', head, khz);
            Ok(())
        }
    }

    const RELEASE: [(u32, u32); 5] = [
        (0x0061_01d4, 0),
        (0x0061_09d4, 0),
        (0x0061_11d4, 0),
        (0x0061_19d4, 0),
        (0x0061_01d0, 0x8000_0000),
    ];

    #[test]
    fn irq_ack_reports_only_supervisor_stops() {
        let mut io = Mock::new();
        io.status = 0x2;
        assert_eq!(ack_supervisor_irq(&mut io), Ok(0));
        assert!(io.written().is_empty());

        io.dispatch = irq_regs::DISPATCH_SV_BIT;
        io.status = 0x102;
        assert_eq!(ack_supervisor_irq(&mut io), Ok(0x2));
        assert_eq!(
            io.written(),
            [
                (irq_regs::NV_PDISP_DSI_RM_INTR_SV, 0x100),
                (irq_regs::NV_PDISP_DSI_RM_INTR_SV, 0x2),
            ]
        );
    }

    #[test]
    fn combined_pending_stops_ack_one_at_a_time_without_dropping_sv2() {
        let mut io = Mock::new();
        io.dispatch = irq_regs::DISPATCH_SV_BIT;
        io.status = 0x103;
        io.changes[0] = HEAD_OUTPUT_CHANGE | HEAD_CLOCK_CHANGE;
        let mut steps = Steps::default();

        // First pass acknowledges non-SV bits and SV1 only, leaving SV2 latched.
        let stop1 = ack_supervisor_irq(&mut io).unwrap();
        assert_eq!(stop1, irq_regs::SV_INTR_SV1);
        assert_eq!(io.status, irq_regs::SV_INTR_SV2);
        assert_eq!(run_supervisor(&mut io, stop1, &mut steps), Ok(()));
        assert_eq!(io.changes[0], 0);

        // Model hardware repopulating SUPERVISOR_HEAD masks for SV2 after restart.
        io.changes[0] = HEAD_OUTPUT_CHANGE | HEAD_CLOCK_CHANGE;

        // Second pass acknowledges and executes SV2.
        let stop2 = ack_supervisor_irq(&mut io).unwrap();
        assert_eq!(stop2, irq_regs::SV_INTR_SV2);
        assert_eq!(io.status, 0);
        assert_eq!(run_supervisor(&mut io, stop2, &mut steps), Ok(()));

        assert_eq!(
            &steps.calls[..steps.count],
            [
                (b'd', 0, 1),
                (b'd', 0, 2),
                (b'c', 0, 154_000),
                (b'a', 0, 154_000),
            ]
        );
    }

    #[test]
    fn pri_fault_and_bus_loss_fail_closed() {
        for bad in [u32::MAX, 0xbadf_1100] {
            let mut io = Mock::new();
            io.dispatch = bad;
            assert_eq!(ack_supervisor_irq(&mut io), Err(INVALID_STATE));
            assert!(io.written().is_empty());

            let mut io2 = Mock::new();
            io2.clock_hz = bad;
            assert_eq!(assembled_pixel_khz(&mut io2, 0), Err(INVALID_STATE));
        }
    }

    #[test]
    fn second_stop_runs_detach_clock_attach_in_order() {
        let mut io = Mock::new();
        io.changes[1] = HEAD_OUTPUT_CHANGE | HEAD_CLOCK_CHANGE;
        let mut steps = Steps::default();
        assert_eq!(run_supervisor(&mut io, 0x2, &mut steps), Ok(()));
        // Only head 0 has a pixel clock in the mock: head 1 reads 0 kHz, so no
        // clock call.
        assert_eq!(&steps.calls[..steps.count], [(b'd', 1, 2), (b'a', 1, 0)]);
        assert_eq!(io.written(), RELEASE);

        let mut io = Mock::new();
        io.changes[0] = HEAD_OUTPUT_CHANGE | HEAD_CLOCK_CHANGE;
        let mut steps = Steps::default();
        assert_eq!(run_supervisor(&mut io, 0x2, &mut steps), Ok(()));
        assert_eq!(
            &steps.calls[..steps.count],
            [(b'd', 0, 2), (b'c', 0, 154_000), (b'a', 0, 154_000)]
        );

        // Distinct non-zero head 1 pixel clock pins the 0x300 head stride.
        let mut io = Mock::new();
        io.changes[1] = HEAD_OUTPUT_CHANGE | HEAD_CLOCK_CHANGE;
        io.clock_hz_head1 = 148_500_000;
        let mut steps = Steps::default();
        assert_eq!(run_supervisor(&mut io, 0x2, &mut steps), Ok(()));
        assert_eq!(
            &steps.calls[..steps.count],
            [(b'd', 1, 2), (b'c', 1, 148_500), (b'a', 1, 148_500)]
        );
    }

    #[test]
    fn first_and_third_stops_and_failure_still_release() {
        let mut io = Mock::new();
        io.changes[0] = HEAD_OUTPUT_CHANGE;
        let mut steps = Steps {
            fail_detach: true,
            ..Steps::default()
        };
        assert_eq!(
            run_supervisor(&mut io, 0x1, &mut steps),
            Err(NvStatus(0x56))
        );
        assert_eq!(&steps.calls[..steps.count], [(b'd', 0, 1)]);
        assert_eq!(io.written(), RELEASE);

        let mut steps = Steps::default();
        let mut io = Mock::new();
        io.changes[0] = HEAD_OUTPUT_CHANGE;
        assert_eq!(run_supervisor(&mut io, 0x4, &mut steps), Ok(()));
        assert_eq!(&steps.calls[..steps.count], [(b'f', 0, 154_000)]);

        // A PRI fault on the pixel-clock read still releases the supervisor.
        let mut io = Mock::new();
        io.changes[0] = HEAD_CLOCK_CHANGE;
        io.clock_hz = 0xbadf_1000;
        let mut steps = Steps::default();
        assert_eq!(run_supervisor(&mut io, 0x2, &mut steps), Err(INVALID_STATE));
        assert_eq!(io.written(), RELEASE);

        // SV2 detach failure skips dependent clock/attach on that head but still releases.
        let mut io = Mock::new();
        io.changes[0] = HEAD_OUTPUT_CHANGE | HEAD_CLOCK_CHANGE;
        let mut steps = Steps {
            fail_detach: true,
            ..Steps::default()
        };
        assert_eq!(
            run_supervisor(&mut io, 0x2, &mut steps),
            Err(NvStatus(0x56))
        );
        assert_eq!(&steps.calls[..steps.count], [(b'd', 0, 2)]);
        assert_eq!(io.written(), RELEASE);

        // SV2 clock failure skips dependent attach on that head but still releases.
        let mut io = Mock::new();
        io.changes[0] = HEAD_OUTPUT_CHANGE | HEAD_CLOCK_CHANGE;
        let mut steps = Steps {
            fail_clock: true,
            ..Steps::default()
        };
        assert_eq!(
            run_supervisor(&mut io, 0x2, &mut steps),
            Err(NvStatus(0x57))
        );
        assert_eq!(
            &steps.calls[..steps.count],
            [(b'd', 0, 2), (b'c', 0, 154_000)]
        );
        assert_eq!(io.written(), RELEASE);

        // Zero pending bits is a no-op with no MMIO writes.
        let mut io = Mock::new();
        let mut steps = Steps::default();
        assert_eq!(run_supervisor(&mut io, 0, &mut steps), Ok(()));
        assert!(io.written().is_empty());
    }

    #[test]
    fn output_state_and_register_helpers() {
        let mut io = Mock::new();
        io.sor = 0x0000_0801;
        assert_eq!(
            sor_control(&mut io, 2, true),
            Ok(SorControl {
                heads: 1,
                protocol: 8,
            })
        );
        set_rg_divider(&mut io, 1, 2).unwrap();
        set_sor_dp_clock(&mut io, 2).unwrap();
        set_dp_watermark(&mut io, 1, 20).unwrap();
        assert_eq!(
            io.written(),
            [
                (0x0061_2a00, 2),
                (0x0061_3300, 0),
                (0x0061_6e10, 0x0800_0014),
            ]
        );
    }

    #[test]
    fn out_of_range_arguments_are_rejected_before_any_write() {
        let mut io = Mock::new();
        assert_eq!(
            assembled_pixel_khz(&mut io, HEADS),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(
            sor_control(&mut io, SORS, false),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(
            set_rg_divider(&mut io, HEADS, 0),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(
            set_rg_divider(&mut io, 0, 0x10),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(
            set_sor_dp_clock(&mut io, SORS),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(
            set_dp_watermark(&mut io, HEADS, 10),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(
            set_dp_watermark(&mut io, 0, 0x40),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert!(io.written().is_empty());
    }

    #[test]
    fn watermark_for_1920x1200_on_four_hbr_lanes() {
        // data 115_500 kB/s per lane over 270_000: ratio 42_777 / 100_000,
        // (57_223 * 64 * 42_777) / 1e10 = 15, plus 6.
        assert_eq!(dp_watermark(154_000, 24, 4, 0x0a), Some(21));
        assert_eq!(dp_watermark(154_000, 24, 1, 0x06), None);
        assert_eq!(dp_watermark(154_000, 24, 0, 0x0a), None);
        assert_eq!(dp_watermark(154_000, 24, 3, 0x0a), None);
        assert_eq!(dp_watermark(154_000, 0, 4, 0x0a), None);
        assert_eq!(dp_watermark(u32::MAX, u32::MAX, 1, 0x06), None);
        // 216_000 kHz at 24 bpp exactly fills 4 lanes at 0x06; 216_001 does not.
        assert_eq!(dp_watermark(216_000, 24, 4, 0x06), Some(6));
        assert_eq!(dp_watermark(216_001, 24, 4, 0x06), None);
    }
}
