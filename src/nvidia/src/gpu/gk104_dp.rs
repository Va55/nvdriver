//! Kepler GK104 DisplayPort link training (clock recovery, channel equalization,
//! drive-level programming, and VBIOS DP script sequencing).
//!
//! Offline clean-room `#![no_std]` module — nothing calls it yet, and Kepler
//! runtime admission remains fail-closed (`-EOPNOTSUPP`).
//!
//! Follows MIT-licensed `nouveau` `engine/disp/dp.c`, `engine/disp/gf119.c`,
//! `engine/disp/g94.c`, and `subdev/bios/dp.c`. Closed-driver REA against the
//! Kepler oracle (`470.256.02` `nv-kernel.o_binary`, since `580.178.04` has no
//! Kepler HAL) is pending before any runtime wiring.
//!
//! Repeaters (LTTPR) and DP 1.4 TPS4 are not supported on GK104.

use nv_rs_abi::NvStatus;

use crate::gpu::bar0_poll::{poll_register, read32_checked};
use crate::gpu::gk104_disp::{aux_dpcd_read, aux_dpcd_write, GK104_AUX_PORTS};
use crate::gpu::gk104_disp_modeset::VbiosOutput;
use crate::gpu::gk104_disp_super::{mask, SORS};
use crate::gpu::gk104_vbios_script::{run_script, ScriptContext, ScriptHost};
use crate::le;
use crate::rmapi::status::{INVALID_ARGUMENT, INVALID_DATA, OBJECT_NOT_FOUND, TIMEOUT};

/// GF119/GK104 SOR clock & DisplayPort link/pad registers (`nouveau` `gf119.c`, `g94.c`).
const NV_PDISP_CLK_REM_SOR_BASE: u32 = 0x0061_2300;
const CLK_SOR_LINK_BW_MASK: u32 = 0x007c_0000;
const NV_PDISP_SOR_BASE: u32 = 0x0061_c000;
const NV_PDISP_SOR_STRIDE: u32 = 0x0800;
const SOR_DP_PWR_TRIGGER_OFF: u32 = 0x0034;
const SOR_DP_LINKCTL0_OFF: u32 = 0x010c;
const SOR_DP_LINKCTL_MASK: u32 = 0x401f_4000;
const SOR_DP_TPG_OFF: u32 = 0x0110;
const SOR_DP_TPG_NORMAL: u32 = 0x1010_1010;
const SOR_LANE_DRIVE_CURRENT0_OFF: u32 = 0x0118;
const SOR_LANE_PREEMPHASIS0_OFF: u32 = 0x0120;
const SOR_DP_PADCTL0_OFF: u32 = 0x0130;
const SOR_DP_LANE_POSTCURSOR_OFF: u32 = 0x013c;

/// Logical lane to register byte (`nouveau` `gf119_sor_dp.lanes`).
const LANE_BYTE: [u32; 4] = [2, 1, 0, 3];
const DRIVE_ENTRY_PU_MASK: u32 = 0x0000_ff00;

const DPCD_CAPS: u32 = 0x0_0000;
const DPCD_LINK_BW_SET: u32 = 0x0_0100;
const DPCD_PATTERN_SET: u32 = 0x0_0102;
const DPCD_LANE_SET: u32 = 0x0_0103;
const DPCD_POSTCURSOR_SET: u32 = 0x0_010f;
const DPCD_LANE_STATUS: u32 = 0x0_0202;
const DPCD_ADJUST_REQUEST: u32 = 0x0_0206;
const DPCD_POSTCURSOR_STATUS: u32 = 0x0_020c;
const DPCD_SET_POWER: u32 = 0x0_0600;
const DP_SET_POWER_D0: u8 = 0x01;
/// DP 1.1 allows up to 1 ms for a sink to exit power-saving after a D0 write.
const DP_SET_POWER_WAKE_US: u32 = 1000;

const CAP_ENHANCED_FRAME: u8 = 0x80;
const CAP_TPS3: u8 = 0x40;
const CAP_DOWNSPREAD: u8 = 0x01;
const PATTERN_FIELD: u8 = 0x0f;
const SCRAMBLING_DISABLE: u8 = 0x20;
const MAX_REACHED: u8 = 0x04;
const LANE_CR_DONE: u8 = 0x01;
const LANE_EQ_DONE: u8 = 0x02;
const LANE_SYMBOL_LOCKED: u8 = 0x04;
const INTERLANE_ALIGNED: u8 = 0x01;

/// Link rate codes, fastest first: HBR2, HBR, RBR.
const RATES: [u8; 3] = [0x14, 0x0a, 0x06];
const LANE_COUNTS: [u8; 3] = [4, 2, 1];
/// Hard cap on total clock-recovery iterations (4 swing levels x 5 tries) so an
/// oscillating sink cannot loop indefinitely.
const MAX_CR_TOTAL_TRIES: u32 = 20;

pub const STATUS_TRAINING_FAILED: NvStatus = TIMEOUT;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrainOutcome {
    Locked,
    Retry,
}

/// The DisplayPort output to train.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DpPort {
    pub sor: u8,
    /// `1` (Link A) or `2` (Link B).
    pub link: u8,
    pub aux_port: u8,
    pub connector_type: u8,
}

/// The mode the link has to carry.
#[derive(Clone, Copy, Debug)]
pub struct DpMode {
    pub khz: u32,
    pub bits_per_pixel: u8,
}

/// A trained link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DpLink {
    pub lanes: u8,
    pub bw: u8,
}

/// Active lane power mask for `SOR_DP_PADCTL0` (`nouveau` `g94_sor_dp_power`).
const fn dp_lane_mask(lanes: u8) -> u32 {
    let mut bits = 0u32;
    let mut i = 0usize;
    while i < lanes as usize && i < LANE_BYTE.len() {
        bits |= 1u32 << LANE_BYTE[i];
        i += 1;
    }
    bits
}

struct Trainer<'a, H: ScriptHost, F: FnMut(u32)> {
    rom: &'a [u8],
    io: &'a mut H,
    delay_us: F,
    port: DpPort,
    output: VbiosOutput,
    /// This output's entry in the DisplayPort info table (`v0x40`).
    entry: usize,
    entry_header: usize,
    table: usize,
    dpcd: [u8; 16],
    lanes: u8,
    conf: [u8; 4],
    postcursor_conf: [u8; 2],
    status: [u8; 6],
    postcursor_status: u8,
}

/// Trains the link at the fastest rate that works, using no more lanes or speed
/// than the sink and the board allow and no fewer than `mode` needs.
pub fn train<H: ScriptHost>(
    rom: &[u8],
    io: &mut H,
    port: DpPort,
    mode: DpMode,
    delay_us: impl FnMut(u32),
) -> Result<DpLink, NvStatus> {
    if mode.khz == 0 || mode.bits_per_pixel == 0 {
        return Err(INVALID_ARGUMENT);
    }
    let (output, table, entry, entry_header) = board_output(rom, port)?;
    let mut t = Trainer {
        rom,
        io,
        delay_us,
        port,
        output,
        entry,
        entry_header,
        table,
        dpcd: [0; 16],
        lanes: 0,
        conf: [0; 4],
        postcursor_conf: [0; 2],
        status: [0; 6],
        postcursor_status: 0,
    };
    t.dpcd_read(DPCD_CAPS, 16)?;
    // DP_SET_POWER (0x600) was introduced in DPCD 1.1; wait 1 ms for wake-up.
    if t.dpcd[0] >= 0x11 {
        t.dpcd_write(DPCD_SET_POWER, &[DP_SET_POWER_D0])?;
        (t.delay_us)(DP_SET_POWER_WAKE_US);
    }

    let max_bw = t.dpcd[1].min(output.dp_max_bw);
    let max_lanes = (t.dpcd[2] & 0x1f).min(output.dp_max_lanes);
    let mode_rate = u64::from(mode.khz) * u64::from(mode.bits_per_pixel);

    let spread = if (t.dpcd[3] & CAP_DOWNSPREAD) != 0 {
        11
    } else {
        13
    };
    t.entry_script(spread)?;
    t.entry_script(5)?; // BeforeLinkTraining

    let mut result = Err(STATUS_TRAINING_FAILED);
    'configs: for bw in RATES {
        for lanes in LANE_COUNTS {
            // Compare before dividing by 8 so integer truncation cannot hide an excess.
            let capacity_bits = u64::from(bw) * 27_000 * 8 * u64::from(lanes);
            if bw > max_bw || lanes > max_lanes || capacity_bits < mode_rate {
                continue;
            }
            match t.train_at(bw, lanes) {
                Ok(TrainOutcome::Locked) => {
                    result = Ok(DpLink { lanes, bw });
                    break 'configs;
                }
                // A link that will not train is retried slower; any hard
                // hardware, AUX, or PRI error stops here.
                Ok(TrainOutcome::Retry) => {}
                Err(e) => {
                    result = Err(e);
                    break 'configs;
                }
            }
        }
    }
    // AfterLinkTraining runs whether or not the link trained.
    let after = t.entry_script(7);
    result.and_then(|link| after.map(|()| link))
}

/// The ROM's description of `port`, with its DisplayPort table, entry, and entry header length.
fn board_output(rom: &[u8], port: DpPort) -> Result<(VbiosOutput, usize, usize, usize), NvStatus> {
    if port.sor >= SORS || !matches!(port.link, 1 | 2) || port.aux_port >= GK104_AUX_PORTS {
        return Err(INVALID_ARGUMENT);
    }
    let protocol = if port.link == 2 { 9 } else { 8 };
    let output = VbiosOutput::find(rom, port.sor, protocol).ok_or(OBJECT_NOT_FOUND)?;
    let (table, entry) = output.dp_entry(rom).ok_or(OBJECT_NOT_FOUND)?;
    let hdr_off = table.checked_add(4).ok_or(OBJECT_NOT_FOUND)?;
    let entry_header = usize::from(*rom.get(hdr_off).ok_or(OBJECT_NOT_FOUND)?);
    Ok((output, table, entry, entry_header))
}

fn script_context(rom: &[u8], port: DpPort, output: &VbiosOutput) -> ScriptContext {
    ScriptContext {
        head: None,
        or: Some(port.sor),
        link: Some(port.link),
        connector_type: Some(port.connector_type),
        aux_port: Some(port.aux_port),
        dp_flags: output.dp_flags(rom),
    }
}

/// Runs the board's script for a link going out of use.
pub fn disable<H: ScriptHost>(rom: &[u8], io: &mut H, port: DpPort) -> Result<(), NvStatus> {
    let (output, _, entry, entry_header) = board_output(rom, port)?;
    if entry_header < 17 {
        return Err(OBJECT_NOT_FOUND);
    }
    let ptr = entry.checked_add(15).ok_or(OBJECT_NOT_FOUND)?;
    let at = le::get::u16(rom, ptr).ok_or(OBJECT_NOT_FOUND)?;
    let context = script_context(rom, port, &output);
    run_script(rom, usize::from(at), context, io)
}

impl<H: ScriptHost, F: FnMut(u32)> Trainer<'_, H, F> {
    fn dpcd_read(&mut self, address: u32, len: usize) -> Result<(), NvStatus> {
        let mut data = [0u8; 16];
        let got = aux_dpcd_read(
            self.io,
            self.port.aux_port,
            address,
            &mut data[..len],
            &mut self.delay_us,
        )?;
        if got != len {
            return Err(INVALID_DATA);
        }
        let target: &mut [u8] = match address {
            DPCD_CAPS => &mut self.dpcd,
            DPCD_LANE_STATUS => &mut self.status[..3],
            DPCD_ADJUST_REQUEST => &mut self.status[4..6],
            DPCD_POSTCURSOR_STATUS => core::slice::from_mut(&mut self.postcursor_status),
            _ => return Ok(()),
        };
        le::idx::copy(target, &data[..len]);
        Ok(())
    }

    fn dpcd_write(&mut self, address: u32, data: &[u8]) -> Result<(), NvStatus> {
        let wrote = aux_dpcd_write(
            self.io,
            self.port.aux_port,
            address,
            data,
            &mut self.delay_us,
        )?;
        if wrote != data.len() {
            return Err(INVALID_DATA);
        }
        Ok(())
    }

    fn script(&mut self, at: usize) -> Result<(), NvStatus> {
        let context = script_context(self.rom, self.port, &self.output);
        run_script(self.rom, at, context, self.io)
    }

    /// Runs the script whose pointer is at `offset` in the output's entry.
    fn entry_script(&mut self, offset: usize) -> Result<(), NvStatus> {
        if offset
            .checked_add(2)
            .is_none_or(|end| end > self.entry_header)
        {
            return Err(OBJECT_NOT_FOUND);
        }
        let ptr = self.entry.checked_add(offset).ok_or(OBJECT_NOT_FOUND)?;
        let at = le::get::u16(self.rom, ptr).ok_or(OBJECT_NOT_FOUND)?;
        self.script(usize::from(at))
    }

    /// The source side script for link rate `bw` (the entry's `lnkcmp` list,
    /// fastest first, 3 bytes per entry in DP table `v0x40`).
    fn rate_script(&self, bw: u8) -> Result<usize, NvStatus> {
        if self.entry_header < 11 {
            return Err(OBJECT_NOT_FOUND);
        }
        let ptr = self.entry.checked_add(9).ok_or(OBJECT_NOT_FOUND)?;
        let mut at = usize::from(le::get::u16(self.rom, ptr).ok_or(OBJECT_NOT_FOUND)?);
        if at == 0 {
            return Ok(0);
        }
        for _ in 0..16 {
            if bw >= *self.rom.get(at).ok_or(OBJECT_NOT_FOUND)? {
                let script_off = at.checked_add(1).ok_or(OBJECT_NOT_FOUND)?;
                let script = le::get::u16(self.rom, script_off).ok_or(OBJECT_NOT_FOUND)?;
                return Ok(usize::from(script));
            }
            at = at.checked_add(3).ok_or(OBJECT_NOT_FOUND)?;
        }
        Err(OBJECT_NOT_FOUND)
    }

    fn sor_base(&self) -> u32 {
        NV_PDISP_SOR_BASE + u32::from(self.port.sor) * NV_PDISP_SOR_STRIDE
    }

    /// Per-link registers: link B sits `0x80` above link A.
    fn link_base(&self) -> u32 {
        self.sor_base() + if self.port.link == 2 { 0x80 } else { 0 }
    }

    /// `gf119_sor_dp_links` and `g94_sor_dp_power`.
    fn set_source_link(&mut self, bw: u8) -> Result<(), NvStatus> {
        let clock = NV_PDISP_CLK_REM_SOR_BASE + u32::from(self.port.sor) * NV_PDISP_SOR_STRIDE;
        mask(self.io, clock, CLK_SOR_LINK_BW_MASK, u32::from(bw) << 18)?;

        let enhanced = if (self.dpcd[2] & CAP_ENHANCED_FRAME) != 0 {
            1 << 14
        } else {
            0
        };
        let link = self.link_base() + SOR_DP_LINKCTL0_OFF;
        let lanes = ((1u32 << self.lanes) - 1) << 16;
        mask(self.io, link, SOR_DP_LINKCTL_MASK, lanes | enhanced)?;

        let pad = self.link_base() + SOR_DP_PADCTL0_OFF;
        mask(self.io, pad, 0xf, dp_lane_mask(self.lanes))?;
        let trigger = self.sor_base() + SOR_DP_PWR_TRIGGER_OFF;
        mask(self.io, trigger, 0, 0x8000_0000)?;
        poll_register(self.io, trigger, 200_000, 10, &mut self.delay_us, |v| {
            (v & 0x8000_0000) == 0
        })?;
        Ok(())
    }

    /// Source and sink training pattern; 0 is normal operation.
    fn pattern(&mut self, pattern: u8) -> Result<(), NvStatus> {
        let source = if pattern == 0 {
            SOR_DP_TPG_NORMAL
        } else {
            u32::from(pattern) * 0x0101_0101
        };
        let reg = self.sor_base() + SOR_DP_TPG_OFF;
        mask(self.io, reg, 0x1f1f_1f1f, source)?;

        let mut sink = [0u8; 1];
        let got = aux_dpcd_read(
            self.io,
            self.port.aux_port,
            DPCD_PATTERN_SET,
            &mut sink,
            &mut self.delay_us,
        )?;
        if got != 1 {
            return Err(INVALID_DATA);
        }
        let scrambling = if pattern != 0 { SCRAMBLING_DISABLE } else { 0 };
        let value = (sink[0] & !(PATTERN_FIELD | SCRAMBLING_DISABLE)) | pattern | scrambling;
        self.dpcd_write(DPCD_PATTERN_SET, &[value])
    }

    /// The board's `(post cursor, current, pre-emphasis, pull-up)` for a level.
    fn drive_entry(&self, pc: u8, swing: u8, pre: u8) -> Result<[u8; 4], NvStatus> {
        const SWING_FIRST: [usize; 4] = [0, 4, 7, 9];
        let swing_idx = usize::from(swing & 3);
        let pre_idx = usize::from(pre & 3);
        if swing_idx + pre_idx > 3 {
            return Err(INVALID_ARGUMENT);
        }
        let byte = |at: usize| self.rom.get(at).copied().ok_or(OBJECT_NOT_FOUND);
        let tbl_byte = |off: usize| -> Result<u8, NvStatus> {
            byte(self.table.checked_add(off).ok_or(OBJECT_NOT_FOUND)?)
        };
        let header = usize::from(tbl_byte(1)?);
        let size = usize::from(tbl_byte(2)?);
        let count = usize::from(tbl_byte(3)?);
        let entry_header = tbl_byte(4)?;
        let block_entries = usize::from(tbl_byte(5)?);
        let entry_size = usize::from(tbl_byte(6)?);
        let blocks = usize::from(tbl_byte(7)?);
        if header < 8 || entry_size < 4 {
            return Err(OBJECT_NOT_FOUND);
        }
        let entries = blocks.checked_mul(block_entries).ok_or(OBJECT_NOT_FOUND)?;

        let mut index = usize::from(pc & 3) * 10 + SWING_FIRST[swing_idx] + pre_idx;
        if entry_header >= 0x12 {
            let block_off = self.entry.checked_add(0x11).ok_or(OBJECT_NOT_FOUND)?;
            let block_sel = usize::from(byte(block_off)?);
            let block_stride = block_sel.checked_mul(40).ok_or(OBJECT_NOT_FOUND)?;
            index = index.checked_add(block_stride).ok_or(OBJECT_NOT_FOUND)?;
        }
        if index >= entries {
            return Err(OBJECT_NOT_FOUND);
        }
        let outp_bytes = size.checked_mul(count).ok_or(OBJECT_NOT_FOUND)?;
        let entry_off = index.checked_mul(entry_size).ok_or(OBJECT_NOT_FOUND)?;
        let at = self
            .table
            .checked_add(header)
            .and_then(|v| v.checked_add(outp_bytes))
            .and_then(|v| v.checked_add(entry_off))
            .ok_or(OBJECT_NOT_FOUND)?;
        Ok([
            byte(at)?,
            byte(at.checked_add(1).ok_or(OBJECT_NOT_FOUND)?)?,
            byte(at.checked_add(2).ok_or(OBJECT_NOT_FOUND)?)?,
            byte(at.checked_add(3).ok_or(OBJECT_NOT_FOUND)?)?,
        ])
    }

    /// `gf119_sor_dp_drive` for logical lane `lane`.
    fn drive_lane(&mut self, lane: usize, entry: [u8; 4]) -> Result<(), NvStatus> {
        let [pc, current, pre, pull_up] = entry.map(u32::from);
        let base = self.link_base();
        let shift = LANE_BYTE[lane] * 8;
        let field = 0xff << shift;
        mask(
            self.io,
            base + SOR_LANE_DRIVE_CURRENT0_OFF,
            field,
            current << shift,
        )?;
        mask(
            self.io,
            base + SOR_LANE_PREEMPHASIS0_OFF,
            field,
            pre << shift,
        )?;
        // One pull-up serves every lane: the highest wins.
        let pad = base + SOR_DP_PADCTL0_OFF;
        let value = read32_checked(self.io, pad)?;
        let value = if (value & DRIVE_ENTRY_PU_MASK) < (pull_up << 8) || lane == 0 {
            (value & !DRIVE_ENTRY_PU_MASK) | (pull_up << 8)
        } else {
            value
        };
        self.io.write32(pad, value)?;
        mask(
            self.io,
            base + SOR_DP_LANE_POSTCURSOR_OFF,
            field,
            pc << shift,
        )
    }

    /// Applies what the sink asked for on every lane and tells it so.
    fn drive(&mut self, postcursor: bool) -> Result<(), NvStatus> {
        self.postcursor_conf = [0; 2];
        for i in 0..usize::from(self.lanes) {
            let request = (self.status[4 + (i >> 1)] >> ((i & 1) * 4)) & 0xf;
            let mut pc = (self.postcursor_status >> (i * 2)) & 0x3;
            let mut pre = (request & 0x0c) >> 2;
            let mut swing = request & 0x03;
            let highest_swing = 3 - pre;

            if pc >= 3 {
                pc = 3 | MAX_REACHED;
            }
            if pre >= 3 {
                pre = 3 | MAX_REACHED;
                swing = 3 - (pre & 3);
            } else if swing >= highest_swing {
                swing = highest_swing | MAX_REACHED;
            }
            self.conf[i] = (pre << 3) | swing;
            self.postcursor_conf[i >> 1] |= pc << ((i & 1) * 4);

            let entry = self.drive_entry(pc & 3, swing & 3, pre & 3)?;
            self.drive_lane(i, entry)?;
        }
        let conf = self.conf;
        self.dpcd_write(DPCD_LANE_SET, &conf)?;
        if postcursor {
            let conf = self.postcursor_conf;
            self.dpcd_write(DPCD_POSTCURSOR_SET, &conf)?;
        }
        Ok(())
    }

    fn sense(&mut self, postcursor: bool, delay_us: u32) -> Result<(), NvStatus> {
        (self.delay_us)(delay_us);
        self.dpcd_read(DPCD_LANE_STATUS, 3)?;
        self.dpcd_read(DPCD_ADJUST_REQUEST, 2)?;
        if postcursor {
            // A sink that NACKs DPCD 0x20c is taken to ask for no postcursor2,
            // while hard transport/PRI errors propagate immediately.
            match self.dpcd_read(DPCD_POSTCURSOR_STATUS, 1) {
                Ok(()) => {}
                Err(INVALID_DATA) => self.postcursor_status = 0,
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }

    fn lane_status(&self, lane: usize) -> u8 {
        (self.status[lane >> 1] >> ((lane & 1) * 4)) & 0xf
    }

    /// The sink's requested read interval, or `default` when it gives none.
    fn interval_us(&self, default: u32) -> u32 {
        match u32::from(self.dpcd[0xe] & 0x7f) * 4000 {
            0 => default,
            us => us,
        }
    }

    fn clock_recovery(&mut self) -> Result<TrainOutcome, NvStatus> {
        self.pattern(1)?;
        let delay = if self.dpcd[0] < 0x14 {
            self.interval_us(100)
        } else {
            100
        };
        let mut swing = self.conf[0] & 0x03;
        let mut tries = 0u32;
        let mut total = 0u32;
        while tries < 5 && total < MAX_CR_TOTAL_TRIES {
            self.drive(false)?;
            self.sense(false, delay)?;
            let mut done = true;
            for i in 0..usize::from(self.lanes) {
                if (self.lane_status(i) & LANE_CR_DONE) == 0 {
                    done = false;
                    // Nothing higher left to try on this lane.
                    if (self.conf[i] & MAX_REACHED) != 0 {
                        return Ok(TrainOutcome::Retry);
                    }
                    break;
                }
            }
            if done {
                return Ok(TrainOutcome::Locked);
            }
            if (self.conf[0] & 0x03) != swing {
                swing = self.conf[0] & 0x03;
                tries = 0;
            }
            tries += 1;
            total += 1;
        }
        Ok(TrainOutcome::Retry)
    }

    fn equalization(&mut self, postcursor: bool) -> Result<TrainOutcome, NvStatus> {
        let pattern = if self.dpcd[0] >= 0x12 && (self.dpcd[2] & CAP_TPS3) != 0 {
            3
        } else {
            2
        };
        self.pattern(pattern)?;
        let delay = self.interval_us(400);
        for attempt in 0..=5 {
            if attempt > 0 {
                self.drive(postcursor)?;
            }
            self.sense(postcursor, delay)?;
            let mut equalized = (self.status[2] & INTERLANE_ALIGNED) != 0;
            for i in 0..usize::from(self.lanes) {
                let lane = self.lane_status(i);
                if (lane & LANE_CR_DONE) == 0 {
                    return Ok(TrainOutcome::Retry);
                }
                equalized &= (lane & LANE_EQ_DONE) != 0 && (lane & LANE_SYMBOL_LOCKED) != 0;
            }
            if equalized {
                return Ok(TrainOutcome::Locked);
            }
        }
        Ok(TrainOutcome::Retry)
    }

    fn train_at(&mut self, bw: u8, lanes: u8) -> Result<TrainOutcome, NvStatus> {
        self.lanes = lanes;
        self.conf = [0; 4];
        self.status = [0; 6];
        self.postcursor_status = 0;
        let script = self.rate_script(bw)?;
        self.script(script)?;
        self.set_source_link(bw)?;

        let enhanced = self.dpcd[2] & CAP_ENHANCED_FRAME;
        self.dpcd_write(DPCD_LINK_BW_SET, &[bw, lanes | enhanced])?;
        let postcursor = (self.dpcd[2] & CAP_TPS3) != 0;
        let result = match self.clock_recovery() {
            Ok(TrainOutcome::Locked) => self.equalization(postcursor),
            other => other,
        };
        let pat_clear = self.pattern(0);
        match result {
            Ok(outcome) => {
                pat_clear?;
                Ok(outcome)
            }
            // Preserve the original hard transport/PRI error even if cleanup also fails.
            Err(err) => {
                crate::discard::status(pat_clear);
                Err(err)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::collections::BTreeMap;
    use std::vec;
    use std::vec::Vec;

    use super::*;
    use crate::gpu::gk104_disp::{
        GK104_AUX_CTL_RESET, GK104_AUX_CTL_TRANSACTREQ, GK104_AUX_STAT_HPD_PLUGGED,
    };
    use crate::gpu::registers::RegisterIo;
    use crate::rmapi::status::INVALID_STATE;

    const DCB_MAGIC: u32 = 0x4edc_bdcb;

    /// GPU registers plus a DisplayPort sink behind AUX port 1.
    struct Sink {
        regs: BTreeMap<u32, u32>,
        dpcd: BTreeMap<u32, u8>,
        /// Swing level each lane needs before it reports clock recovery.
        needs_swing: u8,
        /// When true, alternates requested swing between 0 and 1 on every adjust read.
        oscillate_swing: bool,
        osc_phase: u8,
        /// Link rates above this never equalize.
        best_bw: u8,
        /// Optional override on AUX_STAT received byte count (to test short DPCD reads).
        short_recv: Option<u32>,
        /// Optional PRI fault returned on the `NV_PDISP_SOR_DP_TPG` read after CR starts.
        fault_tpg_after: Option<usize>,
        tpg_reads: usize,
        /// When true, the lane-power trigger bit never clears (`TIMEOUT` in `set_source_link`).
        stuck_pwr_trigger: bool,
        pwr_trigger_writes: usize,
        ctl_read: u32,
        last_recv: u32,
        patterns: Vec<u8>,
    }

    impl Sink {
        fn new() -> Self {
            let mut dpcd = BTreeMap::new();
            for (address, value) in [(0, 0x12), (1, 0x14), (2, 0x84), (3, 0x01)] {
                dpcd.insert(address, value);
            }
            Self {
                regs: BTreeMap::new(),
                dpcd,
                needs_swing: 1,
                oscillate_swing: false,
                osc_phase: 0,
                best_bw: 0x14,
                short_recv: None,
                fault_tpg_after: None,
                tpg_reads: 0,
                stuck_pwr_trigger: false,
                pwr_trigger_writes: 0,
                ctl_read: 0,
                last_recv: 0,
                patterns: Vec::new(),
            }
        }

        fn sink(&self, address: u32) -> u8 {
            self.dpcd.get(&address).copied().unwrap_or(0)
        }

        /// Status and adjust-request bytes follow from what was written.
        fn answer(&mut self, address: u32) -> u8 {
            let pattern = self.sink(DPCD_PATTERN_SET) & PATTERN_FIELD;
            let recovered =
                !self.oscillate_swing && (self.sink(DPCD_LANE_SET) & 3) >= self.needs_swing;
            let equalized =
                recovered && pattern >= 2 && self.sink(DPCD_LINK_BW_SET) <= self.best_bw;
            let lane = u8::from(recovered) | if equalized { 0x06 } else { 0 };
            match address {
                0x202 | 0x203 => lane * 0x11,
                0x204 => u8::from(equalized),
                0x206 | 0x207 => {
                    if self.oscillate_swing {
                        let s = self.osc_phase & 1;
                        if address == 0x206 {
                            self.osc_phase = self.osc_phase.wrapping_add(1);
                        }
                        s * 0x11
                    } else {
                        self.needs_swing * 0x11
                    }
                }
                _ => self.sink(address),
            }
        }

        fn transfer(&mut self, ctl: u32) {
            let command = (ctl >> 12) & 0xf;
            let len = (ctl & 0xf) + 1;
            let address = self.regs[&0xe530];
            self.last_recv = self.short_recv.unwrap_or(len);
            for i in 0..len {
                let reg = (i / 4) * 4;
                let shift = (i % 4) * 8;
                if command == 9 {
                    let byte = u32::from(self.answer(address + i));
                    let word = self.regs.entry(0xe520 + reg).or_insert(0);
                    *word = (*word & !(0xff << shift)) | (byte << shift);
                } else if command == 8 {
                    let byte = (self.regs[&(0xe510 + reg)] >> shift) as u8;
                    self.dpcd.insert(address + i, byte);
                    if address + i == DPCD_PATTERN_SET {
                        self.patterns.push(byte & PATTERN_FIELD);
                    }
                }
            }
        }
    }

    impl RegisterIo for Sink {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            if offset == 0x61_d110 {
                self.tpg_reads += 1;
                if self.fault_tpg_after == Some(self.tpg_reads) {
                    return Ok(0xbadf_1100);
                }
            }
            Ok(match offset {
                0xe534 => self.ctl_read,
                0xe538 => GK104_AUX_STAT_HPD_PLUGGED | (self.last_recv & 0x1f),
                _ => self.regs.get(&offset).copied().unwrap_or(0),
            })
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            if offset == 0xe534 {
                if (value & 0x0030_0000) == 0 {
                    self.ctl_read = 0;
                } else if (value & 0x0030_0000) == 0x0010_0000 {
                    self.ctl_read = 0x0100_0000;
                }
                if (value & GK104_AUX_CTL_TRANSACTREQ) != 0 && (value & GK104_AUX_CTL_RESET) == 0 {
                    self.transfer(value);
                }
            } else if (offset & 0xffff_e7ff) == 0x0061_c034 {
                self.pwr_trigger_writes += 1;
                if self.stuck_pwr_trigger {
                    self.regs.insert(offset, value | 0x8000_0000);
                }
            } else {
                self.regs.insert(offset, value);
            }
            Ok(())
        }
    }

    impl ScriptHost for Sink {
        fn delay_us(&mut self, _: u32) {}

        fn crtc_read(&mut self, _: u8, _: u8) -> Result<u8, NvStatus> {
            Ok(0)
        }

        fn crtc_write(&mut self, _: u8, _: u8, _: u8) -> Result<(), NvStatus> {
            Ok(())
        }

        fn dpcd_read(&mut self, _: u8, addr: u32) -> Result<u8, NvStatus> {
            Ok(self.sink(addr))
        }

        fn dpcd_write(&mut self, _: u8, addr: u32, value: u8) -> Result<(), NvStatus> {
            self.dpcd.insert(addr, value);
            Ok(())
        }
    }

    fn put(rom: &mut [u8], at: usize, bytes: &[u8]) {
        rom[at..at + bytes.len()].copy_from_slice(bytes);
    }

    /// DisplayPort outputs on SOR 2 link A (entry 0) and SOR 2 link B (entry 1),
    /// their info table entries, scripts marking `0x610100 + n * 4`, and a
    /// 40-entry drive table.
    fn board() -> Vec<u8> {
        let mut rom = vec![0u8; 0x1000];
        put(&mut rom, 0x36, &0x100u16.to_le_bytes());
        // DCB 4.0 header: ver=0x40, hdr=10, count=2, size=8, magic at +6.
        put(&mut rom, 0x100, &[0x40, 10, 2, 8, 0, 0]);
        put(&mut rom, 0x106, &DCB_MAGIC.to_le_bytes());
        // Entry 0 (0x10a): DP on SOR 2 link A, up to HBR2 on 4 lanes.
        put(&mut rom, 0x10a, &0x0400_0f06u32.to_le_bytes());
        put(&mut rom, 0x10e, &0x0f40_0010u32.to_le_bytes());
        // Entry 1 (0x112): DP on SOR 2 link B, up to HBR2 on 4 lanes.
        put(&mut rom, 0x112, &0x0400_0f06u32.to_le_bytes());
        put(&mut rom, 0x116, &0x0f40_0020u32.to_le_bytes());

        put(&mut rom, 0x40, b"\xff\xb8BIT\x00");
        put(&mut rom, 0x48, &[12, 6, 1]);
        rom[0x4b] = rom[0x40..0x4b]
            .iter()
            .fold(0u8, |sum, &b| sum.wrapping_sub(b));
        put(&mut rom, 0x4c, &[b'd', 1, 2, 0, 0x80, 0]);
        put(&mut rom, 0x80, &0x200u16.to_le_bytes());
        // DP table: ver=0x40, hdr=8, size=2, count=2, entry_hdr=18, 40 entries x 4 bytes x 1 block.
        put(&mut rom, 0x200, &[0x40, 8, 2, 2, 18, 40, 4, 1]);
        put(&mut rom, 0x208, &0x300u16.to_le_bytes());
        put(&mut rom, 0x20a, &0x320u16.to_le_bytes());

        for (entry_at, mask_lo) in [(0x300usize, 0x44u8), (0x320usize, 0x84u8)] {
            put(&mut rom, entry_at, &[6, 0, mask_lo, 0x0f, 1]);
            let pointers: [(usize, u16); 6] = [
                (5, 0x400),  // before training
                (7, 0x410),  // after training
                (9, 0x380),  // rate list
                (11, 0x420), // spread on
                (13, 0x430), // spread off
                (15, 0x440), // disable
            ];
            for (at, script) in pointers {
                put(&mut rom, entry_at + at, &script.to_le_bytes());
            }
        }
        put(&mut rom, 0x380, &[0x14, 0x50, 0x04, 0x06, 0x60, 0x04]);
        for n in 0..8u32 {
            let at = 0x400 + n as usize * 0x10;
            rom[at] = 0x7a;
            put(&mut rom, at + 1, &(0x61_0100 + n * 4).to_le_bytes());
            put(&mut rom, at + 5, &n.to_le_bytes());
            rom[at + 9] = 0x71;
        }
        for i in 0..40usize {
            put(
                &mut rom,
                0x20c + i * 4,
                &[0, 0x10 + i as u8, 0x20 + i as u8, 0x30],
            );
        }
        rom
    }

    const PORT: DpPort = DpPort {
        sor: 2,
        link: 1,
        aux_port: 1,
        connector_type: 0x46,
    };
    const WUXGA: DpMode = DpMode {
        khz: 154_000,
        bits_per_pixel: 24,
    };

    #[test]
    fn trains_at_the_fastest_rate_with_the_level_the_sink_asks_for() {
        let rom = board();
        let mut io = Sink::new();
        let mut delays = Vec::new();
        assert_eq!(
            train(&rom, &mut io, PORT, WUXGA, |us| delays.push(us)),
            Ok(DpLink { lanes: 4, bw: 0x14 })
        );
        // DPCD 1.2 sink receives SET_POWER=D0 followed by the 1 ms wake-up delay.
        assert_eq!(io.dpcd.get(&DPCD_SET_POWER), Some(&DP_SET_POWER_D0));
        assert_eq!(delays.first(), Some(&DP_SET_POWER_WAKE_US));
        // Spread on (2), before (0), rate script for HBR2 (5), after (1); no others.
        let marks: Vec<u32> = (0..8u32)
            .filter(|n| io.regs.contains_key(&(0x61_0100 + n * 4)))
            .collect();
        assert_eq!(marks, [0, 1, 2, 5]);
        assert_eq!(io.patterns, [1, 2, 0]);
        assert_eq!(io.sink(DPCD_LINK_BW_SET + 1), 0x84);
        // Swing 1 everywhere is drive entry 4: current 0x14, pre-emphasis 0x24.
        assert_eq!(io.regs[&0x61_d118], 0x1414_1414);
        assert_eq!(io.regs[&0x61_d120], 0x2424_2424);
        assert_eq!(io.regs[&0x61_d130], 0x300f);
        assert_eq!(io.regs[&0x61_d10c], 0x000f_4000);
        assert_eq!(io.regs[&0x61_3300], 0x0050_0000);
        assert_eq!(io.regs[&0x61_d110], SOR_DP_TPG_NORMAL & 0x1f1f_1f1f);

        // Link B programs per-link registers +0x80 above link A, and disable() runs script 4.
        let port_b = DpPort { link: 2, ..PORT };
        let mut io_b = Sink::new();
        assert_eq!(
            train(&rom, &mut io_b, port_b, WUXGA, |_| {}),
            Ok(DpLink { lanes: 4, bw: 0x14 })
        );
        assert_eq!(io_b.regs[&0x61_d198], 0x1414_1414);
        assert_eq!(io_b.regs[&0x61_d18c], 0x000f_4000);
        disable(&rom, &mut io_b, port_b).unwrap();
        assert_eq!(io_b.regs[&0x61_0110], 4);
    }

    #[test]
    fn a_sink_with_the_third_pattern_gets_it() {
        let mut io = Sink::new();
        io.dpcd.insert(2, 0x84 | CAP_TPS3);
        assert!(train(&board(), &mut io, PORT, WUXGA, |_| {}).is_ok());
        assert_eq!(io.patterns, [1, 3, 0]);
    }

    #[test]
    fn falls_back_to_a_slower_rate_and_reports_a_dead_link() {
        let rom = board();
        let mut io = Sink::new();
        io.best_bw = 0x0a;
        assert_eq!(
            train(&rom, &mut io, PORT, WUXGA, |_| {}),
            Ok(DpLink { lanes: 4, bw: 0x0a })
        );
        // No swing level satisfies it: every configuration fails, and AfterLinkTraining runs.
        let mut io = Sink::new();
        io.needs_swing = 4;
        assert_eq!(
            train(&rom, &mut io, PORT, WUXGA, |_| {}),
            Err(STATUS_TRAINING_FAILED)
        );
        assert_eq!(io.regs.get(&0x61_0104), Some(&1));

        // A port the board does not have.
        let wrong = DpPort { sor: 1, ..PORT };
        assert_eq!(
            train(&rom, &mut io, wrong, WUXGA, |_| {}),
            Err(OBJECT_NOT_FOUND)
        );
    }

    #[test]
    fn invalid_inputs_short_dpcd_oscillating_sink_and_pri_faults_fail_closed() {
        let rom = board();
        let mut io = Sink::new();

        // Invalid port/mode inputs are rejected before touching hardware.
        for bad_port in [
            DpPort { sor: 4, ..PORT },
            DpPort { link: 0, ..PORT },
            DpPort { link: 3, ..PORT },
            DpPort {
                aux_port: 4,
                ..PORT
            },
        ] {
            assert_eq!(
                train(&rom, &mut io, bad_port, WUXGA, |_| {}),
                Err(INVALID_ARGUMENT)
            );
            assert_eq!(disable(&rom, &mut io, bad_port), Err(INVALID_ARGUMENT));
        }
        for bad_mode in [
            DpMode { khz: 0, ..WUXGA },
            DpMode {
                bits_per_pixel: 0,
                ..WUXGA
            },
        ] {
            assert_eq!(
                train(&rom, &mut io, PORT, bad_mode, |_| {}),
                Err(INVALID_ARGUMENT)
            );
        }
        assert!(io.regs.is_empty());

        // Short DPCD read fails closed with INVALID_DATA.
        let mut short_io = Sink::new();
        short_io.short_recv = Some(4);
        assert_eq!(
            train(&rom, &mut short_io, PORT, WUXGA, |_| {}),
            Err(INVALID_DATA)
        );

        // Oscillating swing requests terminate cleanly at MAX_CR_TOTAL_TRIES.
        let mut osc_io = Sink::new();
        osc_io.oscillate_swing = true;
        assert_eq!(
            train(&rom, &mut osc_io, PORT, WUXGA, |_| {}),
            Err(STATUS_TRAINING_FAILED)
        );

        // Hard PRI fault during pattern(2) preserves INVALID_STATE even if cleanup also faults.
        let mut fault_io = Sink::new();
        fault_io.fault_tpg_after = Some(2);
        assert_eq!(
            train(&rom, &mut fault_io, PORT, WUXGA, |_| {}),
            Err(INVALID_STATE)
        );

        // Truncated DP drive table (entry_size < 4) fails closed with OBJECT_NOT_FOUND.
        let mut bad_tbl = rom.clone();
        bad_tbl[0x206] = 2;
        let mut tbl_io = Sink::new();
        assert_eq!(
            train(&bad_tbl, &mut tbl_io, PORT, WUXGA, |_| {}),
            Err(OBJECT_NOT_FOUND)
        );

        // DPCD 1.0 sink skips SET_POWER (0x600) and its wake-up delay.
        let mut dp10_io = Sink::new();
        dp10_io.dpcd.insert(0, 0x10);
        let mut dp10_delays = Vec::new();
        assert_eq!(
            train(&rom, &mut dp10_io, PORT, WUXGA, |us| dp10_delays.push(us)),
            Ok(DpLink { lanes: 4, bw: 0x14 })
        );
        assert!(!dp10_io.dpcd.contains_key(&DPCD_SET_POWER));
        assert!(!dp10_delays.contains(&DP_SET_POWER_WAKE_US));

        // Hardware lane-power trigger TIMEOUT stops immediately without retrying slower configs.
        let mut pwr_io = Sink::new();
        pwr_io.stuck_pwr_trigger = true;
        assert_eq!(train(&rom, &mut pwr_io, PORT, WUXGA, |_| {}), Err(TIMEOUT));
        assert_eq!(pwr_io.pwr_trigger_writes, 1);
        assert_eq!(pwr_io.regs.get(&0x61_0104), Some(&1));
    }
}
