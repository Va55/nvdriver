//! GP100 GR reset and re-init core: the `NV_PMC_ENABLE` (`0x200`) GR bit cycle, the FECS/GPCCS
//! IMEM/DMEM scrub wait, [`gp100_gr_init::init`] and the post-reset GR/PFIFO fault-state cleanup
//! of stock `_nv033468rm` / `_nv033167rm`.
//!
//! This is a pure [`Io`] sequence: it has no hardware caller yet and touches no register outside
//! the passed `Io`. The caller holds runlist scheduling and owns the FECS/GPCCS re-bootstrap after
//! this returns. Clock overrides, PMU firmware, voltage, golden context and PFIFO scheduling
//! (`0x2630`) are untouched.
use super::bar0_poll::checked;
use super::gp100_gr_init::{self, read, wait, Topology};
use super::gr_golden::{Io, GENERIC, GR_CUR_CTX, PMC_ENABLE};
use super::legacy_hal::fifo::{NV_PFIFO_PREEMPT_RUNLIST_BASE, NV_PFIFO_SCHED_DISABLE};
use super::legacy_hal::pre_gsp_boot::{
    FALCON_DMACTL, FALCON_DMACTL_SCRUBBING, FECS_FALCON_BASE, GPCCS_FALCON_BASE,
    NV_PMC_ENABLE_PMU_BIT,
};
use nv_rs_abi::NvStatus;

/// `NV_PMC_ENABLE` PFIFO reset bit (`1 << 8`), which a runtime GR reset must leave alone.
const PFIFO_PMC_BIT: u32 = 1 << 8;
/// FECS `NV_PFALCON_FALCON_DMACTL` (`0x409000 + 0x10c`), scrub status in bits 2:1.
const FECS_DMACTL: u32 = FECS_FALCON_BASE + FALCON_DMACTL;
/// GPCCS `NV_PFALCON_FALCON_DMACTL` (`0x41a000 + 0x10c`), scrub status in bits 2:1.
const GPCCS_DMACTL: u32 = GPCCS_FALCON_BASE + FALCON_DMACTL;
/// `NV_PGRAPH_INTR`, W1C.
const PGRAPH_INTR: u32 = 0x40_0100;
/// `NV_PFB_PRI_MMU_FAULT_STATUS`, bit 31 `VALID` cleared by writing 1.
const MMU_FAULT_STATUS: u32 = 0x10_0e60;
const MMU_FAULT_STATUS_VALID: u32 = 0x8000_0000;
/// `NV_PGRAPH_PRI_FECS_CURRENT_CTX` bit 31: a context is resident.
const GR_CUR_CTX_VALID: u32 = 0x8000_0000;
/// `NV_UFLUSH_FB_FLUSH`: write 1 to start, busy while bits 1:0 are set.
const FB_FLUSH: u32 = 0x7_0000;
const FB_FLUSH_BUSY: u32 = 0x3;
/// Same 2 us settle as `gp100_secure_boot::graphics::cycle`.
const PMC_SETTLE_US: u32 = 2;
/// Only runlist 0 is cleared here; `ResetInputs` has no runlist field.
const RUNLIST: u32 = 0;

/// What one reset and re-init pass needs from its caller.
#[derive(Clone, Copy, Debug)]
pub struct ResetInputs<'a> {
    /// The `NV_PMC_ENABLE` (`0x200`) bit of PGRAPH, from the PTOP device table. Must be one
    /// nonzero bit and must not be the PFIFO (bit 8) or PMU (bit 13) bit.
    pub gr_pmc_bit: u32,
    /// Netlist region 6 `sw_nonctx` 8-byte `(register, value)` records for
    /// [`gp100_gr_init::init`]; validated before any MMIO.
    pub sw_nonctx: &'a [u8],
    /// Also clear the PFIFO/MMU engine-fault latches of runlist 0: `0x100e60` W1C when its status
    /// is nonzero, `0x2a30 = 0` and `0x262c = 1`. `false` leaves those registers untouched; the
    /// GR-local `0x409b00`, `0x400100` and FB flush steps always run.
    pub clear_engine_faults: bool,
}

fn valid_gr_pmc_bit(bit: u32) -> bool {
    bit != 0 && bit.count_ones() == 1 && bit & (PFIFO_PMC_BIT | NV_PMC_ENABLE_PMU_BIT) == 0
}

/// Cycles only `gr_pmc_bit` in `NV_PMC_ENABLE`: clear, confirm clear, settle, set, settle, then
/// poll the bit back on.
fn cycle_gr<I: Io>(io: &mut I, gr_pmc_bit: u32) -> Result<(), NvStatus> {
    let pmc = read(io, PMC_ENABLE)?;
    io.write32(PMC_ENABLE, pmc & !gr_pmc_bit);
    let off = read(io, PMC_ENABLE)?;
    if off & gr_pmc_bit != 0 {
        return Err(GENERIC);
    }
    io.delay_us(PMC_SETTLE_US);
    io.write32(PMC_ENABLE, pmc | gr_pmc_bit);
    let _ = read(io, PMC_ENABLE)?;
    io.delay_us(PMC_SETTLE_US);
    wait(
        io,
        |io| checked(io.read32(PMC_ENABLE)),
        |pmc| pmc & gr_pmc_bit != 0,
    )
}

/// Waits for FECS and GPCCS IMEM/DMEM scrubbing (`DMACTL` bits 2:1) to finish.
fn wait_scrub<I: Io>(io: &mut I) -> Result<(), NvStatus> {
    wait(
        io,
        |io| Ok(checked(io.read32(FECS_DMACTL))? | checked(io.read32(GPCCS_DMACTL))?),
        |either| either & FALCON_DMACTL_SCRUBBING == 0,
    )
}

/// Post-init GR state cleanup: drop the stale `FECS_CURRENT_CTX` valid bit, acknowledge pending
/// `NV_PGRAPH_INTR` bits, optionally clear runlist 0 engine faults, then flush the bus.
///
/// The PFIFO/MMU engine-fault clears stay on the safely specified Pascal side: no GV100 HUB
/// replay-cancel (`0x100cbc`) and no `0x259c` fault-unit clear.
fn clear_reset_state<I: Io>(io: &mut I, clear_engine_faults: bool) -> Result<(), NvStatus> {
    let cur_ctx = read(io, GR_CUR_CTX)?;
    io.write32(GR_CUR_CTX, cur_ctx & !GR_CUR_CTX_VALID);

    let intr = read(io, PGRAPH_INTR)?;
    if intr != 0 {
        io.write32(PGRAPH_INTR, intr);
    }

    if clear_engine_faults {
        let status = read(io, MMU_FAULT_STATUS)?;
        if status != 0 {
            io.write32(MMU_FAULT_STATUS, MMU_FAULT_STATUS_VALID);
        }
        io.write32(NV_PFIFO_PREEMPT_RUNLIST_BASE + RUNLIST * 4, 0);
        io.write32(NV_PFIFO_SCHED_DISABLE, 1 << RUNLIST);
    }

    io.write32(FB_FLUSH, 1);
    wait(
        io,
        |io| checked(io.read32(FB_FLUSH)),
        |flush| flush & FB_FLUSH_BUSY == 0,
    )
}

/// Resets GR, waits for the falcons to scrub, runs [`gp100_gr_init::init`] and clears the
/// post-reset GR state, returning the topology that `init` read.
///
/// Every register read rejects a PRI fault word or `u32::MAX` with [`TIMEOUT`] before any later
/// write. Invalid `gr_pmc_bit` or `sw_nonctx` returns [`NvStatus::INVALID_ARGUMENT`] without
/// touching the `Io`. A `gr_pmc_bit` that does not read back clear after the reset write returns
/// [`GENERIC`]; scrub and enable polls are bounded by `MAX_POLLS` and return [`TIMEOUT`].
///
/// The caller must keep channels off GR0 for the whole pass. FECS/GPCCS start and context-size
/// checks are not part of this core, and clock gating is not re-applied here. With
/// `clear_engine_faults` the runlist-0 engine-fault clear writes `0x262c = 1 << 0` as stock step 5
/// does; restoring runlist scheduling stays with the caller.
pub fn reset_and_reinit<I: Io>(io: &mut I, inputs: &ResetInputs<'_>) -> Result<Topology, NvStatus> {
    if !valid_gr_pmc_bit(inputs.gr_pmc_bit) || !gp100_gr_init::sw_nonctx_ok(inputs.sw_nonctx) {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    cycle_gr(io, inputs.gr_pmc_bit)?;
    wait_scrub(io)?;
    let topology = gp100_gr_init::init(io, inputs.sw_nonctx)?;
    clear_reset_state(io, inputs.clear_engine_faults)?;
    Ok(topology)
}

#[cfg(test)]
#[path = "gp100_gr_reset_tests.rs"]
mod tests;
