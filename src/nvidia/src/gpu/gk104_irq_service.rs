//! Storm-guarded GK104 legacy PMC / PFIFO / PGRAPH / FECS / PDISP interrupt servicer.
//!
//! Separated from `gv100_irq_service` so Kepler's direct 2-bit master enable
//! (`NV_PMC_INTR_EN_0` = `0x140`, `0` masked / `1` hardware IRQs), hardware
//! source mask (`NV_PMC_INTR_MSK_0` = `0x640`), FECS error capture
//! (`0x40_9c18` / `0x40_9814` / `0x40_9808` / `0x40_980c` / `0x40_9810`), and
//! `gk104_disp_super` supervisor stop acknowledgement stay isolated from the
//! Pascal+/Volta W1S/W1C (`0x160`/`0x180`) path.

use crate::gpu::bar0_poll::is_pri_fault_word;
use crate::gpu::evo_pushbuf::{self, irq_regs as disp_irq_regs};
use crate::gpu::gk104_disp_super;
use crate::gpu::gk104_fifo::{
    GK104_PBDMA_COUNT, PMC_INTR_MSK_0_REG, PPBDMA_HCE_INTR_BASE, PPBDMA_INTR_0_BASE, PPBDMA_STRIDE,
};
use crate::gpu::gv100_irq_service::{
    PMC_BIT_PFIFO, PMC_BIT_PGRAPH, PMC_INTR_0, PMC_INTR_EN_0, XVE_EOI,
};
use crate::gpu::registers::RegisterIo;
use nv_rs_abi::NvStatus;

/// `NV_PMC_INTR_0` bit 26 (`PDISP`).
pub const NV_PMC_INTR_PDISP_BIT: u32 = 1 << 26;
/// `NV_PDISP_DSI_RM_INTR_ERR` (`0x61009c`): EVO core/channel error interrupt latch (W1C).
const PDISP_RM_INTR_ERR: u32 = 0x0061_009c;
#[cfg(test)]
const PDISP_CHANNEL_ERROR_CORE: u32 = 0x1;
const PDISP_CHANNEL_ERROR_METHOD: u32 = 0x0061_01f0;
const PDISP_CHANNEL_ERROR_CLEAR: u32 = 0x9000_0000;

const PFIFO_INTR_0: u32 = 0x0000_2100;
const PFIFO_INTR_MMU_FAULT_ID: u32 = 0x0000_259c;
const PFIFO_INTR_PBDMA_ID: u32 = 0x0000_25a0;
const PFIFO_INTR_RUNLIST: u32 = 0x0000_2a00;
const PFIFO_INTR_0_MMU_FAULT: u32 = 1 << 28;
const PFIFO_INTR_0_PBDMA_INTR: u32 = 1 << 29;
const PFIFO_INTR_0_RUNLIST_EVENT: u32 = 1 << 30;

const PGRAPH_INTR: u32 = 0x0040_0100;
const PGRAPH_EXCEPTION: u32 = 0x0040_0108;
const PGRAPH_EXCEPTION1: u32 = 0x0040_0118;
const PGRAPH_EXCEPTION2: u32 = 0x0040_011c;
const PGRAPH_INTR_FECS_ERROR: u32 = 0x0008_0000;
const PGRAPH_FIFO: u32 = 0x0040_0500;
const PGRAPH_FIFO_ENABLE_ALL: u32 = 0x0001_0001;
const PGRAPH_FECS_POP_FWMTHD: u32 = 0x0040_0144;
const PGRAPH_FECS_IRQ_CLEAR: u32 = 0x0040_9004;
const PGRAPH_FECS_IRQ_STAT: u32 = 0x0040_9008;
const PGRAPH_FECS_CTXCTL_CLASS: u32 = 0x0040_9808;
const PGRAPH_FECS_CTXCTL_ADDR: u32 = 0x0040_980c;
const PGRAPH_FECS_CTXCTL_DATA: u32 = 0x0040_9810;
const PGRAPH_FECS_CTXCTL_CODE: u32 = 0x0040_9814;
const PGRAPH_FECS_INTR: u32 = 0x0040_9c18;
const PGRAPH_FECS_INTR_CLEAR: u32 = 0x0040_9c20;

const PGRAPH_EX_FE: u32 = 1 << 0;
const PGRAPH_EX_MEMFMT: u32 = 1 << 1;
const PGRAPH_EX_PD: u32 = 1 << 2;
const PGRAPH_EX_SCC: u32 = 1 << 3;
const PGRAPH_EX_DS: u32 = 1 << 4;
const PGRAPH_EX_MME: u32 = 1 << 7;
const PGRAPH_EX_SKED: u32 = 1 << 8;
const HWW_ENABLE: u32 = 0xc000_0000;
const HWW_RESET_BIT30: u32 = 0x4000_0000;

/// Hub HWW unit exception status registers matching `gk104_gr.rs:498-504` and
/// `gv100_irq_service.rs:1035-1041`.
const HUB_HWW_REGS: [(u32, u32, u32); 7] = [
    (PGRAPH_EX_FE, 0x0040_4000, HWW_ENABLE),
    (PGRAPH_EX_MEMFMT, 0x0040_4600, HWW_ENABLE),
    (PGRAPH_EX_PD, 0x0040_6018, HWW_ENABLE),
    (PGRAPH_EX_SCC, 0x0040_8030, HWW_ENABLE),
    (PGRAPH_EX_DS, 0x0040_5840, HWW_ENABLE),
    (PGRAPH_EX_MME, 0x0040_4490, HWW_ENABLE),
    (PGRAPH_EX_SKED, 0x0040_7020, HWW_RESET_BIT30),
];

/// Maximum drain iterations inside a single bottom-half pass before treating
/// persistently asserted sources as stuck.
const MAX_SERVICE_PASSES: u32 = 8;

/// FECS mailbox error code for invalid/unhandled firmware method
/// (`nouveau` `v7.0` `drivers/gpu/drm/nouveau/nvkm/engine/gr/fuc/os.h:7`).
pub const FECS_E_BAD_FWMTHD: u32 = 0x0000_0003;
/// Marker bit in [`Gk104IrqOutcome::fecs_err_info`] indicating a decoded FECS error.
pub const FECS_ERR_VALID: u32 = 1 << 31;

/// Reads a register and rejects PRI fault words (`0xbadfxxxx`, `0xffff_ffff`).
///
/// Kept separate from `gk104_gr::read_checked`, which is bound to `Io` and maps faults to
/// `INVALID_STATE`; this servicer works on `RegisterIo` and reports `NvStatus(0x40)` as its
/// own error contract, so a shared adapter would change the observable status.
#[inline]
fn read_checked(io: &mut impl RegisterIo, reg: u32) -> Result<u32, NvStatus> {
    let v = io.read32(reg)?;
    if is_pri_fault_word(v) {
        return Err(NvStatus(0x40));
    }
    Ok(v)
}

/// Packs `FECS_E_BAD_FWMTHD` error fields from `0x40_9814` / `0x40_9808` / `0x40_980c`
/// into `(fecs_err_info, fecs_err_mthd)`.
pub const fn pack_fecs_bad_fwmthd(code: u32, class: u32, addr: u32) -> (u32, u32) {
    let subc = (addr >> 16) & 0x7;
    let mthd = addr & 0x3ffc;
    (
        FECS_ERR_VALID | (subc << 16) | (code & 0xffff),
        ((class & 0xffff) << 16) | mthd,
    )
}

/// Result of one GK104 storm-guarded IRQ service pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Gk104IrqOutcome {
    pub pfifo_serviced: u32,
    pub pgraph_serviced: u32,
    /// GK104 display supervisor stops acknowledged by this pass (bits 0..3).
    pub display_stops: u32,
    /// Display channel awaken mask acknowledged from `NV_PDISP_DSI_RM_INTR_AWAKEN`.
    pub display_awaken: u32,
    /// Captured display channel error words (`0x6101f0 + chid * 12`) when raised.
    pub display_channel_error: Option<[u32; 3]>,
    /// Channel index for [`Self::display_channel_error`].
    pub display_channel_error_chid: u32,
    pub fecs_err_info: u32,
    pub fecs_err_mthd: u32,
    pub fecs_err_data: u32,
    pub stuck_mask: u32,
    pub rearmed_mask: u32,
}

/// Stateful storm-guarded GK104 interrupt servicer using direct `NV_PMC_INTR_EN_0` (`0x140`)
/// and per-engine `NV_PMC_INTR_MSK_0` (`0x640`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gk104IrqServicer {
    pub active_mask: u32,
    pub stuck_mask: u32,
    pub total_serviced: u32,
    /// Set before `PGRAPH_INTR` is acknowledged and cleared only after `PGRAPH_FIFO`
    /// read + restore succeeds, so a transient failure retries on the next pass even
    /// when `PGRAPH_INTR` is already `0`.
    pub pending_fifo_restore: bool,
    /// Set when a FECS error record is captured and cleared immediately after the FECS leaf
    /// (`PGRAPH_FECS_INTR_CLEAR`) is acknowledged, so a retry before leaf ack finishes the
    /// same interrupt while a newly latched error after leaf ack is deferred.
    fecs_record_in_flight: bool,
    /// Set when `take_pending_outcome()` delivers an in-flight FECS record so a subsequent
    /// retry finishes acknowledging that interrupt without delivering the same record again.
    fecs_record_delivered: bool,
    /// Channel whose `PDISP_RM_INTR_ERR` acknowledgement is in flight, or `None`.
    disp_err_in_flight_chid: Option<u32>,
    /// Set when `take_pending_outcome()` delivers an in-flight display channel error so a
    /// retry finishes acknowledging `PDISP_RM_INTR_ERR` without delivering it again.
    disp_err_delivered: bool,
    /// Bitmask of channels whose `PDISP_RM_INTR_ERR` bit is cleared and whose
    /// `PDISP_CHANNEL_ERROR_CLEAR` (`0x9000_0000`) write still needs to complete.
    pending_disp_err_clear_mask: u32,
    /// Consecutive acknowledgements where hardware readback showed the bit still latched.
    pdisp_sv_stuck_streak: u32,
    pdisp_err_stuck_streak: u32,
    pgraph_fecs_stuck_streak: u32,
    /// Acknowledged work retained across an error return so callers can still observe
    /// supervisor stops and FECS error details cleared in hardware before a later failure.
    pending_outcome: Gk104IrqOutcome,
}

impl Gk104IrqServicer {
    pub const fn new(initial_mask: u32) -> Self {
        Self {
            active_mask: initial_mask,
            stuck_mask: 0,
            total_serviced: 0,
            pending_fifo_restore: false,
            fecs_record_in_flight: false,
            fecs_record_delivered: false,
            disp_err_in_flight_chid: None,
            disp_err_delivered: false,
            pending_disp_err_clear_mask: 0,
            pdisp_sv_stuck_streak: 0,
            pdisp_err_stuck_streak: 0,
            pgraph_fecs_stuck_streak: 0,
            pending_outcome: Gk104IrqOutcome {
                pfifo_serviced: 0,
                pgraph_serviced: 0,
                display_stops: 0,
                display_awaken: 0,
                display_channel_error: None,
                display_channel_error_chid: 0,
                fecs_err_info: 0,
                fecs_err_mthd: 0,
                fecs_err_data: 0,
                stuck_mask: 0,
                rearmed_mask: 0,
            },
        }
    }

    /// Returns acknowledged work retained after an earlier `Err` return without clearing it.
    pub const fn pending_outcome(&self) -> Gk104IrqOutcome {
        self.pending_outcome
    }

    /// Consumes and clears acknowledged work retained after an earlier `Err` return.
    pub fn take_pending_outcome(&mut self) -> Gk104IrqOutcome {
        let taken = core::mem::take(&mut self.pending_outcome);
        if self.fecs_record_in_flight && taken.fecs_err_info != 0 {
            self.fecs_record_delivered = true;
        }
        if self.disp_err_in_flight_chid.is_some() && taken.display_channel_error.is_some() {
            self.disp_err_delivered = true;
        }
        taken
    }

    /// Masks all hardware interrupts via direct `NV_PMC_INTR_EN_0 = 0` and verifies readback.
    pub fn mask_hw(io: &mut impl RegisterIo) -> Result<(), NvStatus> {
        io.write32(PMC_INTR_EN_0, 0)?;
        let en = read_checked(io, PMC_INTR_EN_0)?;
        if en != 0 {
            return Err(NvStatus(0x40));
        }
        Ok(())
    }

    /// Re-enables active hardware interrupts after EOI via `NV_PMC_INTR_EN_0 = 1`.
    pub fn unmask_hw(&self, io: &mut impl RegisterIo) -> Result<(), NvStatus> {
        if self.active_mask == 0 {
            return Ok(());
        }
        io.write32(XVE_EOI, 0)?;
        io.write32(PMC_INTR_EN_0, 1)?;
        let en = read_checked(io, PMC_INTR_EN_0)?;
        if (en & 1) == 0 {
            return Err(NvStatus(0x40));
        }
        Ok(())
    }

    /// Hardirq top-half: checks `NV_PMC_INTR_0 & active_mask`; masks `0x140 = 0` on match.
    pub fn top_half(&self, io: &mut impl RegisterIo) -> Result<bool, NvStatus> {
        if self.active_mask == 0 {
            return Ok(false);
        }
        let intr = read_checked(io, PMC_INTR_0)?;
        if (intr & self.active_mask) == 0 {
            return Ok(false);
        }
        Self::mask_hw(io)?;
        Ok(true)
    }

    /// Clears `bits` from `NV_PMC_INTR_MSK_0` (`0x640`) while preserving unrelated routing bits.
    fn mask_hw_sources(io: &mut impl RegisterIo, bits: u32) -> Result<(), NvStatus> {
        let cur = read_checked(io, PMC_INTR_MSK_0_REG)?;
        io.write32(PMC_INTR_MSK_0_REG, cur & !bits)
    }

    /// Ensures `PGRAPH_FIFO` enable bits (`0x0001_0001`) are set, clearing
    /// `self.pending_fifo_restore` only after the read and write succeed.
    fn flush_pending_fifo_restore(&mut self, io: &mut impl RegisterIo) -> Result<(), NvStatus> {
        if !self.pending_fifo_restore {
            return Ok(());
        }
        let ctl = read_checked(io, PGRAPH_FIFO)?;
        if (ctl & PGRAPH_FIFO_ENABLE_ALL) != PGRAPH_FIFO_ENABLE_ALL {
            io.write32(PGRAPH_FIFO, ctl | PGRAPH_FIFO_ENABLE_ALL)?;
        }
        self.pending_fifo_restore = false;
        Ok(())
    }

    /// Clears PFIFO leaf sources for `MMU_FAULT` (bit 28), `RUNLIST_EVENT` (bit 30), and
    /// `PBDMA_INTR` (bit 29, including `PPBDMA_HCE_INTR`) before acknowledging `PFIFO_INTR_0`,
    /// recording each acknowledged source immediately so a later leaf failure never drops it.
    fn service_pfifo_leaves(
        &mut self,
        io: &mut impl RegisterIo,
        outcome: &mut Gk104IrqOutcome,
        fifo: u32,
    ) -> Result<(), NvStatus> {
        if (fifo & PFIFO_INTR_0_MMU_FAULT) != 0 {
            let fault_ids = read_checked(io, PFIFO_INTR_MMU_FAULT_ID)?;
            if fault_ids != 0 {
                io.write32(PFIFO_INTR_MMU_FAULT_ID, fault_ids)?;
                outcome.pfifo_serviced |= PFIFO_INTR_0_MMU_FAULT;
                self.pending_outcome.pfifo_serviced |= PFIFO_INTR_0_MMU_FAULT;
            }
        }
        if (fifo & PFIFO_INTR_0_RUNLIST_EVENT) != 0 {
            let rl = read_checked(io, PFIFO_INTR_RUNLIST)?;
            if rl != 0 {
                io.write32(PFIFO_INTR_RUNLIST, rl)?;
                outcome.pfifo_serviced |= PFIFO_INTR_0_RUNLIST_EVENT;
                self.pending_outcome.pfifo_serviced |= PFIFO_INTR_0_RUNLIST_EVENT;
            }
        }
        if (fifo & PFIFO_INTR_0_PBDMA_INTR) != 0 {
            let pbdma_ids = read_checked(io, PFIFO_INTR_PBDMA_ID)?;
            let mut rem = pbdma_ids & ((1u32 << GK104_PBDMA_COUNT) - 1);
            let mut acked = 0u32;
            while rem != 0 {
                let p = rem.trailing_zeros();
                rem &= !(1u32 << p);
                let reg = PPBDMA_INTR_0_BASE + p * PPBDMA_STRIDE;
                let intr = read_checked(io, reg)?;
                if intr != 0 {
                    io.write32(reg, intr)?;
                }
                let hce_reg = PPBDMA_HCE_INTR_BASE + p * PPBDMA_STRIDE;
                let hce = read_checked(io, hce_reg)?;
                if hce != 0 {
                    io.write32(hce_reg, hce)?;
                }
                acked |= 1u32 << p;
            }
            if acked != 0 {
                io.write32(PFIFO_INTR_PBDMA_ID, acked)?;
                outcome.pfifo_serviced |= PFIFO_INTR_0_PBDMA_INTR;
                self.pending_outcome.pfifo_serviced |= PFIFO_INTR_0_PBDMA_INTR;
            }
        }
        Ok(())
    }

    /// Clears non-FECS `PGRAPH_EXCEPTION` hub HWW leaf registers and the GPC/BE summary
    /// latches (`0x40_0118` / `0x40_011c` / `0x40_0108`). Full per-GPC/TPC/ROP sub-unit
    /// trap decoding is deferred (stock divergence SD-5549): before wiring a runtime
    /// caller, clear the sub-unit status registers or disable unhandled sources.
    fn clear_pgraph_exception_leaves(io: &mut impl RegisterIo) -> Result<(), NvStatus> {
        let exc = read_checked(io, PGRAPH_EXCEPTION)?;
        if exc == 0 {
            return Ok(());
        }
        for &(bit, reg, reset_bits) in &HUB_HWW_REGS {
            if (exc & bit) != 0 {
                let val = read_checked(io, reg)?;
                io.write32(reg, val | reset_bits)?;
            }
        }
        let gpc_exc = read_checked(io, PGRAPH_EXCEPTION1)?;
        if gpc_exc != 0 {
            io.write32(PGRAPH_EXCEPTION1, gpc_exc)?;
        }
        let be_exc = read_checked(io, PGRAPH_EXCEPTION2)?;
        if be_exc != 0 {
            io.write32(PGRAPH_EXCEPTION2, be_exc)?;
        }
        io.write32(PGRAPH_EXCEPTION, exc)
    }

    /// Services one iteration of PDISP, PFIFO, and PGRAPH/FECS interrupts, saving any
    /// acknowledged work into `self.pending_outcome` immediately so a later error never
    /// drops hardware-cleared events.
    ///
    /// Returns `(pdisp_deferred, pgraph_deferred)`.
    fn service_once(
        &mut self,
        io: &mut impl RegisterIo,
        outcome: &mut Gk104IrqOutcome,
        pdisp_already_acked: bool,
    ) -> Result<(bool, bool), NvStatus> {
        let mut pdisp_deferred = pdisp_already_acked;
        if (self.active_mask & NV_PMC_INTR_PDISP_BIT) != 0 {
            let dispatch = read_checked(io, disp_irq_regs::NV_PDISP_DSI_RM_INTR_DISPATCH)?;
            // Do not gate GK104 awaken on DISPATCH_AWAKEN_BIT (1<<8, GP104-evidenced);
            // nouveau's gf119_disp_intr checks bit 0. `ack_awaken_irq` only writes when nonzero.
            let awaken = evo_pushbuf::ack_awaken_irq(io)?;
            if awaken != 0 {
                outcome.display_awaken |= awaken;
                self.pending_outcome.display_awaken |= awaken;
            }
            let disp_err = read_checked(io, PDISP_RM_INTR_ERR)?;
            if disp_err != 0 {
                // If an earlier channel acknowledgement failed mid-flight, finish that exact
                // channel before picking any other pending channel (such as a lower chid).
                let target_chid = match self.disp_err_in_flight_chid {
                    Some(in_flight) if (disp_err & (1u32 << in_flight)) != 0 => Some(in_flight),
                    Some(_) => {
                        self.disp_err_in_flight_chid = None;
                        self.disp_err_delivered = false;
                        Some(disp_err.trailing_zeros())
                    }
                    None => Some(disp_err.trailing_zeros()),
                };
                if let Some(chid) = target_chid {
                    let ch_bit = 1u32 << chid;
                    let err_reg = PDISP_CHANNEL_ERROR_METHOD + chid * 12;
                    let in_flight_this = self.disp_err_in_flight_chid == Some(chid);
                    if (outcome.display_channel_error.is_some() || self.disp_err_delivered)
                        && !in_flight_this
                    {
                        pdisp_deferred = true;
                    } else {
                        if !self.disp_err_delivered {
                            let mut words = [0u32; 3];
                            for (i, word) in words.iter_mut().enumerate() {
                                *word = io.read32(err_reg + (i as u32) * 4)?;
                            }
                            if outcome.display_channel_error.is_none() {
                                self.disp_err_in_flight_chid = Some(chid);
                                outcome.display_channel_error = Some(words);
                                outcome.display_channel_error_chid = chid;
                                self.pending_outcome.display_channel_error = Some(words);
                                self.pending_outcome.display_channel_error_chid = chid;
                            }
                        }
                        io.write32(PDISP_RM_INTR_ERR, ch_bit)?;
                        self.disp_err_in_flight_chid = None;
                        self.disp_err_delivered = false;
                        self.pending_disp_err_clear_mask |= ch_bit;
                        let err_after = read_checked(io, PDISP_RM_INTR_ERR)?;
                        if (err_after & ch_bit) != 0 {
                            self.pdisp_err_stuck_streak =
                                self.pdisp_err_stuck_streak.saturating_add(1);
                        } else {
                            self.pdisp_err_stuck_streak = 0;
                        }
                        io.write32(err_reg, PDISP_CHANNEL_ERROR_CLEAR)?;
                        self.pending_disp_err_clear_mask &= !ch_bit;
                        if (disp_err & !ch_bit) != 0 {
                            pdisp_deferred = true;
                        }
                    }
                }
            }
            let mut rem_clear = self.pending_disp_err_clear_mask & !disp_err;
            while rem_clear != 0 {
                let ch = rem_clear.trailing_zeros();
                let ch_bit = 1u32 << ch;
                rem_clear &= !ch_bit;
                let err_reg = PDISP_CHANNEL_ERROR_METHOD + ch * 12;
                io.write32(err_reg, PDISP_CHANNEL_ERROR_CLEAR)?;
                self.pending_disp_err_clear_mask &= !ch_bit;
            }
            if !pdisp_already_acked && (dispatch & disp_irq_regs::DISPATCH_SV_BIT) != 0 {
                let stop = gk104_disp_super::ack_supervisor_irq(io)?;
                if stop != 0 {
                    outcome.display_stops |= stop;
                    self.pending_outcome.display_stops |= stop;
                    pdisp_deferred = true;
                    let sv_after = read_checked(io, disp_irq_regs::NV_PDISP_DSI_RM_INTR_SV)?;
                    if (sv_after & stop) != 0 {
                        self.pdisp_sv_stuck_streak = self.pdisp_sv_stuck_streak.saturating_add(1);
                    } else {
                        self.pdisp_sv_stuck_streak = 0;
                    }
                }
            }
        }

        if (self.active_mask & PMC_BIT_PFIFO) != 0 {
            let fifo = read_checked(io, PFIFO_INTR_0)?;
            if fifo != 0 {
                self.service_pfifo_leaves(io, outcome, fifo)?;
                io.write32(PFIFO_INTR_0, fifo)?;
                outcome.pfifo_serviced |= fifo;
                self.pending_outcome.pfifo_serviced |= fifo;
            }
        }

        let mut pgraph_deferred = false;
        if (self.active_mask & PMC_BIT_PGRAPH) != 0 {
            let gr_intr = read_checked(io, PGRAPH_INTR)?;
            if gr_intr != 0 {
                let is_fecs = (gr_intr & PGRAPH_INTR_FECS_ERROR) != 0;
                // A record from an already-acknowledged FECS leaf defers a second FECS error until
                // the caller consumes it. A record whose FECS leaf is still unacknowledged is this
                // interrupt's own retry, so it finishes acknowledging without re-delivering a
                // record already consumed via `take_pending_outcome()`.
                if is_fecs
                    && (outcome.fecs_err_info != 0 || self.fecs_record_delivered)
                    && !self.fecs_record_in_flight
                {
                    pgraph_deferred = true;
                } else {
                    if is_fecs {
                        self.fecs_record_in_flight = true;
                        // Capture FECS ctxctl error registers BEFORE acknowledging `0x409004`/`0x409c20`
                        // (`nouveau` `v7.0` `gr/gf100.c:1567-1589`, `gf100_gr_ctxctl_isr`).
                        let fecs_intr = read_checked(io, PGRAPH_FECS_INTR)?;
                        if (fecs_intr & 1) != 0 && !self.fecs_record_delivered {
                            let code = read_checked(io, PGRAPH_FECS_CTXCTL_CODE)?;
                            if code == FECS_E_BAD_FWMTHD {
                                let class = read_checked(io, PGRAPH_FECS_CTXCTL_CLASS)?;
                                let addr = read_checked(io, PGRAPH_FECS_CTXCTL_ADDR)?;
                                // Client-chosen method data may legitimately equal `0xffff_ffff`
                                // or `0xbad0_0000..=0xbadf_ffff`, so do not reject it as a PRI fault.
                                let data = io.read32(PGRAPH_FECS_CTXCTL_DATA)?;
                                let (info, mthd) = pack_fecs_bad_fwmthd(code, class, addr);
                                if outcome.fecs_err_info == 0 {
                                    outcome.fecs_err_info = info;
                                    outcome.fecs_err_mthd = mthd;
                                    outcome.fecs_err_data = data;
                                    self.pending_outcome.fecs_err_info = info;
                                    self.pending_outcome.fecs_err_mthd = mthd;
                                    self.pending_outcome.fecs_err_data = data;
                                }
                            } else if outcome.fecs_err_info == 0 {
                                let info = FECS_ERR_VALID | (code & 0xffff);
                                outcome.fecs_err_info = info;
                                self.pending_outcome.fecs_err_info = info;
                            }
                        }
                        let fecs_irq = read_checked(io, PGRAPH_FECS_IRQ_STAT)?;
                        if fecs_irq != 0 {
                            io.write32(PGRAPH_FECS_IRQ_CLEAR, fecs_irq)?;
                        }
                        if fecs_intr != 0 {
                            io.write32(PGRAPH_FECS_INTR_CLEAR, fecs_intr)?;
                        }
                        // Clear in-flight and delivery suppression right after the FECS leaf ack
                        // succeeds (before any fallible readback): any error latched after this
                        // point is a new error to defer, and a consumed record must not keep
                        // deferring parent PGRAPH_INTR ack.
                        self.fecs_record_in_flight = false;
                        self.fecs_record_delivered = false;
                        if fecs_intr != 0 {
                            let fecs_after = read_checked(io, PGRAPH_FECS_INTR)?;
                            if (fecs_after & fecs_intr) != 0 {
                                self.pgraph_fecs_stuck_streak =
                                    self.pgraph_fecs_stuck_streak.saturating_add(1);
                            } else {
                                self.pgraph_fecs_stuck_streak = 0;
                            }
                        }
                        // `nouveau` `v7.0` `gr/gf100.c:496` (`gf100_gr_init_main_0`): retained to
                        // unstall GRFIFO after FECS errors observed on live GK104 silicon.
                        io.write32(PGRAPH_FECS_POP_FWMTHD, 0)?;
                    }
                    if (gr_intr & !PGRAPH_INTR_FECS_ERROR) != 0 {
                        Self::clear_pgraph_exception_leaves(io)?;
                    }
                    // Record the pending GRFIFO restore BEFORE acknowledging `PGRAPH_INTR` so a
                    // failure reading or writing `PGRAPH_FIFO` retries even when `PGRAPH_INTR == 0`.
                    self.pending_fifo_restore = true;
                    io.write32(PGRAPH_INTR, gr_intr)?;
                    self.fecs_record_in_flight = false;
                    self.fecs_record_delivered = false;
                    outcome.pgraph_serviced |= gr_intr;
                    self.pending_outcome.pgraph_serviced |= gr_intr;
                }
            }
            self.flush_pending_fifo_restore(io)?;
        }

        Ok((pdisp_deferred, pgraph_deferred))
    }

    /// Threaded bottom-half: drains pending PDISP supervisor stops, PFIFO, and
    /// PGRAPH/FECS interrupts within a bounded loop, quarantines only sources that
    /// remain unacknowledgeably asserted (disabling them in `NV_PMC_INTR_MSK_0` =
    /// `0x640` before committing quarantine state), and re-arms `NV_PMC_INTR_EN_0 = 1`
    /// only if non-stuck sources remain.
    ///
    /// On `Err`, any work already acknowledged in hardware remains available via
    /// [`Self::pending_outcome`] / [`Self::take_pending_outcome`], and
    /// [`Self::pending_fifo_restore`] remains set until `PGRAPH_FIFO` is restored.
    pub fn thread_service(
        &mut self,
        io: &mut impl RegisterIo,
    ) -> Result<Gk104IrqOutcome, NvStatus> {
        let mut outcome = self.pending_outcome;
        let mut pdisp_deferred = outcome.display_stops != 0;
        let mut remaining = 0u32;

        for _ in 0..MAX_SERVICE_PASSES {
            let (pdisp_now_deferred, pgraph_now_deferred) =
                self.service_once(io, &mut outcome, pdisp_deferred)?;
            pdisp_deferred = pdisp_now_deferred;
            let tail = read_checked(io, PMC_INTR_0)?;
            let mut non_deferred = tail & self.active_mask;
            // Defer only while the hardware readback immediately after ack confirmed progress;
            // ineffective acks accumulate stuck streaks and quarantine in-loop.
            if pdisp_deferred
                && self.pdisp_sv_stuck_streak < MAX_SERVICE_PASSES
                && self.pdisp_err_stuck_streak < MAX_SERVICE_PASSES
            {
                non_deferred &= !NV_PMC_INTR_PDISP_BIT;
            }
            if pgraph_now_deferred && self.pgraph_fecs_stuck_streak < MAX_SERVICE_PASSES {
                non_deferred &= !PMC_BIT_PGRAPH;
            }
            if non_deferred == 0 {
                remaining = 0;
                break;
            }
            remaining = non_deferred;
        }
        if self.pdisp_sv_stuck_streak >= MAX_SERVICE_PASSES {
            self.pdisp_sv_stuck_streak = 0;
        }
        if self.pdisp_err_stuck_streak >= MAX_SERVICE_PASSES {
            self.pdisp_err_stuck_streak = 0;
        }
        if self.pgraph_fecs_stuck_streak >= MAX_SERVICE_PASSES {
            self.pgraph_fecs_stuck_streak = 0;
        }

        if remaining != 0 {
            // Clear the stuck source bits in `NV_PMC_INTR_MSK_0` BEFORE committing
            // quarantine state or reopening the global `NV_PMC_INTR_EN_0` gate.
            Self::mask_hw_sources(io, remaining)?;
            self.active_mask &= !remaining;
            self.stuck_mask |= remaining;
            if self.active_mask == 0 {
                Self::mask_hw(io)?;
            }
        }
        outcome.stuck_mask = self.stuck_mask;
        outcome.rearmed_mask = self.active_mask;
        self.pending_outcome.stuck_mask = outcome.stuck_mask;
        self.pending_outcome.rearmed_mask = outcome.rearmed_mask;

        // Re-arm BEFORE clearing `pending_outcome` or incrementing `total_serviced`, so a
        // failed enable write/readback retains the acknowledged work for retry without double counting.
        if self.active_mask != 0 {
            self.unmask_hw(io)?;
        }
        self.pending_outcome = Gk104IrqOutcome::default();
        self.total_serviced = self.total_serviced.saturating_add(
            u32::from(outcome.pfifo_serviced != 0)
                + u32::from(outcome.pgraph_serviced != 0)
                + u32::from(outcome.display_stops != 0),
        );
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::gpu::evo_pushbuf::irq_regs as disp_irq;
    use std::collections::BTreeMap;

    struct MockGk104 {
        regs: BTreeMap<u32, u32>,
        err_reads_before_clear: u32,
        cleared: bool,
        popped_fwmthd: bool,
        stuck_pmc: u32,
        /// When set, the next read of `PGRAPH_FIFO` returns `Err(NvStatus(0x40))` once.
        fail_next_fifo_read: bool,
        /// When set, the specified register returns this value on its next read.
        inject_read: Option<(u32, u32)>,
        /// When set, writing `PMC_INTR_MSK_0_REG` returns `Err(NvStatus(0x40))`.
        fail_hw_mask_write: bool,
        /// When true, `PFIFO_INTR_0` bits 29/30 only clear when their leaves clear.
        strict_pfifo_leaves: bool,
        /// When true, `PGRAPH_INTR` bit 21 only clears when `PGRAPH_EXCEPTION` clears.
        strict_pgraph_exception: bool,
        /// Re-asserts this `PGRAPH_INTR` bit once after the first clear (simulates a 2nd event).
        reassert_pgraph_once: u32,
        /// Tracks leaf-clear ordering violations.
        pgraph_summary_cleared_with_leaf_set: bool,
        /// When set, the next read of `PMC_INTR_EN_0` returns `Err(NvStatus(0x40))` once.
        fail_next_en_read: bool,
        /// Optional second FECS error code injected when the first `PGRAPH_INTR` is cleared.
        second_fecs_code: u32,
    }

    impl MockGk104 {
        fn new() -> Self {
            Self {
                regs: BTreeMap::new(),
                err_reads_before_clear: 0,
                cleared: false,
                popped_fwmthd: false,
                stuck_pmc: 0,
                fail_next_fifo_read: false,
                inject_read: None,
                fail_hw_mask_write: false,
                strict_pfifo_leaves: false,
                strict_pgraph_exception: false,
                reassert_pgraph_once: 0,
                pgraph_summary_cleared_with_leaf_set: false,
                fail_next_en_read: false,
                second_fecs_code: 0,
            }
        }

        fn effective_pfifo_intr(&self) -> u32 {
            let mut v = self.regs.get(&PFIFO_INTR_0).copied().unwrap_or(0);
            if self.strict_pfifo_leaves {
                if self
                    .regs
                    .get(&PFIFO_INTR_MMU_FAULT_ID)
                    .copied()
                    .unwrap_or(0)
                    != 0
                {
                    v |= PFIFO_INTR_0_MMU_FAULT;
                }
                if self.regs.get(&PFIFO_INTR_RUNLIST).copied().unwrap_or(0) != 0 {
                    v |= PFIFO_INTR_0_RUNLIST_EVENT;
                }
                let pbdma_ids = self.regs.get(&PFIFO_INTR_PBDMA_ID).copied().unwrap_or(0);
                let mut any_pbdma = false;
                for p in 0..GK104_PBDMA_COUNT {
                    if self
                        .regs
                        .get(&(PPBDMA_INTR_0_BASE + p * PPBDMA_STRIDE))
                        .copied()
                        .unwrap_or(0)
                        != 0
                        || self
                            .regs
                            .get(&(PPBDMA_HCE_INTR_BASE + p * PPBDMA_STRIDE))
                            .copied()
                            .unwrap_or(0)
                            != 0
                    {
                        any_pbdma = true;
                    }
                }
                if pbdma_ids != 0 || any_pbdma {
                    v |= PFIFO_INTR_0_PBDMA_INTR;
                }
            }
            v
        }

        fn effective_pgraph_intr(&self) -> u32 {
            let mut v = self.regs.get(&PGRAPH_INTR).copied().unwrap_or(0);
            if self.strict_pgraph_exception
                && self.regs.get(&PGRAPH_EXCEPTION).copied().unwrap_or(0) != 0
            {
                v |= 1 << 21;
            }
            v
        }
    }

    impl RegisterIo for MockGk104 {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            if let Some((reg, val)) = self.inject_read {
                if offset == reg {
                    self.inject_read = None;
                    return Ok(val);
                }
            }
            if offset == PGRAPH_FIFO && self.fail_next_fifo_read {
                self.fail_next_fifo_read = false;
                return Err(NvStatus(0x40));
            }
            if offset == PMC_INTR_EN_0 && self.fail_next_en_read {
                self.fail_next_en_read = false;
                return Err(NvStatus(0x40));
            }
            match offset {
                PMC_INTR_0 => {
                    let mut pmc = self.stuck_pmc;
                    if self.effective_pgraph_intr() != 0 {
                        pmc |= PMC_BIT_PGRAPH;
                    }
                    if self.effective_pfifo_intr() != 0 {
                        pmc |= PMC_BIT_PFIFO;
                    }
                    if (self
                        .regs
                        .get(&disp_irq::NV_PDISP_DSI_RM_INTR_SV)
                        .copied()
                        .unwrap_or(0)
                        & disp_irq::SV_INTR_ALL)
                        != 0
                        || self
                            .regs
                            .get(&disp_irq::NV_PDISP_DSI_RM_INTR_AWAKEN)
                            .copied()
                            .unwrap_or(0)
                            != 0
                        || self.regs.get(&PDISP_RM_INTR_ERR).copied().unwrap_or(0) != 0
                    {
                        pmc |= NV_PMC_INTR_PDISP_BIT;
                    }
                    Ok(pmc)
                }
                PFIFO_INTR_0 => Ok(self.effective_pfifo_intr()),
                PGRAPH_INTR => Ok(self.effective_pgraph_intr()),
                disp_irq::NV_PDISP_DSI_RM_INTR_DISPATCH => {
                    let sv = self
                        .regs
                        .get(&disp_irq::NV_PDISP_DSI_RM_INTR_SV)
                        .copied()
                        .unwrap_or(0);
                    let awaken = self
                        .regs
                        .get(&disp_irq::NV_PDISP_DSI_RM_INTR_AWAKEN)
                        .copied()
                        .unwrap_or(0);
                    let mut d = 0u32;
                    if (sv & disp_irq::SV_INTR_ALL) != 0 {
                        d |= disp_irq::DISPATCH_SV_BIT;
                    }
                    if awaken != 0 {
                        // nouveau's gf119_disp_intr uses bit 0 for GK104 awaken (not GP104 bit 8).
                        d |= 1u32;
                    }
                    Ok(d)
                }
                PGRAPH_FECS_CTXCTL_CODE
                | PGRAPH_FECS_CTXCTL_CLASS
                | PGRAPH_FECS_CTXCTL_ADDR
                | PGRAPH_FECS_CTXCTL_DATA => {
                    if !self.cleared {
                        self.err_reads_before_clear += 1;
                    }
                    Ok(self.regs.get(&offset).copied().unwrap_or(0))
                }
                _ => Ok(self.regs.get(&offset).copied().unwrap_or(0)),
            }
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            if offset == PMC_INTR_MSK_0_REG && self.fail_hw_mask_write {
                return Err(NvStatus(0x40));
            }
            match offset {
                PGRAPH_FECS_IRQ_CLEAR => {
                    self.cleared = true;
                    let cur = self.regs.get(&PGRAPH_FECS_IRQ_STAT).copied().unwrap_or(0);
                    self.regs.insert(PGRAPH_FECS_IRQ_STAT, cur & !value);
                }
                PGRAPH_FECS_INTR_CLEAR => {
                    self.cleared = true;
                    let cur = self.regs.get(&PGRAPH_FECS_INTR).copied().unwrap_or(0);
                    self.regs.insert(PGRAPH_FECS_INTR, cur & !value);
                }
                PGRAPH_FECS_POP_FWMTHD => self.popped_fwmthd = true,
                PGRAPH_INTR => {
                    if self.strict_pgraph_exception
                        && self.regs.get(&PGRAPH_EXCEPTION).copied().unwrap_or(0) != 0
                    {
                        self.pgraph_summary_cleared_with_leaf_set = true;
                    }
                    let cur = self.regs.get(&PGRAPH_INTR).copied().unwrap_or(0);
                    let mut next = cur & !value;
                    if self.reassert_pgraph_once != 0 {
                        next |= self.reassert_pgraph_once;
                        self.reassert_pgraph_once = 0;
                    }
                    if self.second_fecs_code != 0 {
                        next |= PGRAPH_INTR_FECS_ERROR;
                        self.regs.insert(PGRAPH_FECS_INTR, 1);
                        self.regs
                            .insert(PGRAPH_FECS_CTXCTL_CODE, self.second_fecs_code);
                        self.second_fecs_code = 0;
                    }
                    self.regs.insert(PGRAPH_INTR, next);
                }
                PFIFO_INTR_0 => {
                    let cur = self.regs.get(&PFIFO_INTR_0).copied().unwrap_or(0);
                    let mask = if self.strict_pfifo_leaves {
                        !(PFIFO_INTR_0_MMU_FAULT
                            | PFIFO_INTR_0_PBDMA_INTR
                            | PFIFO_INTR_0_RUNLIST_EVENT)
                    } else {
                        u32::MAX
                    };
                    self.regs.insert(PFIFO_INTR_0, cur & !(value & mask));
                }
                PFIFO_INTR_MMU_FAULT_ID
                | PFIFO_INTR_RUNLIST
                | PFIFO_INTR_PBDMA_ID
                | PGRAPH_EXCEPTION
                | PGRAPH_EXCEPTION1
                | PGRAPH_EXCEPTION2
                | PDISP_RM_INTR_ERR
                | disp_irq::NV_PDISP_DSI_RM_INTR_AWAKEN
                | disp_irq::NV_PDISP_DSI_RM_INTR_SV => {
                    let cur = self.regs.get(&offset).copied().unwrap_or(0);
                    self.regs.insert(offset, cur & !value);
                }
                reg if (0..GK104_PBDMA_COUNT).any(|p| {
                    reg == PPBDMA_INTR_0_BASE + p * PPBDMA_STRIDE
                        || reg == PPBDMA_HCE_INTR_BASE + p * PPBDMA_STRIDE
                }) =>
                {
                    let cur = self.regs.get(&reg).copied().unwrap_or(0);
                    self.regs.insert(reg, cur & !value);
                }
                reg if HUB_HWW_REGS.iter().any(|&(_, r, _)| r == reg) => {
                    // Reset bit clears the latched status bit 0..29 in the mock.
                    if (value & HWW_RESET_BIT30) != 0 {
                        self.regs.insert(reg, 0);
                    }
                }
                _ => {
                    self.regs.insert(offset, value);
                }
            }
            Ok(())
        }
    }

    #[test]
    fn captures_bad_fwmthd_before_ack_and_reenables_grfifo_and_pmc() {
        let mut gpu = MockGk104::new();
        gpu.regs.insert(PMC_INTR_EN_0, 1);
        gpu.regs.insert(PGRAPH_INTR, PGRAPH_INTR_FECS_ERROR);
        gpu.regs.insert(PGRAPH_FECS_IRQ_STAT, 0x0500);
        gpu.regs.insert(PGRAPH_FECS_INTR, 0x0003);
        gpu.regs.insert(PGRAPH_FECS_CTXCTL_CODE, FECS_E_BAD_FWMTHD);
        gpu.regs.insert(PGRAPH_FECS_CTXCTL_CLASS, 0xa0c0);
        gpu.regs.insert(PGRAPH_FECS_CTXCTL_ADDR, (3 << 16) | 0x0510);
        gpu.regs.insert(PGRAPH_FECS_CTXCTL_DATA, 0xdead_beef);
        gpu.regs.insert(PGRAPH_FIFO, 0x0000_0001);

        let mut svc = Gk104IrqServicer::new(PMC_BIT_PGRAPH);
        assert!(svc.top_half(&mut gpu).unwrap());
        assert_eq!(gpu.regs[&PMC_INTR_EN_0], 0);

        let outcome = svc.thread_service(&mut gpu).unwrap();
        assert_eq!(gpu.err_reads_before_clear, 4);
        assert_eq!(gpu.regs[&PGRAPH_FECS_IRQ_STAT], 0);
        assert_eq!(gpu.regs[&PGRAPH_FECS_INTR], 0);
        assert!(gpu.popped_fwmthd);
        assert_eq!(gpu.regs[&PGRAPH_INTR], 0);
        assert_eq!(gpu.regs[&PGRAPH_FIFO], PGRAPH_FIFO_ENABLE_ALL);
        assert_eq!(gpu.regs[&PMC_INTR_EN_0], 1);
        assert_eq!(outcome.pgraph_serviced, PGRAPH_INTR_FECS_ERROR);
        assert_eq!(outcome.fecs_err_info, FECS_ERR_VALID | (3 << 16) | 3);
        assert_eq!(outcome.fecs_err_mthd, 0xa0c0_0510);
        assert_eq!(outcome.fecs_err_data, 0xdead_beef);
        assert_eq!(outcome.stuck_mask, 0);
        assert_eq!(outcome.rearmed_mask, PMC_BIT_PGRAPH);
    }

    #[test]
    fn captures_non_fwmthd_fecs_error_and_quarantines_stuck_pmc_bit_in_hw_mask() {
        let mut gpu = MockGk104::new();
        gpu.regs.insert(PMC_INTR_EN_0, 1);
        gpu.regs
            .insert(PMC_INTR_MSK_0_REG, PMC_BIT_PFIFO | PMC_BIT_PGRAPH | 0x2);
        gpu.regs.insert(PGRAPH_INTR, PGRAPH_INTR_FECS_ERROR);
        gpu.regs.insert(PGRAPH_FECS_INTR, 0x0001);
        gpu.regs.insert(PGRAPH_FECS_CTXCTL_CODE, 0x0002);
        gpu.regs.insert(PGRAPH_FIFO, PGRAPH_FIFO_ENABLE_ALL);
        gpu.stuck_pmc = PMC_BIT_PGRAPH;

        let mut svc = Gk104IrqServicer::new(PMC_BIT_PFIFO | PMC_BIT_PGRAPH);
        assert!(svc.top_half(&mut gpu).unwrap());
        let outcome = svc.thread_service(&mut gpu).unwrap();
        assert_eq!(outcome.fecs_err_info, FECS_ERR_VALID | 2);
        assert_eq!(outcome.stuck_mask, PMC_BIT_PGRAPH);
        assert_eq!(outcome.rearmed_mask, PMC_BIT_PFIFO);
        // Hardware source mask disables only PGRAPH, preserving PFIFO and unrelated bit 0x2.
        assert_eq!(gpu.regs[&PMC_INTR_MSK_0_REG], PMC_BIT_PFIFO | 0x2);
        assert_eq!(gpu.regs[&PMC_INTR_EN_0], 1);
    }

    #[test]
    fn failed_hw_mask_write_does_not_commit_quarantine_state() {
        let mut gpu = MockGk104::new();
        gpu.regs.insert(PMC_INTR_EN_0, 1);
        gpu.regs.insert(PMC_INTR_MSK_0_REG, PMC_BIT_PGRAPH);
        gpu.stuck_pmc = PMC_BIT_PGRAPH;
        gpu.fail_hw_mask_write = true;

        let mut svc = Gk104IrqServicer::new(PMC_BIT_PGRAPH);
        assert_eq!(svc.thread_service(&mut gpu), Err(NvStatus(0x40)));
        assert_eq!(svc.active_mask, PMC_BIT_PGRAPH);
        assert_eq!(svc.stuck_mask, 0);
    }

    #[test]
    fn preserves_deferred_pdisp_supervisor_stop_without_quarantine() {
        let mut gpu = MockGk104::new();
        gpu.regs.insert(PMC_INTR_EN_0, 1);
        gpu.regs.insert(disp_irq::NV_PDISP_DSI_RM_INTR_SV, 0x3);

        let mut svc = Gk104IrqServicer::new(NV_PMC_INTR_PDISP_BIT);
        assert!(svc.top_half(&mut gpu).unwrap());
        let outcome = svc.thread_service(&mut gpu).unwrap();
        // Only the lowest stop (0x1) is acked; 0x2 stays pending and PDISP stays armed.
        assert_eq!(outcome.display_stops, 0x1);
        assert_eq!(outcome.stuck_mask, 0);
        assert_eq!(outcome.rearmed_mask, NV_PMC_INTR_PDISP_BIT);
        assert_eq!(gpu.regs[&disp_irq::NV_PDISP_DSI_RM_INTR_SV], 0x2);

        // Next interrupt pass consumes the deferred stop 0x2 cleanly.
        assert!(svc.top_half(&mut gpu).unwrap());
        let outcome2 = svc.thread_service(&mut gpu).unwrap();
        assert_eq!(outcome2.display_stops, 0x2);
        assert_eq!(outcome2.stuck_mask, 0);
        assert_eq!(outcome2.rearmed_mask, NV_PMC_INTR_PDISP_BIT);
        assert_eq!(gpu.regs[&disp_irq::NV_PDISP_DSI_RM_INTR_SV], 0);
    }

    #[test]
    fn retains_acknowledged_display_stop_when_later_step_fails() {
        let mut gpu = MockGk104::new();
        gpu.regs.insert(PMC_INTR_EN_0, 1);
        gpu.regs.insert(disp_irq::NV_PDISP_DSI_RM_INTR_SV, 0x1);
        gpu.regs.insert(PFIFO_INTR_0, 0x1);
        gpu.inject_read = Some((PFIFO_INTR_0, 0xbadf_130a));

        let mut svc = Gk104IrqServicer::new(NV_PMC_INTR_PDISP_BIT | PMC_BIT_PFIFO);
        assert_eq!(svc.thread_service(&mut gpu), Err(NvStatus(0x40)));
        assert_eq!(svc.pending_outcome().display_stops, 0x1);
        let outcome = svc.thread_service(&mut gpu).unwrap();
        assert_eq!(outcome.display_stops, 0x1);
        assert_eq!(outcome.pfifo_serviced, 0x1);
        assert_eq!(svc.pending_outcome().display_stops, 0);
    }

    #[test]
    fn clears_pfifo_pbdma_and_runlist_leaves_before_summary() {
        let mut gpu = MockGk104::new();
        gpu.strict_pfifo_leaves = true;
        gpu.regs.insert(PMC_INTR_EN_0, 1);
        gpu.regs.insert(PFIFO_INTR_RUNLIST, 0x0003);
        gpu.regs.insert(PFIFO_INTR_PBDMA_ID, 0x0002);
        gpu.regs.insert(PPBDMA_INTR_0_BASE + PPBDMA_STRIDE, 0x0004);

        let mut svc = Gk104IrqServicer::new(PMC_BIT_PFIFO);
        assert!(svc.top_half(&mut gpu).unwrap());
        let outcome = svc.thread_service(&mut gpu).unwrap();
        assert_eq!(gpu.regs[&PFIFO_INTR_RUNLIST], 0);
        assert_eq!(gpu.regs[&(PPBDMA_INTR_0_BASE + PPBDMA_STRIDE)], 0);
        assert_eq!(gpu.regs[&PFIFO_INTR_PBDMA_ID], 0);
        assert_eq!(outcome.stuck_mask, 0);
        assert_eq!(outcome.rearmed_mask, PMC_BIT_PFIFO);
    }

    #[test]
    fn rejects_pri_fault_in_fecs_ctxctl_code_and_irq_stat() {
        let mut gpu = MockGk104::new();
        gpu.regs.insert(PMC_INTR_EN_0, 1);
        gpu.regs.insert(PGRAPH_INTR, PGRAPH_INTR_FECS_ERROR);
        gpu.regs.insert(PGRAPH_FECS_INTR, 1);
        gpu.regs.insert(PGRAPH_FECS_CTXCTL_CODE, 0xbadf_130a);

        let mut svc = Gk104IrqServicer::new(PMC_BIT_PGRAPH);
        assert_eq!(svc.thread_service(&mut gpu), Err(NvStatus(0x40)));
        assert_eq!(gpu.regs[&PGRAPH_FECS_INTR], 1);
        assert_eq!(gpu.regs[&PGRAPH_INTR], PGRAPH_INTR_FECS_ERROR);

        gpu.regs.insert(PGRAPH_FECS_CTXCTL_CODE, 0x0002);
        gpu.inject_read = Some((PGRAPH_FECS_IRQ_STAT, 0xbadf_130a));
        assert_eq!(svc.thread_service(&mut gpu), Err(NvStatus(0x40)));
        assert_eq!(gpu.regs[&PGRAPH_INTR], PGRAPH_INTR_FECS_ERROR);
    }

    #[test]
    fn clears_pgraph_exception_leaves_before_summary() {
        let mut gpu = MockGk104::new();
        gpu.strict_pgraph_exception = true;
        gpu.regs.insert(PMC_INTR_EN_0, 1);
        gpu.regs.insert(PGRAPH_INTR, 1 << 21);
        gpu.regs
            .insert(PGRAPH_EXCEPTION, PGRAPH_EX_FE | PGRAPH_EX_SKED);
        gpu.regs.insert(0x0040_4000, 0x0000_0004);
        gpu.regs.insert(0x0040_7020, 0x0000_0001);
        gpu.regs.insert(PGRAPH_EXCEPTION1, 0x0000_0001);
        gpu.regs.insert(PGRAPH_EXCEPTION2, 0x0000_0002);
        gpu.regs.insert(PGRAPH_FIFO, PGRAPH_FIFO_ENABLE_ALL);

        let mut svc = Gk104IrqServicer::new(PMC_BIT_PGRAPH);
        let outcome = svc.thread_service(&mut gpu).unwrap();
        assert!(!gpu.pgraph_summary_cleared_with_leaf_set);
        assert_eq!(gpu.regs[&0x0040_4000], 0);
        assert_eq!(gpu.regs[&0x0040_7020], 0);
        assert_eq!(gpu.regs[&PGRAPH_EXCEPTION1], 0);
        assert_eq!(gpu.regs[&PGRAPH_EXCEPTION2], 0);
        assert_eq!(gpu.regs[&PGRAPH_EXCEPTION], 0);
        assert_eq!(outcome.stuck_mask, 0);
        assert_eq!(outcome.rearmed_mask, PMC_BIT_PGRAPH);
    }

    #[test]
    fn retries_pending_fifo_restore_even_when_pgraph_intr_is_clear() {
        let mut gpu = MockGk104::new();
        gpu.regs.insert(PMC_INTR_EN_0, 1);
        gpu.regs.insert(PGRAPH_INTR, PGRAPH_INTR_FECS_ERROR);
        gpu.regs.insert(PGRAPH_FIFO, 0x0000_0001);
        gpu.fail_next_fifo_read = true;

        let mut svc = Gk104IrqServicer::new(PMC_BIT_PGRAPH);
        assert_eq!(svc.thread_service(&mut gpu), Err(NvStatus(0x40)));
        assert!(svc.pending_fifo_restore);
        assert_eq!(gpu.regs[&PGRAPH_INTR], 0);

        let outcome = svc.thread_service(&mut gpu).unwrap();
        assert!(!svc.pending_fifo_restore);
        assert_eq!(gpu.regs[&PGRAPH_FIFO], PGRAPH_FIFO_ENABLE_ALL);
        assert_eq!(outcome.rearmed_mask, PMC_BIT_PGRAPH);
    }

    #[test]
    fn drains_second_event_without_quarantine() {
        let mut gpu = MockGk104::new();
        gpu.regs.insert(PMC_INTR_EN_0, 1);
        gpu.regs.insert(PGRAPH_INTR, 1 << 4);
        gpu.regs.insert(PGRAPH_FIFO, PGRAPH_FIFO_ENABLE_ALL);
        gpu.reassert_pgraph_once = 1 << 4;

        let mut svc = Gk104IrqServicer::new(PMC_BIT_PGRAPH);
        assert!(svc.top_half(&mut gpu).unwrap());
        let outcome = svc.thread_service(&mut gpu).unwrap();
        assert_eq!(outcome.stuck_mask, 0);
        assert_eq!(outcome.rearmed_mask, PMC_BIT_PGRAPH);
        assert_eq!(gpu.regs[&PGRAPH_INTR], 0);
        assert_eq!(gpu.regs[&PMC_INTR_EN_0], 1);
    }

    #[test]
    fn clears_pfifo_mmu_fault_and_hce_leaves_before_summary() {
        let mut gpu = MockGk104::new();
        gpu.strict_pfifo_leaves = true;
        gpu.regs.insert(PMC_INTR_EN_0, 1);
        gpu.regs.insert(PFIFO_INTR_MMU_FAULT_ID, 0x0001);
        gpu.regs.insert(PFIFO_INTR_PBDMA_ID, 0x0002);
        gpu.regs
            .insert(PPBDMA_HCE_INTR_BASE + PPBDMA_STRIDE, 0x0010);

        let mut svc = Gk104IrqServicer::new(PMC_BIT_PFIFO);
        let outcome = svc.thread_service(&mut gpu).unwrap();
        assert_eq!(gpu.regs[&PFIFO_INTR_MMU_FAULT_ID], 0);
        assert_eq!(gpu.regs[&(PPBDMA_HCE_INTR_BASE + PPBDMA_STRIDE)], 0);
        assert_eq!(gpu.regs[&PFIFO_INTR_PBDMA_ID], 0);
        assert_eq!(outcome.stuck_mask, 0);
        assert_eq!(outcome.rearmed_mask, PMC_BIT_PFIFO);
    }

    #[test]
    fn allows_ffff_ffff_in_fecs_method_data_word() {
        let mut gpu = MockGk104::new();
        gpu.regs.insert(PMC_INTR_EN_0, 1);
        gpu.regs.insert(PGRAPH_INTR, PGRAPH_INTR_FECS_ERROR);
        gpu.regs.insert(PGRAPH_FECS_INTR, 1);
        gpu.regs.insert(PGRAPH_FECS_CTXCTL_CODE, FECS_E_BAD_FWMTHD);
        gpu.regs.insert(PGRAPH_FECS_CTXCTL_CLASS, 0xa0c0);
        gpu.regs.insert(PGRAPH_FECS_CTXCTL_ADDR, 0x0510);
        gpu.regs.insert(PGRAPH_FECS_CTXCTL_DATA, u32::MAX);
        gpu.regs.insert(PGRAPH_FIFO, PGRAPH_FIFO_ENABLE_ALL);

        let mut svc = Gk104IrqServicer::new(PMC_BIT_PGRAPH);
        let outcome = svc.thread_service(&mut gpu).unwrap();
        assert_eq!(outcome.fecs_err_data, u32::MAX);
        assert_eq!(gpu.regs[&PGRAPH_INTR], 0);
        assert_eq!(gpu.regs[&PMC_INTR_EN_0], 1);
    }

    #[test]
    fn defers_second_fecs_error_during_redrain() {
        let mut gpu = MockGk104::new();
        gpu.regs.insert(PMC_INTR_EN_0, 1);
        gpu.regs.insert(PGRAPH_INTR, PGRAPH_INTR_FECS_ERROR);
        gpu.regs.insert(PGRAPH_FECS_INTR, 1);
        gpu.regs.insert(PGRAPH_FECS_CTXCTL_CODE, 0x0002);
        gpu.regs.insert(PGRAPH_FIFO, PGRAPH_FIFO_ENABLE_ALL);
        gpu.regs.insert(PFIFO_INTR_0, 0x0001);
        gpu.second_fecs_code = 0x0004;

        let mut svc = Gk104IrqServicer::new(PMC_BIT_PGRAPH | PMC_BIT_PFIFO);
        let out1 = svc.thread_service(&mut gpu).unwrap();
        assert_eq!(out1.fecs_err_info, FECS_ERR_VALID | 2);
        assert_eq!(out1.stuck_mask, 0);
        assert_eq!(gpu.regs[&PGRAPH_INTR], PGRAPH_INTR_FECS_ERROR);

        let out2 = svc.thread_service(&mut gpu).unwrap();
        assert_eq!(out2.fecs_err_info, FECS_ERR_VALID | 4);
        assert_eq!(gpu.regs[&PGRAPH_INTR], 0);
    }

    #[test]
    fn keeps_second_sv_stop_latched_when_pfifo_redrains() {
        let mut gpu = MockGk104::new();
        gpu.regs.insert(PMC_INTR_EN_0, 1);
        gpu.regs.insert(disp_irq::NV_PDISP_DSI_RM_INTR_SV, 0x3);
        gpu.regs.insert(PFIFO_INTR_0, 0x1);
        gpu.strict_pfifo_leaves = false;

        let mut svc = Gk104IrqServicer::new(NV_PMC_INTR_PDISP_BIT | PMC_BIT_PFIFO);
        let out1 = svc.thread_service(&mut gpu).unwrap();
        assert_eq!(out1.display_stops, 0x1);
        assert_eq!(gpu.regs[&disp_irq::NV_PDISP_DSI_RM_INTR_SV], 0x2);

        let out2 = svc.thread_service(&mut gpu).unwrap();
        assert_eq!(out2.display_stops, 0x2);
        assert_eq!(gpu.regs[&disp_irq::NV_PDISP_DSI_RM_INTR_SV], 0);
    }

    #[test]
    fn retains_pending_outcome_when_unmask_readback_fails() {
        let mut gpu = MockGk104::new();
        gpu.regs.insert(PMC_INTR_EN_0, 1);
        gpu.regs.insert(disp_irq::NV_PDISP_DSI_RM_INTR_SV, 0x1);
        gpu.fail_next_en_read = true;

        let mut svc = Gk104IrqServicer::new(NV_PMC_INTR_PDISP_BIT);
        assert_eq!(svc.thread_service(&mut gpu), Err(NvStatus(0x40)));
        assert_eq!(svc.pending_outcome().display_stops, 0x1);
        assert_eq!(svc.total_serviced, 0);

        let out = svc.thread_service(&mut gpu).unwrap();
        assert_eq!(out.display_stops, 0x1);
        assert_eq!(svc.pending_outcome().display_stops, 0);
        assert_eq!(svc.total_serviced, 1);
    }

    #[test]
    fn retry_after_fecs_irq_stat_fault_acks_and_reports_error_once() {
        let mut gpu = MockGk104::new();
        gpu.regs.insert(PMC_INTR_EN_0, 1);
        gpu.regs.insert(PGRAPH_INTR, PGRAPH_INTR_FECS_ERROR);
        gpu.regs.insert(PGRAPH_FECS_INTR, 1);
        gpu.regs.insert(PGRAPH_FECS_CTXCTL_CODE, 0x0002);
        gpu.regs.insert(PGRAPH_FIFO, PGRAPH_FIFO_ENABLE_ALL);
        gpu.inject_read = Some((PGRAPH_FECS_IRQ_STAT, 0xbadf_130a));

        let mut svc = Gk104IrqServicer::new(PMC_BIT_PGRAPH);
        assert_eq!(svc.thread_service(&mut gpu), Err(NvStatus(0x40)));
        assert_eq!(svc.pending_outcome().fecs_err_info, FECS_ERR_VALID | 2);
        assert_eq!(gpu.regs[&PGRAPH_INTR], PGRAPH_INTR_FECS_ERROR);

        // The retry re-captures the same unacknowledged interrupt and acknowledges it,
        // instead of deferring it on the retained record.
        let out = svc.thread_service(&mut gpu).unwrap();
        assert_eq!(out.fecs_err_info, FECS_ERR_VALID | 2);
        assert_eq!(out.pgraph_serviced, PGRAPH_INTR_FECS_ERROR);
        assert_eq!(gpu.regs[&PGRAPH_INTR], 0);
        assert_eq!(gpu.regs[&PGRAPH_FECS_INTR], 0);
        assert_eq!(gpu.regs[&PMC_INTR_EN_0], 1);

        // The error is not reported a second time.
        let again = svc.thread_service(&mut gpu).unwrap();
        assert_eq!(again.fecs_err_info, 0);
        assert_eq!(again.pgraph_serviced, 0);
    }

    #[test]
    fn acks_non_supervisor_pdisp_awaken_and_error_without_quarantine() {
        let mut gpu = MockGk104::new();
        gpu.regs.insert(PMC_INTR_EN_0, 1);
        gpu.regs.insert(disp_irq::NV_PDISP_DSI_RM_INTR_AWAKEN, 0x1);
        gpu.regs.insert(PDISP_RM_INTR_ERR, 0x2);

        let mut svc = Gk104IrqServicer::new(NV_PMC_INTR_PDISP_BIT);
        assert!(svc.top_half(&mut gpu).unwrap());
        let out = svc.thread_service(&mut gpu).unwrap();
        assert_eq!(gpu.regs[&disp_irq::NV_PDISP_DSI_RM_INTR_AWAKEN], 0);
        assert_eq!(gpu.regs[&PDISP_RM_INTR_ERR], 0);
        assert_eq!(out.stuck_mask, 0);
        assert_eq!(out.rearmed_mask, NV_PMC_INTR_PDISP_BIT);
    }

    #[test]
    fn retry_after_leaf_err_preserves_retained_fecs_error() {
        let mut gpu = MockGk104::new();
        gpu.regs.insert(PMC_INTR_EN_0, 1);
        gpu.regs
            .insert(PGRAPH_INTR, PGRAPH_INTR_FECS_ERROR | (1 << 21));
        gpu.regs.insert(PGRAPH_FECS_INTR, 1);
        gpu.regs.insert(PGRAPH_FECS_CTXCTL_CODE, 0x0002);
        gpu.regs.insert(PGRAPH_FIFO, PGRAPH_FIFO_ENABLE_ALL);
        gpu.inject_read = Some((PGRAPH_EXCEPTION, 0xbadf_130a));

        let mut svc = Gk104IrqServicer::new(PMC_BIT_PGRAPH);
        assert_eq!(svc.thread_service(&mut gpu), Err(NvStatus(0x40)));
        assert_eq!(svc.pending_outcome().fecs_err_info, FECS_ERR_VALID | 2);

        // Even if FECS latches code 0x0004 before retry, the retained record (0x0002) is preserved
        // and error 0x0004 stays latched in hardware for the following call.
        gpu.regs.insert(PGRAPH_FECS_INTR, 1);
        gpu.regs.insert(PGRAPH_FECS_CTXCTL_CODE, 0x0004);
        let out = svc.thread_service(&mut gpu).unwrap();
        assert_eq!(out.fecs_err_info, FECS_ERR_VALID | 2);
        assert_eq!(gpu.regs.get(&PGRAPH_FECS_INTR).copied(), Some(1));
        assert_eq!(
            gpu.regs.get(&PGRAPH_FECS_CTXCTL_CODE).copied(),
            Some(0x0004)
        );

        let next = svc.thread_service(&mut gpu).unwrap();
        assert_eq!(next.fecs_err_info, FECS_ERR_VALID | 4);
        assert_eq!(next.stuck_mask, 0);
        assert_eq!(gpu.regs.get(&PGRAPH_FECS_INTR).copied(), Some(0));
    }

    #[test]
    fn fecs_record_not_redelivered_after_take_pending_outcome() {
        let mut gpu = MockGk104::new();
        gpu.regs.insert(PMC_INTR_EN_0, 1);
        gpu.regs
            .insert(PGRAPH_INTR, PGRAPH_INTR_FECS_ERROR | (1 << 21));
        gpu.regs.insert(PGRAPH_FECS_INTR, 1);
        gpu.regs.insert(PGRAPH_FECS_CTXCTL_CODE, 0x0002);
        gpu.regs.insert(PGRAPH_FIFO, PGRAPH_FIFO_ENABLE_ALL);
        gpu.inject_read = Some((PGRAPH_FECS_IRQ_STAT, 0xbadf_130a));

        let mut svc = Gk104IrqServicer::new(PMC_BIT_PGRAPH);
        assert_eq!(svc.thread_service(&mut gpu), Err(NvStatus(0x40)));
        let consumed = svc.take_pending_outcome();
        assert_eq!(consumed.fecs_err_info, FECS_ERR_VALID | 2);

        // Retry finishes acknowledging the interrupt without returning the consumed record again.
        let out = svc.thread_service(&mut gpu).unwrap();
        assert_eq!(out.fecs_err_info, 0);
        assert_eq!(
            out.pgraph_serviced & (PGRAPH_INTR_FECS_ERROR | (1 << 21)),
            PGRAPH_INTR_FECS_ERROR | (1 << 21)
        );
        assert_eq!(gpu.regs.get(&PGRAPH_FECS_INTR).copied(), Some(0));
    }

    #[test]
    fn display_channel_error_captured_and_cleared() {
        let mut gpu = MockGk104::new();
        gpu.regs.insert(PMC_INTR_EN_0, 1);
        gpu.regs.insert(PDISP_RM_INTR_ERR, PDISP_CHANNEL_ERROR_CORE);
        gpu.regs.insert(PDISP_CHANNEL_ERROR_METHOD, 0x1111_0001);
        gpu.regs.insert(PDISP_CHANNEL_ERROR_METHOD + 4, 0x2222_0002);
        gpu.regs.insert(PDISP_CHANNEL_ERROR_METHOD + 8, 0x3333_0003);

        let mut svc = Gk104IrqServicer::new(NV_PMC_INTR_PDISP_BIT);
        let out = svc.thread_service(&mut gpu).unwrap();
        assert_eq!(
            out.display_channel_error,
            Some([0x1111_0001, 0x2222_0002, 0x3333_0003])
        );
        assert_eq!(gpu.regs.get(&PDISP_RM_INTR_ERR).copied(), Some(0));
        assert_eq!(
            gpu.regs.get(&PDISP_CHANNEL_ERROR_METHOD).copied(),
            Some(PDISP_CHANNEL_ERROR_CLEAR)
        );
    }

    #[test]
    fn consumed_fecs_record_does_not_block_parent_ack_after_exception_fault() {
        let mut gpu = MockGk104::new();
        gpu.regs.insert(PMC_INTR_EN_0, 1);
        gpu.regs
            .insert(PGRAPH_INTR, PGRAPH_INTR_FECS_ERROR | (1 << 21));
        gpu.regs.insert(PGRAPH_FECS_INTR, 1);
        gpu.regs.insert(PGRAPH_FECS_CTXCTL_CODE, 0x0002);
        gpu.regs.insert(PGRAPH_FIFO, PGRAPH_FIFO_ENABLE_ALL);
        gpu.inject_read = Some((PGRAPH_FECS_IRQ_STAT, 0xbadf_130a));

        let mut svc = Gk104IrqServicer::new(PMC_BIT_PGRAPH);
        assert_eq!(svc.thread_service(&mut gpu), Err(NvStatus(0x40)));
        assert_eq!(svc.take_pending_outcome().fecs_err_info, FECS_ERR_VALID | 2);

        // Retry acks the FECS leaf (clearing both flags) and then faults on PGRAPH_EXCEPTION.
        gpu.inject_read = Some((PGRAPH_EXCEPTION, 0xbadf_130a));
        assert_eq!(svc.thread_service(&mut gpu), Err(NvStatus(0x40)));
        assert_eq!(gpu.regs.get(&PGRAPH_FECS_INTR).copied(), Some(0));

        // Next retry must finish acknowledging PGRAPH_INTR instead of deferring forever.
        let out = svc.thread_service(&mut gpu).unwrap();
        assert_eq!(out.fecs_err_info, 0);
        assert_eq!(gpu.regs.get(&PGRAPH_INTR).copied(), Some(0));
        assert_eq!(out.stuck_mask, 0);
    }

    #[test]
    fn display_channel_error_defers_second_and_dedups_consumed() {
        struct FailDispErrAckOnce {
            inner: MockGk104,
            fail: bool,
        }
        impl RegisterIo for FailDispErrAckOnce {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if self.fail && offset == PDISP_RM_INTR_ERR && value == PDISP_CHANNEL_ERROR_CORE {
                    self.fail = false;
                    return Err(NvStatus(0x40));
                }
                self.inner.write32(offset, value)
            }
        }

        // Case 1: consumed record after failed PDISP_RM_INTR_ERR write is not redelivered.
        let mut gpu = FailDispErrAckOnce {
            inner: MockGk104::new(),
            fail: true,
        };
        gpu.inner.regs.insert(PMC_INTR_EN_0, 1);
        gpu.inner
            .regs
            .insert(PDISP_RM_INTR_ERR, PDISP_CHANNEL_ERROR_CORE);
        gpu.inner.regs.insert(PDISP_CHANNEL_ERROR_METHOD, 11);
        gpu.inner.regs.insert(PDISP_CHANNEL_ERROR_METHOD + 4, 12);
        gpu.inner.regs.insert(PDISP_CHANNEL_ERROR_METHOD + 8, 13);

        let mut svc = Gk104IrqServicer::new(NV_PMC_INTR_PDISP_BIT);
        assert_eq!(svc.thread_service(&mut gpu), Err(NvStatus(0x40)));
        assert_eq!(
            svc.take_pending_outcome().display_channel_error,
            Some([11, 12, 13])
        );
        let out = svc.thread_service(&mut gpu).unwrap();
        assert_eq!(out.display_channel_error, None);
        assert_eq!(gpu.inner.regs.get(&PDISP_RM_INTR_ERR).copied(), Some(0));

        // Case 2: second core error arriving while first is retained stays latched and is delivered next.
        let mut gpu2 = MockGk104::new();
        gpu2.regs.insert(PMC_INTR_EN_0, 1);
        gpu2.regs
            .insert(PDISP_RM_INTR_ERR, PDISP_CHANNEL_ERROR_CORE);
        gpu2.regs.insert(PDISP_CHANNEL_ERROR_METHOD, 1);
        gpu2.regs.insert(PDISP_CHANNEL_ERROR_METHOD + 4, 2);
        gpu2.regs.insert(PDISP_CHANNEL_ERROR_METHOD + 8, 3);
        gpu2.fail_next_en_read = true;

        let mut svc2 = Gk104IrqServicer::new(NV_PMC_INTR_PDISP_BIT);
        assert_eq!(svc2.thread_service(&mut gpu2), Err(NvStatus(0x40)));
        assert_eq!(
            svc2.pending_outcome().display_channel_error,
            Some([1, 2, 3])
        );

        gpu2.regs
            .insert(PDISP_RM_INTR_ERR, PDISP_CHANNEL_ERROR_CORE);
        gpu2.regs.insert(PDISP_CHANNEL_ERROR_METHOD, 4);
        gpu2.regs.insert(PDISP_CHANNEL_ERROR_METHOD + 4, 5);
        gpu2.regs.insert(PDISP_CHANNEL_ERROR_METHOD + 8, 6);

        let first = svc2.thread_service(&mut gpu2).unwrap();
        assert_eq!(first.display_channel_error, Some([1, 2, 3]));
        assert_eq!(first.stuck_mask, 0);
        assert_eq!(
            gpu2.regs.get(&PDISP_RM_INTR_ERR).copied(),
            Some(PDISP_CHANNEL_ERROR_CORE)
        );

        let second = svc2.thread_service(&mut gpu2).unwrap();
        assert_eq!(second.display_channel_error, Some([4, 5, 6]));
        assert_eq!(gpu2.regs.get(&PDISP_RM_INTR_ERR).copied(), Some(0));

        // Case 3: failed PDISP_CHANNEL_ERROR_CLEAR write retries even when PDISP_RM_INTR_ERR == 0.
        struct FailDispClearOnce {
            inner: MockGk104,
            fail: bool,
        }
        impl RegisterIo for FailDispClearOnce {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if self.fail
                    && offset == PDISP_CHANNEL_ERROR_METHOD
                    && value == PDISP_CHANNEL_ERROR_CLEAR
                {
                    self.fail = false;
                    return Err(NvStatus(0x40));
                }
                self.inner.write32(offset, value)
            }
        }
        let mut gpu3 = FailDispClearOnce {
            inner: MockGk104::new(),
            fail: true,
        };
        gpu3.inner.regs.insert(PMC_INTR_EN_0, 1);
        gpu3.inner
            .regs
            .insert(PDISP_RM_INTR_ERR, PDISP_CHANNEL_ERROR_CORE);
        gpu3.inner.regs.insert(PDISP_CHANNEL_ERROR_METHOD, 11);
        let mut svc3 = Gk104IrqServicer::new(NV_PMC_INTR_PDISP_BIT);
        assert_eq!(svc3.thread_service(&mut gpu3), Err(NvStatus(0x40)));
        assert_eq!(gpu3.inner.regs.get(&PDISP_RM_INTR_ERR).copied(), Some(0));
        assert_eq!(
            gpu3.inner.regs.get(&PDISP_CHANNEL_ERROR_METHOD).copied(),
            Some(11)
        );
        let _ = svc3.take_pending_outcome();
        let retried = svc3.thread_service(&mut gpu3).unwrap();
        assert_eq!(retried.display_channel_error, None);
        assert_eq!(
            gpu3.inner.regs.get(&PDISP_CHANNEL_ERROR_METHOD).copied(),
            Some(PDISP_CHANNEL_ERROR_CLEAR)
        );
    }

    #[test]
    fn pfifo_leaf_and_display_awaken_retained_across_fault() {
        // PFIFO MMU fault leaf is recorded immediately before a later runlist read fault.
        let mut gpu = MockGk104::new();
        gpu.regs.insert(PMC_INTR_EN_0, 1);
        gpu.regs.insert(
            PFIFO_INTR_0,
            PFIFO_INTR_0_MMU_FAULT | PFIFO_INTR_0_RUNLIST_EVENT,
        );
        gpu.regs.insert(PFIFO_INTR_MMU_FAULT_ID, 0x0001);
        gpu.inject_read = Some((PFIFO_INTR_RUNLIST, 0xbadf_130a));

        let mut svc = Gk104IrqServicer::new(PMC_BIT_PFIFO);
        assert_eq!(svc.thread_service(&mut gpu), Err(NvStatus(0x40)));
        assert_eq!(
            svc.pending_outcome().pfifo_serviced & PFIFO_INTR_0_MMU_FAULT,
            PFIFO_INTR_0_MMU_FAULT
        );

        // Display awaken mask is retained across a subsequent PMC_INTR_EN_0 read fault.
        let mut dgpu = MockGk104::new();
        dgpu.regs.insert(PMC_INTR_EN_0, 1);
        dgpu.regs.insert(disp_irq::NV_PDISP_DSI_RM_INTR_AWAKEN, 0x5);
        dgpu.fail_next_en_read = true;

        let mut dsvc = Gk104IrqServicer::new(NV_PMC_INTR_PDISP_BIT);
        assert_eq!(dsvc.thread_service(&mut dgpu), Err(NvStatus(0x40)));
        assert_eq!(dsvc.pending_outcome().display_awaken, 0x5);
        let out = dsvc.thread_service(&mut dgpu).unwrap();
        assert_eq!(out.display_awaken, 0x5);
    }

    #[test]
    fn non_core_disp_error_captured_and_persistent_defer_quarantines() {
        // Channel 1 error reads 0x6101f0 + 12..+20, clears bit 1, and resets 0x6101fc.
        let mut gpu = MockGk104::new();
        gpu.regs.insert(PMC_INTR_EN_0, 1);
        gpu.regs.insert(PDISP_RM_INTR_ERR, 0x2);
        let ch1 = PDISP_CHANNEL_ERROR_METHOD + 12;
        gpu.regs.insert(ch1, 0x101);
        gpu.regs.insert(ch1 + 4, 0x202);
        gpu.regs.insert(ch1 + 8, 0x303);

        let mut svc = Gk104IrqServicer::new(NV_PMC_INTR_PDISP_BIT);
        let out = svc.thread_service(&mut gpu).unwrap();
        assert_eq!(out.display_channel_error, Some([0x101, 0x202, 0x303]));
        assert_eq!(out.display_channel_error_chid, 1);
        assert_eq!(gpu.regs.get(&PDISP_RM_INTR_ERR).copied(), Some(0));
        assert_eq!(gpu.regs.get(&ch1).copied(), Some(PDISP_CHANNEL_ERROR_CLEAR));

        // Persistent FECS latch (acks succeed but hardware stays asserted) quarantines PGRAPH.
        struct StickyFecs(MockGk104);
        impl RegisterIo for StickyFecs {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                self.0.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if matches!(offset, PGRAPH_FECS_INTR_CLEAR | PGRAPH_INTR) {
                    return Ok(());
                }
                self.0.write32(offset, value)
            }
        }
        let mut sgpu = StickyFecs(MockGk104::new());
        sgpu.0.regs.insert(PMC_INTR_EN_0, 1);
        sgpu.0.regs.insert(PGRAPH_INTR, PGRAPH_INTR_FECS_ERROR);
        sgpu.0.regs.insert(PGRAPH_FECS_INTR, 1);
        sgpu.0.regs.insert(PGRAPH_FECS_CTXCTL_CODE, 0x0002);
        sgpu.0.regs.insert(PGRAPH_FIFO, PGRAPH_FIFO_ENABLE_ALL);

        let mut ssvc = Gk104IrqServicer::new(PMC_BIT_PGRAPH);
        for _ in 0..MAX_SERVICE_PASSES {
            let _ = ssvc.thread_service(&mut sgpu).unwrap();
            if ssvc.stuck_mask != 0 {
                break;
            }
        }
        assert_eq!(ssvc.stuck_mask, PMC_BIT_PGRAPH);
        assert_eq!(ssvc.active_mask, 0);

        // Sticky SV1 supervisor stop (ack write no-ops) quarantines PDISP.
        struct StickySv(MockGk104);
        impl RegisterIo for StickySv {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                self.0.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == disp_irq::NV_PDISP_DSI_RM_INTR_SV {
                    return Ok(());
                }
                self.0.write32(offset, value)
            }
        }
        let mut svgpu = StickySv(MockGk104::new());
        svgpu.0.regs.insert(PMC_INTR_EN_0, 1);
        svgpu
            .0
            .regs
            .insert(disp_irq::NV_PDISP_DSI_RM_INTR_SV, disp_irq::SV_INTR_SV1);
        let mut svsvc = Gk104IrqServicer::new(NV_PMC_INTR_PDISP_BIT);
        for _ in 0..MAX_SERVICE_PASSES {
            let _ = svsvc.thread_service(&mut svgpu).unwrap();
            if svsvc.stuck_mask != 0 {
                break;
            }
        }
        assert_eq!(svsvc.stuck_mask, NV_PMC_INTR_PDISP_BIT);
        assert_eq!(svsvc.active_mask, 0);

        // Repeated identical FECS errors that actually clear must never quarantine PGRAPH.
        let mut rgpu = MockGk104::new();
        rgpu.regs.insert(PMC_INTR_EN_0, 1);
        rgpu.regs.insert(PGRAPH_INTR, PGRAPH_INTR_FECS_ERROR);
        rgpu.regs.insert(PGRAPH_FECS_INTR, 1);
        rgpu.regs.insert(PGRAPH_FECS_CTXCTL_CODE, 0x0002);
        rgpu.regs.insert(PGRAPH_FIFO, PGRAPH_FIFO_ENABLE_ALL);
        let mut rsvc = Gk104IrqServicer::new(PMC_BIT_PGRAPH);
        for _ in 0..(MAX_SERVICE_PASSES + 2) {
            rgpu.second_fecs_code = 0x0002;
            let out = rsvc.thread_service(&mut rgpu).unwrap();
            assert_eq!(out.fecs_err_info, FECS_ERR_VALID | 2);
            assert_eq!(rsvc.stuck_mask, 0);
            assert_eq!(rsvc.active_mask, PMC_BIT_PGRAPH);
        }
    }
}
