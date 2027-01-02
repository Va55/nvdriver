//! Storm-guarded GV100 PFIFO (`0x2100`/`0x2a00`, `_nv028258rm`) and PGRAPH
//! (`0x400100`/`0x400500`/`0x400704`/`0x400708`, `_nv032696rm` -> `_nv031677rm`)
//! stall interrupt service engine.
//!
//! Guarantees that a stuck or unacknowledged hardware interrupt source can NEVER
//! cause an infinite IRQ storm: after servicing, `NV_PMC_INTR_0 & active_mask` is
//! re-read; any bit still asserted is permanently masked out of `active_mask` and
//! reported in `ServiceOutcome::stuck_mask` rather than re-enabled in `0x160`.
use crate::gpu::{bar0_poll::is_pri_fault_word, registers::RegisterIo};
use nv_rs_abi::NvStatus;

pub const PMC_INTR_0: u32 = 0x0000_0100;
pub const PMC_INTR_EN_0: u32 = 0x0000_0140;
pub const PMC_INTR_EN_1: u32 = 0x0000_0144;
pub const PMC_INTR_EN_SET_0: u32 = 0x0000_0160;
pub const PMC_INTR_EN_CLEAR_0: u32 = 0x0000_0180;
pub const PMC_INTR_EN_CLEAR_1: u32 = 0x0000_0184;
pub const XVE_EOI: u32 = 0x0008_8704;

pub const PMC_BIT_CE0: u32 = 1 << 5; // 0x0020
pub const PMC_BIT_CE1: u32 = 1 << 6; // 0x0040
pub const PMC_BIT_CE2: u32 = 1 << 7; // 0x0080
pub const PMC_BIT_PFIFO: u32 = 1 << 8; // 0x0100
pub const PMC_BIT_PGRAPH: u32 = 1 << 12; // 0x1000
pub const PMC_BIT_THERM: u32 = 1 << 18; // 0x0004_0000
pub const PMC_BIT_PMU: u32 = 1 << 24; // 0x0100_0000
/// `NV_PMC_INTR_0` HUB/MMU fault bit (`bit 9`, matching `uvm::replayable_faults::PMC_BIT_HUB`).
pub const PMC_BIT_HUB: u32 = 1 << 9; // 0x0200 (MMU fault + Access Counter)
pub const PMC_BIT_NVLINK: u32 = 1 << 28; // 0x1000_0000
/// Live GV100 stall interrupt mask installed by `LiveIrqContext` / `arm_pgraph_irq`:
/// PFIFO (`bit 8`) + PGRAPH (`bit 12`) + HUB (`bit 9`, non-replayable / PRI MMU faults only;
/// replayable faults on `0x100a2c` bit 27 stay masked and are serviced by the UVM poller).
pub const GV100_LIVE_IRQ_MASK: u32 = PMC_BIT_PFIFO | PMC_BIT_PGRAPH | PMC_BIT_HUB;

const PFIFO_INTR_0: u32 = 0x0000_2100;
const PFIFO_INTR_RUNLIST: u32 = 0x0000_2a00;
const PGRAPH_INTR: u32 = 0x0040_0100;
const PGRAPH_EXCEPTION: u32 = 0x0040_0108;
const PGRAPH_EXCEPTION1: u32 = 0x0040_0118;
const PGRAPH_FIFO: u32 = 0x0040_0500;
const PGRAPH_TRAPPED_ADDR: u32 = 0x0040_0704;
const PGRAPH_TRAPPED_DATA_LO: u32 = 0x0040_0708;
const PGRAPH_SW_023C_REG: u32 = 0x0040_7024;
const PGRAPH_SW_0238_0250_REG: u32 = 0x0041_9bf0;
/// `NV_PGRAPH_PRI_GPCS_TPCS_TEX_IN_DBG` of GV100.
const PGRAPH_TEX_IN_DBG: u32 = 0x0041_9a00;
/// `NV_PGRAPH_PRI_BES_CROP_DEBUG4` of GV100.
const PGRAPH_CROP_DEBUG4: u32 = 0x0040_894c;
/// The warp report mask that `0x1528` with data 1 writes: the start value `0x04c1eb72` and the bits
/// of the warp codes `0x02` and `0x12`. Stock writes all ones, but stops the channel on a single error
/// for only these two of the added codes. nvdriver stops it for every code (stock divergence SD-3343).
const PGRAPH_WARP_REPORT_1528: u32 = 0x04c5_eb76;
/// The class of each of the 8 subchannels, bits 15:0.
const PGRAPH_SUBCHANNEL_CLASS: u32 = 0x0040_4200;
const PGRAPH_INTR_SW_METHOD: u32 = 0x0000_0010;
const PGRAPH_INTR_EXCEPTION: u32 = 0x0020_0000;
const PGRAPH_EX_FE: u32 = 1 << 0;
const PGRAPH_EX_MEMFMT: u32 = 1 << 1;
const PGRAPH_EX_PD: u32 = 1 << 2;
const PGRAPH_EX_SCC: u32 = 1 << 3;
const PGRAPH_EX_DS: u32 = 1 << 4;
const PGRAPH_EX_MME: u32 = 1 << 7;
const PGRAPH_EX_SKED: u32 = 1 << 8;
const PGRAPH_EX_FE_DEBUG: u32 = 1 << 9;
const PGRAPH_EX_GPC: u32 = 1 << 24;
const PGRAPH_EX_BE: u32 = 1 << 25;
/// Non-GPC `NV_PGRAPH_EXCEPTION` (`0x400108`) HWW unit bits that represent fatal
/// graphics-engine faults requiring Xid 13 Robust Channel recovery.
pub const PGRAPH_EX_NON_GPC_HWW_MASK: u32 = PGRAPH_EX_FE
    | PGRAPH_EX_MEMFMT
    | PGRAPH_EX_PD
    | PGRAPH_EX_SCC
    | PGRAPH_EX_DS
    | PGRAPH_EX_MME
    | PGRAPH_EX_SKED;
/// `NV_PGRAPH_PRI_FECS_CURRENT_CTX`: bit 31 = VALID, bits 27:0 = instance-block phys >> 12.
pub const FECS_CURRENT_CTX: u32 = 0x0040_9b00;
const PGRAPH_HWW_RESET_BIT30: u32 = 0x4000_0000;
/// `gr_load_sequence`: bit 31 turns the errors of a unit on.
const HWW_ENABLE: u32 = 0xc000_0000;
const PGRAPH_ECC_RESET_BIT31: u32 = 0x8000_0000;
const FECS_ECC_STATUS: u32 = 0x0040_9678;
/// Uncorrectable SM ECC status bitmasks for each Volta (`GV100`/`GV11B`) per-TPC SM ECC
/// status register (`base + off`, `base = 0x504000 + gpc * 0x8000 + tpc * 0x800`), covering
/// both per-subarray `UNCORRECTED_ERR_*` flags and `UNCORRECTED_ERR_TOTAL_COUNTER_OVERFLOW`:
/// - `+0x358` LRF: bits 8..=15 (`QRFDP0..7`) | bit 26 (overflow)
/// - `+0x36c` L1_DATA: bits 2..=3 (`EL1_0..1`) | bit 10 (overflow)
/// - `+0x624` L1_TAG: bits 2..=3 (`EL1_0..1`) | bits 6..=7 (`PIXRPF`/`MISS_FIFO`) | bit 10 (overflow)
/// - `+0x638` CBU: bits 4..=7 (`WARP`/`BARRIER` SM0..1) | bit 18 (overflow)
///
/// GV11B has one for the ICACHE too (`+0x64c`). GV100 does not: that offset answers `0xbadf5040` on
/// every TPC, and the start-up of stock 580.178.04 clears the other four but not this one.
const SM_LRF_ECC_UNCORRECTED_MASK: u32 = 0x0400_ff00;
const SM_L1_DATA_ECC_UNCORRECTED_MASK: u32 = 0x0000_040c;
const SM_L1_TAG_ECC_UNCORRECTED_MASK: u32 = 0x0000_04cc;
const SM_CBU_ECC_UNCORRECTED_MASK: u32 = 0x0004_00f0;
/// Bit 5 (`0x20`) in the per-TPC SM ECC/exception summary (`base + 0x614`, broadcast `0x419e14`)
/// indicates an uncorrected SM ECC error; bit 4 (`0x10`) indicates a corrected SBE.
const TPC_SM_ECC_UNCORRECTED_BIT: u32 = 1 << 5;
/// Fatal bits of an SM's `HWW_GLOBAL_ESR` (`base + 0x734` / `base + 0x7b4`, before Volta
/// `base + 0x650`): bit 2 (`MULTIPLE_WARP_ERRORS`), bit 5 (`BPT_PAUSE`) and bit 8 (`ERROR_IN_TRAP`).
/// A shader `trap` raises only bit 5, with a zero warp ESR, and the kernel never ends unless someone
/// acts. With stock libcuda asks for a reset of the channel (Xid 43, CUDA 719); here the interrupt
/// stops it with Xid 13, stock divergence SD-5265c. Excludes the debugger bits 4 (`BPT_INT`) and 6
/// (`SINGLE_STEP_COMPLETE`).
pub const SM_HWW_GLOBAL_ESR_FATAL_MASK: u32 = (1 << 2) | (1 << 5) | (1 << 8);
/// Another warp of the SM had an error too. The warp ESR has only the first one.
const SM_GLOBAL_ESR_MULTIPLE_WARP_ERRORS: u32 = 1 << 2;

/// The warp error with which an SM of a GV100 answers the cancel of an MMU fault (580.178.04
/// `_nv032533rm`: "MMU NACK Errors"). It is no error of its own. Stock's function for the chips
/// before Volta (`_nv032531rm`) does not know this error.
pub const MMU_NACK: u32 = 0x20;

pub const fn is_mmu_nack(warp_esr: u32) -> bool {
    warp_esr == MMU_NACK
}

/// The fatal bits in the global ESR of an SM with this warp ESR. All warps that wait for a page of
/// the MMU fault get the MMU_NACK, so "multiple warp errors" next to it is no other error.
/// `nack`: the chip has MMU_NACK. On another chip 0x20 is a warp error like each other one.
const fn fatal_global_bits(nack: bool, warp_esr: u32, global_esr: u32) -> u32 {
    let same = if nack && is_mmu_nack(warp_esr) {
        SM_GLOBAL_ESR_MULTIPLE_WARP_ERRORS
    } else {
        0
    };
    global_esr & SM_HWW_GLOBAL_ESR_FATAL_MASK & !same
}

/// The warp ESR to keep of two SMs: the first one with an error, but not an MMU_NACK if the other one
/// has another error. `nack` as in [`fatal_global_bits`].
const fn first_warp_error(nack: bool, kept: u32, next: u32) -> u32 {
    if kept == 0 || (nack && is_mmu_nack(kept) && next != 0) {
        next
    } else {
        kept
    }
}

/// Bit positions inside [`PgraphExceptionSummary::sm_ecc_uncorrected`].
pub const SM_ECC_UNIT_LRF: u32 = 1 << 0;
pub const SM_ECC_UNIT_L1_DATA: u32 = 1 << 1;
pub const SM_ECC_UNIT_L1_TAG: u32 = 1 << 2;
pub const SM_ECC_UNIT_CBU: u32 = 1 << 3;
pub const SM_ECC_UNIT_TPC_SUMMARY: u32 = 1 << 5;
pub const SM_ECC_UNIT_SHM: u32 = 1 << 6;
/// Broadcast GPC ECC status registers (GCC L1.5 `_nv032487rm`, GPCMMU L1TLB `_nv032504rm`
/// use RESET = bit 30; GPCCS `_nv032497rm` uses RESET = bit 31).
const BCAST_GPC_ECC_BIT30_REGS: [u32; 2] = [0x0041_9044, 0x0041_8310];
const BCAST_GPCCS_ECC_STATUS: u32 = 0x0041_a678;
/// GP10x per-TPC SM error registers (`base + off`; one SM per TPC). Volta moved them to
/// `+0x730`/`+0x734` and put SM ECC status registers in this range: on GP10x `+0x64c` is
/// the global ESR report mask (`0x17f` with NVIDIA's driver), not an ICACHE ECC status.
///
/// GP100 has the pair at the same offsets, as in Nouveau (`gf100_gr_trap_mp`), and one pair per
/// TPC: when every SM of a Tesla P100 fails, NVIDIA's driver 580.178.04 logs each of the 28 TPCs
/// with this pair. It also counts one SM per TPC on that card (`super::pascal_sm_order`).
///
/// Maxwell has the pair there too: the start-up of stock 580.178.04 clears both on a GM107, and nvgpu's
/// GM20B header names them.
const GP10X_SM_HWW_WARP_ESR: u32 = 0x648;
const GP10X_SM_HWW_GLOBAL_ESR: u32 = 0x650;
/// The SM registers of a TPC that a sweep reads: the offset, and the value that clears it.
const GP10X_SM_REGS: [(u32, u32); 2] = [
    (GP10X_SM_HWW_WARP_ESR, 0),
    (GP10X_SM_HWW_GLOBAL_ESR, u32::MAX),
];
/// The same on Volta. The first four are the ECC status registers (RESET = bit 30 in 580.196.07
/// `_nv032041rm` LRF, `_nv032035rm` L1_DATA, `_nv032038rm` L1_TAG, `_nv032024rm` CBU),
/// the others the HWW warp and global ESRs of SM0 and SM1 and the global ESR of the TPC
/// (`_nv032293rm`).
const GV100_SM_REGS: [(u32, u32); 9] = [
    (0x358, PGRAPH_HWW_RESET_BIT30),
    (0x36c, PGRAPH_HWW_RESET_BIT30),
    (0x624, PGRAPH_HWW_RESET_BIT30),
    (0x638, PGRAPH_HWW_RESET_BIT30),
    (0x730, 0),
    (0x7b0, 0),
    (0x734, u32::MAX),
    (0x7b4, u32::MAX),
    (0x614, u32::MAX),
];
const SM_ECC_REGS: usize = 4;
/// Global ESR bit for a double-bit ECC error in a memory of the SM (`ecc_ded_error` in nvgpu's
/// headers for GP10B and GP106).
const GP100_SM_HWW_GLOBAL_ESR_ECC_DED: u32 = 1 << 30;
/// ECC status words of a GP100's TPC (`base + off`), each with its double-bit errors and its unit: the
/// register file (LRF) and the shared memory (SHM). NVIDIA's Pascal Tuning Guide names ECC for both on
/// GP100. The words are those of nvgpu (MIT), whose headers for GP10B and GP106 agree; it has none for
/// GP100. Volta has a clock gating register at `+0x4a0`.
const GP100_SM_ECC_STATUS: [(u32, u32, u32); 2] = [
    (0x6b8, 0xf00, SM_ECC_UNIT_LRF),
    (0x4a0, 0x300, SM_ECC_UNIT_SHM),
];
const BCAST_TPC_BASE: u32 = 0x0041_9800;
/// `NV_PGRAPH_PRI_GPC0_GPCCS_GPC_EXCEPTION` (`GPC + 0x2c90`): the units of a GPC with an error.
const GPC_EXCEPTION: u32 = 0x2c90;
const GPC_EX_PES: u32 = 1 << 4;
/// The GPC units whose error stops the channel: PROP (bit 0), ZCULL (1), SETUP (3) and PES (4).
/// `_nv032471rm` marks each of them as an error whatever its ESR says. It reports nothing for the
/// GCC (2), GPCCS (14) and GPC MMU (15) of a GPU up to Volta, nor for bit 5.
const GPC_EX_UNITS: u32 = (1 << 0) | (1 << 1) | (1 << 3) | GPC_EX_PES;
/// The error registers of PROP, ZCULL and SETUP: the bit of [`GPC_EXCEPTION`] and the offset in the
/// GPC.
const GPC_UNIT_ESRS: [(u32, u32); 3] = [(1 << 0, 0x420), (1 << 1, 0x900), (1 << 3, 0x824)];
const TPC_EX_SM: u32 = 1 << 1;
const TPC_EX_PE: u32 = 1 << 2;
const TPC_EX_MPC: u32 = 1 << 4;
/// The TPC units (`TPC + 0x508`) that `_nv032471rm` treats the same: PE (bit 2) and MPC (4).
/// TEX (0) and bit 3, which it reports on Maxwell and Pascal only, are stock divergence SD-5265.
const TPC_EX_UNITS: u32 = TPC_EX_PE | TPC_EX_MPC;
const PMC_BOOT_0: u32 = 0;
const PMC_BOOT_42: u32 = 0x0a00;
const PPWR_FALCON_IRQSTAT: u32 = 0x0010_a008;
const PPWR_FALCON_IRQSCLR: u32 = 0x0010_a004;
const THERM_INTR_0: u32 = 0x0002_0100;
/// `NV_PFB_NISO_INTR` (`0x100a20`), `EN_SET` (`0x100a2c`), `EN_CLR` (`0x100a34`) — GV100 HUB
/// MMU fault interrupt registers (`analysis/closed-driver-580/memory.md`, `_nv040801rm`).
pub const PFB_NISO_INTR: u32 = 0x0010_0a20;
pub const PFB_NISO_INTR_EN_SET: u32 = 0x0010_0a2c;
pub const PFB_NISO_INTR_EN_CLEAR: u32 = 0x0010_0a34;
/// `NV_PFB_NISO_INTR` bit 29 (`0x2000_0000`): non-replayable fault notify.
pub const PFB_NISO_INTR_MMU_NONREPLAYABLE_FAULT_NOTIFY: u32 = 1 << 29;
/// `NV_PFB_NISO_INTR` bit 31 (`0x8000_0000`): PRI/other MMU fault notify (`0x100e4c..0x100e60`,
/// raised whenever `NV_PFB_PRI_MMU_FAULT_STATUS.VALID` latches while fault buffer 0 is disabled,
/// matching stock 580.178.04 `kgmmuServicePriFaults_GV100` `bNonReplayBufDis` handling).
pub const PFB_NISO_INTR_MMU_OTHER_FAULT_NOTIFY: u32 = 1 << 31;
/// HUB non-replayable/PRI MMU fault interrupt bits enabled on live GV100 (`bit 31 | bit 29`,
/// stock divergence SD-2209). The owner of replayable queue 1 controls bit 27 separately.
pub const GV100_HUB_NON_REPLAYABLE_INTR_MASK: u32 =
    PFB_NISO_INTR_MMU_OTHER_FAULT_NOTIFY | PFB_NISO_INTR_MMU_NONREPLAYABLE_FAULT_NOTIFY;

/// GV100 Access Counter Notify Buffer (`0xc365`, `ACCESS_COUNTER_NOTIFY_BUFFER`) registers.
pub const NV_PFB_NISO_ACCESS_COUNTER_NOTIFY_BUFFER_LO: u32 = 0x0010_0a00;
pub const NV_PFB_NISO_ACCESS_COUNTER_NOTIFY_BUFFER_HI: u32 = 0x0010_0a04;
pub const NV_PFB_NISO_ACCESS_COUNTER_NOTIFY_BUFFER_GET: u32 = 0x0010_0a08;
pub const NV_PFB_NISO_ACCESS_COUNTER_NOTIFY_BUFFER_PUT: u32 = 0x0010_0a0c;
pub const NV_PFB_NISO_ACCESS_COUNTER_NOTIFY_BUFFER_INFO: u32 = 0x0010_0a10;
pub const NV_PFB_NISO_ACCESS_COUNTER_NOTIFY_BUFFER_CONFIG: u32 = 0x0010_0a14;

/// Access Counter Notify Buffer (`0xc365`) controller for hardware-assisted UVM page migration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AccessCounterBuffer {
    pub phys_addr: u64,
    pub size_bytes: u32,
    pub enabled: bool,
    pub threshold: u16,
}

impl Default for AccessCounterBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl AccessCounterBuffer {
    pub const fn new() -> Self {
        Self {
            phys_addr: 0,
            size_bytes: 0,
            enabled: false,
            threshold: 256,
        }
    }

    pub fn enable(
        &mut self,
        io: &mut impl RegisterIo,
        phys_addr: u64,
        size_bytes: u32,
        threshold: u16,
    ) -> Result<(), NvStatus> {
        if phys_addr == 0 || (phys_addr & 0xfff) != 0 || size_bytes < 4096 {
            return Err(NvStatus(0x1f)); // NV_ERR_INVALID_ARGUMENT
        }
        io.write32(
            NV_PFB_NISO_ACCESS_COUNTER_NOTIFY_BUFFER_LO,
            (phys_addr as u32) | 0x1, // EN=1
        )?;
        io.write32(
            NV_PFB_NISO_ACCESS_COUNTER_NOTIFY_BUFFER_HI,
            (phys_addr >> 32) as u32,
        )?;
        io.write32(NV_PFB_NISO_ACCESS_COUNTER_NOTIFY_BUFFER_GET, 0)?;
        io.write32(
            NV_PFB_NISO_ACCESS_COUNTER_NOTIFY_BUFFER_CONFIG,
            u32::from(threshold) & 0x7fff,
        )?;
        self.phys_addr = phys_addr;
        self.size_bytes = size_bytes;
        self.threshold = threshold;
        self.enabled = true;
        Ok(())
    }

    pub fn disable(&mut self, io: &mut impl RegisterIo) -> Result<(), NvStatus> {
        io.write32(NV_PFB_NISO_ACCESS_COUNTER_NOTIFY_BUFFER_LO, 0)?;
        self.enabled = false;
        Ok(())
    }

    pub fn read_put_get(&self, io: &mut impl RegisterIo) -> Result<(u32, u32), NvStatus> {
        let put = io.read32(NV_PFB_NISO_ACCESS_COUNTER_NOTIFY_BUFFER_PUT)?;
        let get = io.read32(NV_PFB_NISO_ACCESS_COUNTER_NOTIFY_BUFFER_GET)?;
        Ok((put, get))
    }

    pub fn advance_get(&self, io: &mut impl RegisterIo, new_get: u32) -> Result<(), NvStatus> {
        io.write32(NV_PFB_NISO_ACCESS_COUNTER_NOTIFY_BUFFER_GET, new_get)
    }
}

/// Summary of a cleared GV100 `NV_PGRAPH_EXCEPTION` (`0x400108`) event.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PgraphExceptionSummary {
    /// Snapshot of `NV_PGRAPH_EXCEPTION` (`0x400108`) before clearing.
    pub exception: u32,
    /// Compact GPC/TPC detail when `PGRAPH_EX_GPC` was set:
    /// `(gpc << 28) | (tpc << 24) | ((g_esr & 0xff) << 16) | (lrf_st & 0xffff)` on Volta;
    /// `(gpc << 28) | (tpc << 24)` on Pascal. The place is that of the first TPC with an
    /// uncorrectable ECC error, else of the first one with other fatal evidence, else of the first
    /// TPC with an exception. An error of a GPC unit gives
    /// `(gpc << 28) | 0x0f00_0000 | unit bits of GPC_EXCEPTION`: `0xf` names no TPC.
    pub gpc_detail: u32,
    /// SM `HWW_WARP_ESR` captured on a faulting TPC (non-zero error code in bits 15:0): the
    /// SM0/SM1 code `& 0xffff` on Volta, the whole register (`+0x648`) on GP10x, where it is the
    /// first non-zero one and can come from a later TPC than `gpc_detail` names. An MMU_NACK only if
    /// no SM has another warp error.
    pub warp_esr: u32,
    /// Non-zero SM0/SM1 `HWW_GLOBAL_ESR` (`base + 0x734`/`0x7b4`, `_nv032293rm`) or
    /// TPC `SM_HWW_GLOBAL_ESR` (`base + 0x614`) bits observed before clearing.
    pub sm_global_esr: u32,
    /// Snapshot of `NV_PGRAPH_PRI_FECS_CURRENT_CTX` (`0x409b00`) before clearing.
    pub current_ctx: u32,
    /// Non-zero fatal SM0/SM1 `HWW_GLOBAL_ESR` bits ([`SM_HWW_GLOBAL_ESR_FATAL_MASK`])
    /// captured on a faulting TPC (strictly excludes TPC summary `+0x614` bits, and the bit that
    /// belongs to an MMU_NACK).
    pub sm_global_esr_fatal: u32,
    /// The chip answers the cancel of an MMU fault with [`MMU_NACK`] (a GV100). On another chip 0x20
    /// is a warp error of its own.
    pub mmu_nack_chip: bool,
    /// Non-zero bitmask of SM SRAM units on a faulting TPC that reported uncorrectable ECC
    /// errors (`SM_ECC_UNIT_*`).
    pub sm_ecc_uncorrected: u32,
    /// `true` when a unit of a GPC or TPC other than an SM has an error (`GPC_EX_UNITS`,
    /// `TPC_EX_UNITS`).
    pub unit_error: bool,
    /// `true` when `gpc_detail` was populated from a TPC with `tpc_ex != 0` or a GPC unit.
    pub gpc_detail_valid: bool,
    /// `true` when `gpc_detail` came from a TPC carrying fatal evidence (uncorrectable SM ECC,
    /// non-zero warp ESR, fatal SM global ESR, or a unit error) or from a GPC unit.
    pub gpc_detail_fatal: bool,
    /// `NV_PPBDMA_HCE_DBG0` (`0x40150 + p * 0x2000`) captured before W1C-clearing `PPBDMA_INTR_1`.
    pub pbdma_hce_dbg0: u32,
    /// `NV_PPBDMA_HCE_DBG1` (`0x40154 + p * 0x2000`) captured before W1C-clearing `PPBDMA_INTR_1`.
    pub pbdma_hce_dbg1: u32,
    /// The first register that could not be read, 0 if there is none: an error in it is not in this
    /// summary.
    pub unread: u32,
}

/// Updates `(detail, valid, fatal)` with a candidate TPC detail without using `0`
/// (legitimate GPC 0 / TPC 0) as an unset sentinel: selects the first fatal detail,
/// else the first valid detail.
#[inline]
fn merge_gpc_detail_fields(
    detail: &mut u32,
    valid: &mut bool,
    fatal: &mut bool,
    cand_detail: u32,
    cand_fatal: bool,
) {
    if !*fatal && (cand_fatal || !*valid) {
        *detail = cand_detail;
        *valid = true;
        *fatal = cand_fatal;
    }
}

/// Merges a candidate `summary` GPC/TPC detail into an aggregated `(detail, valid, fatal)`
/// state without using `0` (legitimate GPC 0 / TPC 0) as an unset sentinel.
///
/// Ignores summaries with `gpc_detail_valid == false`; otherwise selects the first fatal
/// detail, else the first valid detail.
#[inline]
pub fn merge_gpc_detail(
    detail: &mut u32,
    valid: &mut bool,
    fatal: &mut bool,
    summary: &PgraphExceptionSummary,
) {
    if !summary.gpc_detail_valid {
        return;
    }
    merge_gpc_detail_fields(
        detail,
        valid,
        fatal,
        summary.gpc_detail,
        summary.gpc_detail_fatal,
    );
}

impl PgraphExceptionSummary {
    /// Returns the fatal NVIDIA Xid code for this PGRAPH exception:
    /// - `Xid 48` (`DOUBLE_BIT_ECC`) when any TPC SM SRAM unit reported an uncorrectable ECC
    ///   error (LRF, L1_DATA, L1_TAG, CBU, or TPC SM ECC uncorrected summary bit 5; on
    ///   GP100 LRF, SHM, or global ESR bit 30);
    /// - `Xid 13` (`GR_EXCEPTION`) for non-GPC unit HWW faults, errors of the units of a GPC or
    ///   TPC, SM warp exceptions, or fatal SM0/SM1 `HWW_GLOBAL_ESR` bits (`MULTIPLE_WARP_ERRORS |
    ///   BPT_PAUSE | ERROR_IN_TRAP`);
    /// - `None` for benign/correctable exceptions (e.g. corrected SM/GPC/FECS ECC SBEs).
    pub const fn fatal_xid_code(self) -> Option<u32> {
        if self.exception == u32::MAX {
            return None;
        }
        if self.sm_ecc_uncorrected != 0 {
            Some(crate::gpu::rc_recovery::xid::DOUBLE_BIT_ECC)
        } else if (self.exception & PGRAPH_EX_NON_GPC_HWW_MASK) != 0
            || self.unit_error
            || (self.warp_esr & 0x0000_ffff) != 0
            || self.sm_global_esr_fatal != 0
        {
            Some(crate::gpu::rc_recovery::xid::GR_EXCEPTION)
        } else {
            None
        }
    }

    /// The warp ESR for a request to stop the channel: an MMU_NACK only if there is no other error,
    /// because the recovery of the MMU fault answers such a request. 0 is an error without a warp
    /// ESR, as after a shader `trap`.
    pub const fn requested_warp_esr(&self) -> u32 {
        let other = (self.exception & PGRAPH_EX_NON_GPC_HWW_MASK) != 0
            || self.unit_error
            || self.sm_global_esr_fatal != 0
            || self.sm_ecc_uncorrected != 0;
        if self.mmu_nack_chip && is_mmu_nack(self.warp_esr) && other {
            0
        } else {
            self.warp_esr
        }
    }

    /// Adds an error of a unit in a GPC, with the place that `gpc_detail` describes.
    fn add_unit_error(&mut self, detail: u32) {
        self.unit_error = true;
        merge_gpc_detail_fields(
            &mut self.gpc_detail,
            &mut self.gpc_detail_valid,
            &mut self.gpc_detail_fatal,
            detail,
            true,
        );
    }

    /// Adds an uncorrectable ECC error of an SM. It decides the Xid, so the first one replaces the
    /// detail of any other error.
    fn add_ecc_error(&mut self, units: u32, detail: u32) {
        if self.sm_ecc_uncorrected == 0 {
            self.gpc_detail_fatal = false;
        }
        self.sm_ecc_uncorrected |= units;
        merge_gpc_detail_fields(
            &mut self.gpc_detail,
            &mut self.gpc_detail_valid,
            &mut self.gpc_detail_fatal,
            detail,
            true,
        );
    }

    /// Decodes the 4 KiB-aligned faulting channel instance-block address from
    /// `NV_PGRAPH_PRI_FECS_CURRENT_CTX` (`bit 31 = VALID`, `bits 27:0 = inst_ptr >> 12`).
    /// A PRI fault word has bit 31 set, but names no context.
    pub const fn faulting_inst_ptr(self) -> Option<u64> {
        if is_pri_fault_word(self.current_ctx) || (self.current_ctx & 0x8000_0000) == 0 {
            return None;
        }
        let ptr = self.current_ctx & 0x0fff_ffff;
        if ptr == 0 {
            None
        } else {
            Some((ptr as u64) << 12)
        }
    }
}

/// How often the exception registers are read while one of them can't be.
pub const SWEEP_ATTEMPTS: u32 = 4;

/// The word of a register, or `Err` if it is unread: a failed read, all ones or a PRI fault word. An
/// SM can answer with a fault word after an MMU fault (`0xbadf1300`), and so does a unit that the
/// chip does not have. None of the three says that there is no error.
fn read_word(io: &mut impl RegisterIo, reg: u32) -> Result<u32, NvStatus> {
    let word = io.read32(reg)?;
    if is_pri_fault_word(word) {
        Err(NvStatus(0x0000_0065))
    } else {
        Ok(word)
    }
}

/// [`read_word`] of a chip id. One that names no chip with these registers (Maxwell, Pascal, Volta),
/// as 0, is unread too: the SM registers of an unknown chip are not read or written.
fn read_chip(io: &mut impl RegisterIo, reg: u32) -> Result<u32, NvStatus> {
    let mut word = read_word(io, reg)?;
    if reg == PMC_BOOT_42 {
        // Only the architecture and implementation are as in `PMC_BOOT_0`: bit 8 is a revision here.
        word &= 0x1ff0_0000;
    }
    match crate::gpu::chip_arch::BootId::decode(word, 0).boot0_arch {
        0x110 | 0x120 | 0x130 | 0x140 => Ok(word),
        _ => Err(NvStatus(0x0000_0065)),
    }
}

/// The unit of an error register: its bit of `PGRAPH_EXCEPTION`, or its place in a GPC as in
/// [`PgraphExceptionSummary::gpc_detail`].
enum HwwUnit {
    Exception(u32),
    Gpc(u32),
}

/// Sets the reset bit of the error register of one unit. An error that it shows is added to `out`
/// before that, also if the word that names the unit could not be read: no error is cleared
/// without a record. An error is each bit that the start-up value `start` does not have.
///
/// Stock divergence SD-5265b: an unread register is not written back. It gets `start` if `restart`
/// says so: in any attempt if a word that was read names the unit, whose error is in `out` then, and
/// without that word in the last attempt if the unit is known to exist.
fn reset_hww(
    io: &mut impl RegisterIo,
    out: &mut PgraphExceptionSummary,
    unit: HwwUnit,
    (reg, start): (u32, u32),
    restart: bool,
) -> Result<(), NvStatus> {
    let value = match read_word(io, reg) {
        Ok(value) => value,
        Err(_) if restart => start,
        Err(_) => return Ok(()),
    };
    if value & !(start | HWW_ENABLE) != 0 {
        match unit {
            HwwUnit::Exception(bit) => out.exception |= bit,
            HwwUnit::Gpc(detail) => out.add_unit_error(detail),
        }
    }
    io.write32(reg, value | PGRAPH_HWW_RESET_BIT30)
}

/// What a sweep could not read.
struct Lost {
    /// Of the first one: the register and the status.
    reg: u32,
    status: NvStatus,
    /// The GPCs and the TPCs (bit `gpc * 8 + tpc`) without their exception word.
    gpcs: u32,
    tpcs: u64,
    /// The TPCs without each of their SM registers.
    sm: [u64; GV100_SM_REGS.len()],
}

impl Lost {
    fn note(&mut self, reg: u32, status: NvStatus) {
        if self.reg == 0 {
            self.reg = reg;
            self.status = status;
        }
    }

    /// Reads `regs[index]` of the TPC at `base`, which has the bit `tpc`: 0 if it is unread.
    fn sm_word(
        &mut self,
        io: &mut impl RegisterIo,
        regs: &[(u32, u32)],
        index: usize,
        (base, tpc): (u32, u64),
    ) -> u32 {
        let Some(&(offset, _)) = regs.get(index) else {
            return 0;
        };
        read_word(io, base + offset).unwrap_or_else(|status| {
            if let Some(tpcs) = self.sm.get_mut(index) {
                *tpcs |= tpc;
            }
            self.note(base + offset, status);
            0
        })
    }
}

/// Clears `regs[range]` of all TPCs. Without `all`, a register that some TPC could not read is left
/// there, and only the TPCs in `read` get the write.
fn clear_sm_regs(
    io: &mut impl RegisterIo,
    regs: &[(u32, u32)],
    range: core::ops::Range<usize>,
    lost: &Lost,
    read: u64,
    all: bool,
) -> Result<(), NvStatus> {
    for index in range {
        let (Some(&(offset, value)), Some(&unread)) = (regs.get(index), lost.sm.get(index)) else {
            continue;
        };
        if all || unread == 0 {
            io.write32(BCAST_TPC_BASE + offset, value)?;
            continue;
        }
        let mut tpcs = read & !unread;
        while tpcs != 0 {
            let place = tpcs.trailing_zeros();
            tpcs &= tpcs - 1;
            io.write32(tpc_base(place / 8, place % 8) + offset, value)?;
        }
    }
    Ok(())
}

const fn tpc_base(gpc: u32, tpc: u32) -> u32 {
    0x0050_4000 + gpc * 0x8000 + tpc * 0x800
}

/// The TPCs of a GP100 whose ECC status words the cleanup has to visit (bit `gpc * 8 + tpc`).
#[derive(Default)]
struct Gp100SmEcc {
    /// A word of this TPC has an error or cannot be read.
    tpcs: u64,
    /// The TPCs with an error in each word of [`GP100_SM_ECC_STATUS`].
    seen: [u64; 2],
}

impl Gp100SmEcc {
    /// Returns the units with a double-bit error in the TPC at `base`, which has the bit `tpc`.
    /// Writes nothing.
    fn capture(
        &mut self,
        io: &mut impl RegisterIo,
        lost: &mut Lost,
        (base, tpc): (u32, u64),
    ) -> u32 {
        let mut uncorrected = 0;
        for ((off, double_bit, unit), seen) in GP100_SM_ECC_STATUS.into_iter().zip(&mut self.seen) {
            match read_word(io, base + off) {
                Ok(0) => continue,
                Ok(status) => {
                    *seen |= tpc;
                    if status & double_bit != 0 {
                        uncorrected |= unit;
                    }
                }
                Err(status) => lost.note(base + off, status),
            }
            self.tpcs |= tpc;
        }
        uncorrected
    }

    /// Writes each word back, which is how nvgpu clears it on GP10B
    /// (`gr_gp10b_handle_sm_exception`). The error counters of the TPC stay as they are.
    ///
    /// Fails when a word that [`Self::capture`] saw with an error cannot be cleared. A word that
    /// could not be read there either is no failure: after four failures the interrupt thread turns
    /// all stall interrupts off. No later sweep clears such a word unread, because only its own bits
    /// are known to clear it. If it keeps the exception up, the storm breaker turns only the
    /// interrupts of PGRAPH off.
    fn clear(
        mut self,
        io: &mut impl RegisterIo,
        out: &mut PgraphExceptionSummary,
    ) -> Result<(), NvStatus> {
        while self.tpcs != 0 {
            let place = self.tpcs.trailing_zeros();
            let bit = 1u64 << place;
            self.tpcs &= !bit;
            let (gpc, tpc) = (place / 8, place % 8);
            let base = tpc_base(gpc, tpc);
            for ((off, double_bit, unit), seen) in GP100_SM_ECC_STATUS.into_iter().zip(self.seen) {
                let status = match read_word(io, base + off) {
                    Ok(0) => continue,
                    Ok(status) => status,
                    Err(err) if seen & bit != 0 => return Err(err),
                    Err(_) => continue,
                };
                // Before the write takes the error out of the register: a later access can fail.
                if status & double_bit != 0 {
                    out.add_ecc_error(unit, (gpc << 28) | (tpc << 24));
                }
                // NVIDIA's driver writes bit 30 to both words at every graphics start of a GP100.
                io.write32(base + off, status | PGRAPH_HWW_RESET_BIT30)?;
            }
        }
        Ok(())
    }
}

/// Phase-distinguished error returned by [`clear_pgraph_exceptions_capturing`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PgraphClearPhaseError {
    /// A register could not be read (`retry`). It was not cleared. Everything in `out` was.
    CaptureFailed(NvStatus),
    /// An ESR clear/reset register operation failed. `out` has what was found.
    CleanupFailed(NvStatus),
}

impl PgraphClearPhaseError {
    #[inline]
    pub const fn status(self) -> NvStatus {
        match self {
            Self::CaptureFailed(s) | Self::CleanupFailed(s) => s,
        }
    }
}

/// `owner`: the instance block of the context, and the stamp from before it was read.
fn keep_sm_error(io: &mut impl RegisterIo, owner: Option<(u64, u64)>, tpc: u32, sm: Option<u32>) {
    if let Some((instance, stamp)) = owner
        && let Some((sm, words)) = super::sm_errors::read(io, tpc, sm)
    {
        io.sm_error(instance, &super::sm_errors::SmError::new(stamp, sm, words));
    }
}

/// One attempt to sweep the PGRAPH exception registers. `out` gets the errors and the context that
/// this attempt read, before the first register is cleared, so the caller has them also if a later
/// write fails.
///
/// `retry` gets the instance block of the context that this attempt read: `Some(None)` if no context
/// is loaded, `None` if that could not be read. If it says yes, a register
/// that can't be read is left as it is, and the attempt fails. All that is in `out` is cleared, so the
/// next attempt finds only what is still there, for the context of its own time. An SM of a GV100 whose
/// read warp or global ESR can be just an MMU_NACK, with the other one unread, is not in `out` and
/// keeps both. Without the context or the chip it reads and clears no error at all.
///
/// Without a retry everything is cleared. When `force_all` is true, sticky ESRs are swept
/// unconditionally after the registers are read.
#[inline(never)]
pub fn clear_pgraph_exceptions_capturing(
    io: &mut impl RegisterIo,
    force_all: bool,
    retry: &dyn Fn(Option<Option<u64>>) -> bool,
    out: &mut PgraphExceptionSummary,
) -> Result<(), PgraphClearPhaseError> {
    *out = PgraphExceptionSummary::default();
    let mut lost = Lost {
        reg: 0,
        status: NvStatus(0),
        gpcs: 0,
        tpcs: 0,
        sm: [0; GV100_SM_REGS.len()],
    };
    let ex = read_word(io, PGRAPH_EXCEPTION).map_err(|status| lost.note(PGRAPH_EXCEPTION, status));
    // Before the context is read: see `SmErrors::stamp`.
    let stamp = io.sm_error_stamp();
    // Without the word, any unit can have an error.
    let raised = ex.unwrap_or(u32::MAX);
    let context = if raised == 0 {
        Ok(0)
    } else {
        read_word(io, FECS_CURRENT_CTX).map_err(|status| lost.note(FECS_CURRENT_CTX, status))
    };
    let boot0 = if ((raised | if force_all { u32::MAX } else { 0 }) & PGRAPH_EX_GPC) == 0 {
        Ok(0)
    } else {
        read_chip(io, PMC_BOOT_0)
            .or_else(|_| read_chip(io, PMC_BOOT_42))
            // Not `PMC_BOOT_0`: its address, 0, means that no register is unread.
            .map_err(|status| lost.note(PMC_BOOT_42, status))
    };
    out.current_ctx = context.unwrap_or(0);
    let retry = retry(context.ok().map(|_| out.faulting_inst_ptr()));
    if retry && (context.is_err() || boot0.is_err()) {
        out.unread = lost.reg;
        return Err(PgraphClearPhaseError::CaptureFailed(lost.status));
    }
    out.exception = ex.unwrap_or(0);
    let chip_known = boot0.is_ok();
    let boot = crate::gpu::chip_arch::BootId::decode(boot0.unwrap_or(0), 0);
    // The SM error registers of a GP10x, which a GP100 and Maxwell have too.
    let gp10x = matches!(boot.boot0_arch, 0x110 | 0x120 | 0x130);
    let gp100 = boot.boot0_arch == 0x130 && boot.boot0_impl == 0;
    let mut gp100_ecc = Gp100SmEcc::default();
    let sm_regs: &[(u32, u32)] = if gp10x {
        &GP10X_SM_REGS
    } else {
        &GV100_SM_REGS
    };
    let volta = boot.boot0_arch == 0x140;
    out.mmu_nack_chip = volta;
    // The context whose SM errors are kept for its debugger. On GP100 and Maxwell no control for a
    // debugger reads them yet.
    let sm_owner = if boot.is_gp10x() || volta {
        out.faulting_inst_ptr().map(|instance| (instance, stamp))
    } else {
        None
    };

    // The units with an error: of each GPC, and the TPCs (bit `gpc * 8 + tpc`) with one of PE and MPC.
    let mut units = [0u32; 6];
    let (mut pe, mut mpc) = (0u64, 0u64);
    // The TPCs whose SM registers were looked at.
    let mut read = 0u64;
    if (raised & PGRAPH_EX_GPC) != 0 {
        // No GPC is named without this word: read each of them. The chip can have fewer.
        let gpc_mask =
            read_word(io, PGRAPH_EXCEPTION1).map_err(|status| lost.note(PGRAPH_EXCEPTION1, status));
        let mut rem = gpc_mask.unwrap_or(0x3f) & 0x3f;
        while rem != 0 {
            let gpc = rem.trailing_zeros();
            rem &= !(1u32 << gpc);
            let gpc_reg = 0x0050_0000 + gpc * 0x8000 + GPC_EXCEPTION;
            // Without this word the units of the GPC are not known, but the TPCs are read all the
            // same. Stock divergence SD-5265b: stock takes each bit of the word for an error.
            let gpc_word = read_word(io, gpc_reg);
            if let Err(status) = gpc_word {
                lost.gpcs |= 1 << gpc;
                lost.note(gpc_reg, status);
            }
            // Stock looks at the units of the GPC before its TPCs.
            if let Ok(gpc_ex) = gpc_word
                && (gpc_ex & GPC_EX_UNITS) != 0
            {
                if let Some(units) = units.get_mut(gpc as usize) {
                    *units = gpc_ex & GPC_EX_UNITS;
                }
                out.add_unit_error((gpc << 28) | 0x0f00_0000 | (gpc_ex & GPC_EX_UNITS));
            }
            // The TPCs that the GPC names, as `_nv032471rm`.
            let tpcs = gpc_word.map_or(0x7f, |gpc_ex| gpc_ex >> 16);
            for tpc in (0..7u32).filter(|tpc| (tpcs >> tpc) & 1 != 0) {
                let base = tpc_base(gpc, tpc);
                let place = 1u64 << (gpc * 8 + tpc);
                let tpc_word = read_word(io, base + 0x508);
                if let Err(status) = tpc_word {
                    lost.tpcs |= place;
                    lost.note(base + 0x508, status);
                }
                let tpc_ex = tpc_word.unwrap_or(0);
                // Without the chip the MPC ESR is not written, so its error is left like that of an SM:
                // each pass would report it again, for the context of its own time.
                let units = if chip_known {
                    TPC_EX_UNITS
                } else {
                    TPC_EX_UNITS & !TPC_EX_MPC
                };
                let unit = (tpc_ex & units) != 0;
                // The SM registers count only if the TPC names its SM, or if its word is unread. Without
                // the chip they are not read: each has others.
                let named = chip_known && (tpc_ex & TPC_EX_SM) != 0;
                let sm = named || (chip_known && tpc_word.is_err());
                if sm {
                    read |= place;
                } else if tpc_word.is_err() {
                    for tpcs in &mut lost.sm {
                        *tpcs |= place;
                    }
                }
                let at = (base, place);
                if unit || (tpc_ex != 0 && !sm) {
                    out.unit_error |= unit;
                    if (tpc_ex & TPC_EX_PE) != 0 {
                        pe |= place;
                    }
                    if (tpc_ex & TPC_EX_MPC) != 0 {
                        mpc |= place;
                    }
                    merge_gpc_detail_fields(
                        &mut out.gpc_detail,
                        &mut out.gpc_detail_valid,
                        &mut out.gpc_detail_fatal,
                        (gpc << 28) | (tpc << 24),
                        unit,
                    );
                }
                if sm && gp10x {
                    // An unread register is noted; the other one still counts.
                    let warp = lost.sm_word(io, sm_regs, 0, at);
                    let global = lost.sm_word(io, sm_regs, 1, at);
                    let detail = ((gpc & 0xf) << 28) | ((tpc & 0xf) << 24);
                    let fatal_here =
                        (warp & 0xffff) != 0 || (global & SM_HWW_GLOBAL_ESR_FATAL_MASK) != 0;
                    if fatal_here {
                        keep_sm_error(io, sm_owner, base, None);
                    }
                    if gp100 {
                        let mut uncorr = gp100_ecc.capture(io, &mut lost, at);
                        if (global & GP100_SM_HWW_GLOBAL_ESR_ECC_DED) != 0 {
                            uncorr |= SM_ECC_UNIT_TPC_SUMMARY;
                        }
                        if uncorr != 0 {
                            out.add_ecc_error(uncorr, detail);
                        }
                    }
                    if named || fatal_here {
                        merge_gpc_detail_fields(
                            &mut out.gpc_detail,
                            &mut out.gpc_detail_valid,
                            &mut out.gpc_detail_fatal,
                            detail,
                            fatal_here,
                        );
                    }
                    // The first non-zero warp ESR, also when an earlier TPC's fatal global
                    // ESR named the detail.
                    if (warp & 0xffff) != 0 && out.warp_esr == 0 {
                        out.warp_esr = warp;
                    }
                    out.sm_global_esr |= global;
                    out.sm_global_esr_fatal |= global & SM_HWW_GLOBAL_ESR_FATAL_MASK;
                } else if sm {
                    // An unread register is noted; the others still count.
                    let mut word = |index| lost.sm_word(io, sm_regs, index, at);
                    let lrf_st = word(0);
                    let l1_data_st = word(1);
                    let l1_tag_st = word(2);
                    let cbu_st = word(3);
                    let sm0_warp = word(4);
                    let sm1_warp = word(5);
                    let sm0_global = word(6);
                    let sm1_global = word(7);
                    let g_esr = word(8);
                    let detail = ((gpc & 0xf) << 28)
                        | ((tpc & 0xf) << 24)
                        | ((g_esr & 0xff) << 16)
                        | (lrf_st & 0xffff);
                    if named {
                        merge_gpc_detail_fields(
                            &mut out.gpc_detail,
                            &mut out.gpc_detail_valid,
                            &mut out.gpc_detail_fatal,
                            detail,
                            false,
                        );
                    }
                    let mut uncorr = 0u32;
                    if (lrf_st & SM_LRF_ECC_UNCORRECTED_MASK) != 0 {
                        uncorr |= SM_ECC_UNIT_LRF;
                    }
                    if (l1_data_st & SM_L1_DATA_ECC_UNCORRECTED_MASK) != 0 {
                        uncorr |= SM_ECC_UNIT_L1_DATA;
                    }
                    if (l1_tag_st & SM_L1_TAG_ECC_UNCORRECTED_MASK) != 0 {
                        uncorr |= SM_ECC_UNIT_L1_TAG;
                    }
                    if (cbu_st & SM_CBU_ECC_UNCORRECTED_MASK) != 0 {
                        uncorr |= SM_ECC_UNIT_CBU;
                    }
                    if (g_esr & TPC_SM_ECC_UNCORRECTED_BIT) != 0 {
                        uncorr |= SM_ECC_UNIT_TPC_SUMMARY;
                    }
                    if uncorr != 0 {
                        out.add_ecc_error(uncorr, detail);
                    }
                    // In an attempt that is tried again, an SM is held if the word that was read can
                    // be just the answer to an MMU_NACK and the other word of the pair is unread:
                    // nothing of the pair is reported and neither word is cleared.
                    let mut held = |sm: usize, warp: u32, global: u32| {
                        let pair = [SM_ECC_REGS + sm, SM_ECC_REGS + 2 + sm];
                        let [warp_unread, global_unread] = pair
                            .map(|index| lost.sm.get(index).is_some_and(|tpcs| tpcs & place != 0));
                        let fatal = global & SM_HWW_GLOBAL_ESR_FATAL_MASK;
                        let held = retry
                            && ((is_mmu_nack(warp) && global_unread)
                                || (warp_unread && fatal == SM_GLOBAL_ESR_MULTIPLE_WARP_ERRORS));
                        if !held {
                            return (warp, global);
                        }
                        for index in pair {
                            if let Some(tpcs) = lost.sm.get_mut(index) {
                                *tpcs |= place;
                            }
                        }
                        (0, 0)
                    };
                    let (w0, sm0_global) = held(0, sm0_warp & 0x0000_ffff, sm0_global);
                    let (w1, sm1_global) = held(1, sm1_warp & 0x0000_ffff, sm1_global);
                    let w = first_warp_error(volta, w0, w1);
                    if w != 0 {
                        out.warp_esr = first_warp_error(volta, out.warp_esr, w);
                        merge_gpc_detail_fields(
                            &mut out.gpc_detail,
                            &mut out.gpc_detail_valid,
                            &mut out.gpc_detail_fatal,
                            detail,
                            // Another error takes the place of an MMU_NACK.
                            !is_mmu_nack(w),
                        );
                    }
                    out.sm_global_esr |= sm0_global | sm1_global | g_esr;
                    let g_fatal = fatal_global_bits(volta, w0, sm0_global)
                        | fatal_global_bits(volta, w1, sm1_global);
                    for (sm, warp, global) in [(0, w0, sm0_global), (1, w1, sm1_global)] {
                        if warp != 0 || global & SM_HWW_GLOBAL_ESR_FATAL_MASK != 0 {
                            keep_sm_error(io, sm_owner, base, Some(sm));
                        }
                    }
                    if g_fatal != 0 {
                        merge_gpc_detail_fields(
                            &mut out.gpc_detail,
                            &mut out.gpc_detail_valid,
                            &mut out.gpc_detail_fatal,
                            detail,
                            true,
                        );
                        out.sm_global_esr_fatal |= g_fatal;
                    }
                }
            }
        }
    }

    out.unread = lost.reg;
    // False: what was not read stays, for the next attempt.
    let all = !retry || lost.reg == 0;
    // Then a failed cleanup write must not hide that: the caller keeps the unread error.
    let failed = |status| match all {
        true => PgraphClearPhaseError::CleanupFailed(status),
        false => PgraphClearPhaseError::CaptureFailed(lost.status),
    };
    // Without the word only the GPCs are known, from the scan, until everything has to go.
    let eff = match ex {
        _ if force_all && all => u32::MAX,
        Ok(ex) => ex,
        Err(()) if all => u32::MAX,
        Err(()) => PGRAPH_EX_GPC,
    };

    // Non-GPC PGRAPH HWW ESRs (`_nv032271rm` + `_nv032267rm`, bit 30 = RESET), with the values that
    // `gr_load_sequence` starts them with. It does not write the last one. One that can't be read gets
    // this value, in any attempt if `PGRAPH_EXCEPTION` names its unit, else only in the last one.
    const UNIT_ESRS: [(u32, u32, u32); 8] = [
        (PGRAPH_EX_FE, 0x0040_4000, HWW_ENABLE),
        (PGRAPH_EX_MEMFMT, 0x0040_4600, HWW_ENABLE),
        (PGRAPH_EX_PD, 0x0040_6018, HWW_ENABLE),
        (PGRAPH_EX_SCC, 0x0040_8030, HWW_ENABLE),
        (PGRAPH_EX_DS, 0x0040_5840, HWW_ENABLE),
        (PGRAPH_EX_MME, 0x0040_4490, HWW_ENABLE),
        (PGRAPH_EX_SKED, 0x0040_7020, PGRAPH_HWW_RESET_BIT30),
        (PGRAPH_EX_FE_DEBUG, 0x0040_a790, PGRAPH_HWW_RESET_BIT30),
    ];
    for (bit, reg, value) in UNIT_ESRS {
        if (eff & bit) != 0 {
            // The word decides if it was read: what the register of a unit without an error holds is
            // not known.
            let named = ex.unwrap_or(bit) & bit;
            reset_hww(io, out, HwwUnit::Exception(named), (reg, value), named != 0)
                .map_err(failed)?;
        }
    }

    // FECS Falcon ECC status (`_nv032018rm`, bit 31 = RESET). Its errors are not reported, so an
    // unread one is cleared too.
    if force_all || read_word(io, FECS_ECC_STATUS) != Ok(0) {
        io.write32(FECS_ECC_STATUS, PGRAPH_ECC_RESET_BIT31)
            .map_err(failed)?;
    }

    if (eff & PGRAPH_EX_GPC) != 0 {
        // The start-up value of the MPC ESR of a TPC, which is not the same on each chip: without the
        // chip id it is not written.
        let mpc_start = chip_known.then_some(if volta { 0x403f_0000 } else { HWW_ENABLE });
        // Before the broadcast writes: the ESR of each unit that raised an error. Those writes do not
        // reach the ESRs of a PES (`PPC + 0x38`, up to three in a GPC, `_nv032513rm`) and of a PE
        // (`TPC + 0x84`), and an unread word can prevent them. With `all` also the ESRs of each
        // unit behind an unread word.
        for (gpc, raised) in (0u32..).zip(units) {
            let base = 0x0050_0000 + gpc * 0x8000;
            let tpcs_of = |places: u64| (places >> (gpc * 8)) as u32 & 0x7f;
            let (pe, mpc) = (tpcs_of(pe), tpcs_of(mpc));
            let unread = all && (lost.gpcs >> gpc) & 1 != 0;
            let unread_tpcs = if all { tpcs_of(lost.tpcs) } else { 0 };
            if raised == 0 && !unread && (pe | mpc | unread_tpcs) == 0 {
                continue;
            }
            // The TPCs of each PPC: 0 if the GPC does not have it or if that is not known.
            let mut ppcs = [0, 4, 8].map(|ppc| read_word(io, base + 0xc30 + ppc).unwrap_or(0));
            for (bit, unit) in GPC_UNIT_ESRS {
                if unread || (raised & bit) != 0 {
                    let place = HwwUnit::Gpc((gpc << 28) | 0x0f00_0000 | bit);
                    let restart = (raised & bit) != 0;
                    reset_hww(io, out, place, (base + unit, HWW_ENABLE), restart)
                        .map_err(failed)?;
                }
            }
            let has = ppcs.iter().fold(0, |has, tpcs| has | tpcs);
            if unread || (raised & GPC_EX_PES) != 0 {
                // An error of a PES means that the first PPC is there.
                ppcs[0] |= u32::from(!unread);
                for (ppc, tpcs) in (0u32..).zip(ppcs) {
                    let place = HwwUnit::Gpc((gpc << 28) | 0x0f00_0000 | GPC_EX_PES);
                    let esr = (base + 0x3038 + ppc * 0x200, HWW_ENABLE);
                    reset_hww(io, out, place, esr, tpcs != 0).map_err(failed)?;
                }
            }
            for tpc in (0..7).filter(|tpc| ((pe | mpc | unread_tpcs) >> tpc) & 1 != 0) {
                let bit = 1 << tpc;
                let place = || HwwUnit::Gpc((gpc << 28) | (tpc << 24));
                let base = tpc_base(gpc, tpc);
                if (pe | unread_tpcs) & bit != 0 {
                    let exists = (pe | has) & bit != 0;
                    reset_hww(io, out, place(), (base + 0x84, HWW_ENABLE), exists)
                        .map_err(failed)?;
                }
                if let Some(start) = mpc_start
                    && (mpc | unread_tpcs) & bit != 0
                {
                    reset_hww(io, out, place(), (base + 0x430, start), mpc & bit != 0)
                        .map_err(failed)?;
                }
            }
        }

        // Broadcast TPC SM ECC status registers (LRF, L1_DATA, L1_TAG, CBU). Maxwell and
        // Pascal have other SM registers at these offsets, so without the chip id no SM register is
        // written: its errors stay for the next interrupt (stock divergence SD-5265b).
        if chip_known && !gp10x {
            clear_sm_regs(io, sm_regs, 0..SM_ECC_REGS, &lost, read, all).map_err(failed)?;
        }
        // A GP100's ECC errors, before its global ESR: a status word left as it is could raise the
        // exception again until the storm breaker turns the PGRAPH interrupts off.
        gp100_ecc.clear(io, out).map_err(failed)?;
        // Broadcast GPC ECC status registers (GCC L1.5, GPCMMU L1TLB, GPCCS).
        for reg in BCAST_GPC_ECC_BIT30_REGS {
            io.write32(reg, PGRAPH_HWW_RESET_BIT30).map_err(failed)?;
        }
        io.write32(BCAST_GPCCS_ECC_STATUS, PGRAPH_ECC_RESET_BIT31)
            .map_err(failed)?;

        // Broadcast TPC (`0x419800`): SM0/SM1 HWW warp & global ESRs + TPC SM global ESR
        // (`_nv032293rm`) and TPC MPC HWW ESR (`+0x430`), which gets the value of the start-up.
        // It is `_nv032403rm` on GV100, and before Volta the one of `gp100_gr_init` and `gp106_gr_init`.
        let hww = if gp10x { 0 } else { SM_ECC_REGS };
        if chip_known {
            clear_sm_regs(io, sm_regs, hww..sm_regs.len(), &lost, read, all).map_err(failed)?;
        }
        if let Some(start) = mpc_start
            && (all || lost.tpcs == 0)
        {
            io.write32(0x0041_9c30, start).map_err(failed)?;
        }

        // Broadcast GPC HWW ESRs (`_nv032269rm` / `gr_load_sequence::unit_enables`), with the value
        // of the start-up. The words of the GPCs, or the loop above, named their errors.
        if all || lost.gpcs == 0 {
            for reg in [0x0041_8900u32, 0x0041_8824, 0x0041_9028, 0x0041_8420] {
                io.write32(reg, HWW_ENABLE).map_err(failed)?;
            }
        }
    }

    if (eff & PGRAPH_EX_BE) != 0 {
        // Broadcast BE/ROP HWW ESRs (`gr_load_sequence::ltc_enables` / `_nv032247rm`).
        io.write32(0x0040_8944, PGRAPH_HWW_RESET_BIT30)
            .map_err(failed)?;
        io.write32(0x0040_8870, PGRAPH_HWW_RESET_BIT30)
            .map_err(failed)?;
    }

    if all {
        Ok(())
    } else {
        Err(PgraphClearPhaseError::CaptureFailed(lost.status))
    }
}

/// Clears GV100 PGRAPH HWW and SM/GPC/FECS ECC exception status registers matching
/// stock 580.196.07 (`_nv032271rm`, `_nv032269rm`, `_nv032267rm`, `_nv032293rm`,
/// `_nv032405rm`, `_nv032041rm`/`_nv032035rm`/`_nv032038rm`/`_nv032024rm`,
/// `_nv032487rm`/`_nv032504rm`/`_nv032497rm`, `_nv032018rm`) so level-triggered
/// `NV_PGRAPH_INTR` bit 21 (`0x0020_0000`) deasserts cleanly.
///
/// When `force_all` is `true` (RC fault recovery), clears all FE/MEMFMT/SKED/GPC/TPC
/// exception status registers unconditionally even if `NV_PGRAPH_EXCEPTION` reads 0.
#[inline(never)]
pub fn clear_pgraph_exceptions(
    io: &mut impl RegisterIo,
    force_all: bool,
) -> Result<PgraphExceptionSummary, NvStatus> {
    let mut summary = PgraphExceptionSummary::default();
    clear_pgraph_exceptions_capturing(io, force_all, &|_| false, &mut summary)
        .map_err(PgraphClearPhaseError::status)?;
    Ok(summary)
}

/// Up to [`SWEEP_ATTEMPTS`] attempts of [`clear_pgraph_exceptions_capturing`], with a `wait` between
/// them, while a register can't be read. Each attempt gives its fatal error to `sink`, and does not
/// start if that has no room. `served_later` gets the context of the last attempt, as `retry` of
/// [`clear_pgraph_exceptions_capturing`] does: the caller leaves what that one can't read to the
/// interrupt, so it can fail too. `unread` gets the first register that the last sweep could not
/// read, or 0.
pub fn sweep_pgraph_exceptions(
    io: &mut impl RegisterIo,
    force_all: bool,
    served_later: &dyn Fn(Option<Option<u64>>) -> bool,
    sink: &mut impl FatalFaultSink,
    unread: &mut u32,
    mut wait: impl FnMut(),
) -> Result<(), PgraphClearPhaseError> {
    let mut attempt = 1;
    loop {
        if !sink.can_accept() {
            // NV_ERR_BUSY_RETRY
            return Err(PgraphClearPhaseError::CaptureFailed(NvStatus(3)));
        }
        let retry = |context| attempt < SWEEP_ATTEMPTS || served_later(context);
        let mut found = PgraphExceptionSummary::default();
        let result = clear_pgraph_exceptions_capturing(io, force_all, &retry, &mut found);
        *unread = found.unread;
        if let Some(xid) = found.fatal_xid_code() {
            sink.record(found, xid);
        }
        if attempt == SWEEP_ATTEMPTS
            || !matches!(result, Err(PgraphClearPhaseError::CaptureFailed(_)))
        {
            return result;
        }
        attempt += 1;
        wait();
    }
}

/// Sink receiving fatal PGRAPH, PFIFO, and HUB MMU faults cleared during an IRQ service pass.
/// Callers check [`Self::can_accept`] BEFORE clearing hardware interrupt/valid latches so a
/// full collector leaves the fault pending in hardware for the immediate next IRQ pass rather
/// than dropping a cleared fault.
pub trait FatalFaultSink {
    fn can_accept(&mut self) -> bool;
    fn record(&mut self, summary: PgraphExceptionSummary, xid_code: u32);
    fn record_mmu_fault(&mut self, _fault: NonReplayableMmuFault, _xid_code: u32) {}
}

impl FatalFaultSink for () {
    fn can_accept(&mut self) -> bool {
        true
    }
    fn record(&mut self, _summary: PgraphExceptionSummary, _xid_code: u32) {}
}

pub const PFIFO_INTR_BIND_ERROR: u32 = 0x0000_252c;
pub const PFIFO_INTR_SCHED_ERROR: u32 = 0x0000_254c;
pub const PFIFO_INTR_CHSW_ERROR: u32 = 0x0000_256c;
/// `NV_PFIFO_INTR_LB_ERROR` (`0x258c`, GV100 `dev_fifo.h`).
pub const PFIFO_INTR_LB_ERROR: u32 = 0x0000_258c;
pub const PFIFO_INTR_FB_FLUSH_TIMEOUT: u32 = PFIFO_INTR_LB_ERROR;
/// `NV_PFIFO_INTR_PBDMA_ID` (`0x25a0`, `_nv028215rm`): bit `i` = PBDMA `i` pending (`0..14`).
pub const PFIFO_INTR_PBDMA_ID: u32 = 0x0000_25a0;
/// `NV_PFIFO_INTR_0_PBDMA_INTR` (bit 29, level-triggered from `NV_PPBDMA_INTR_0/1`).
pub const PFIFO_INTR_0_PBDMA_INTR: u32 = 0x2000_0000;
/// `NV_PFIFO_INTR_0_RUNLIST_EVENT` (bit 30, level-triggered from `NV_PFIFO_INTR_RUNLIST`).
pub const PFIFO_INTR_0_RUNLIST_EVENT: u32 = 0x4000_0000;
/// `NV_PFIFO_INTR_0_CHANNEL_INTR`: a channel ran its non-stall interrupt method (`0x20`).
pub const PFIFO_INTR_0_CHANNEL_INTR: u32 = 0x8000_0000;
/// `NV_PPBDMA_INTR_0(0)` (`0x040108`, stride `0x2000`, `_nv027911rm` / `_nv028348rm`).
pub const PPBDMA_INTR_0_BASE: u32 = 0x0004_0108;
/// `NV_PPBDMA_INTR_0_PBCRC` (bit 19): pushbuffer CRC mismatch -> stock Xid 80 (`580.178.04`).
pub const PPBDMA_INTR_0_PBCRC: u32 = 0x0008_0000;
/// Stock `580.178.04` GM107/Pascal `NV_PPBDMA_INTR_0` bits reported as Xid 32 (`#1611` REA).
pub const PPBDMA_INTR_0_GM107_XID32_MASK: u32 = 0x4e67_e000;
/// `NV_PPBDMA_INTR_0_DEVICE` (bit 23): SW-class method dispatch (non-fatal; handled as SW method).
pub const PPBDMA_INTR_0_DEVICE: u32 = 0x0080_0000;
/// `NV_PPBDMA_INTR_0_CLEAR_FAULTED_ERROR` (bit 20, GV100). On Pascal the bit is `XBARCONNECT`.
const PPBDMA_INTR_0_CLEAR_FAULTED_ERROR: u32 = 0x0010_0000;
/// `NV_PPBDMA_INTR_0_METHOD` (bit 21) and `NV_PPBDMA_INTR_0_SEMAPHORE` (bit 25): the host cannot
/// execute the method in slot 0.
const PPBDMA_INTR_0_METHOD_OR_SEMAPHORE: u32 = 0x0220_0000;
/// `NV_PPBDMA_METHOD0(0)` (`0x0400c0`, stride `0x2000`). `NV_PPBDMA_DATA0` follows it.
const PPBDMA_METHOD0_BASE: u32 = 0x0004_00c0;
/// Number of `NV_PPBDMA_METHOD<slot>` / `DATA<slot>` pairs (`0..4`).
pub const PPBDMA_METHOD_SLOTS: u32 = 4;
/// Byte stride between adjacent `NV_PPBDMA_METHOD<slot>` registers (`0x400c0, 0xc8, 0xd0, 0xd8`).
const PPBDMA_METHOD_SLOT_STRIDE: u32 = 8;
/// `NV_PPBDMA_METHOD0_VALID_TRUE` (bit 31).
const PPBDMA_METHOD0_VALID: u32 = 0x8000_0000;
/// A valid host NOP: the word that stock writes over a method that failed (`_nv027740rm`).
const PPBDMA_METHOD_NOP: u32 = 0x8040_0008;
/// `NV_PPBDMA_CHANNEL(0)` (`0x040120`, stride `0x2000`, GV100 `dev_pbdma.ref`): bits `11:0` = active `CHID`.
pub const PPBDMA_CHANNEL_BASE: u32 = 0x0004_0120;
/// `NV_PPBDMA_INTR_1(0)` (`0x040148`, stride `0x2000`).
pub const PPBDMA_INTR_1_BASE: u32 = 0x0004_0148;
/// Stock `580.178.04` GM107/Pascal `NV_PPBDMA_INTR_1` HCE error mask reported as Xid 32 (`0x1f`).
pub const PPBDMA_INTR_1_HCE_XID32_MASK: u32 = 0x0000_001f;
/// `NV_PPBDMA_HCE_DBG0(0)` (`0x040150`, stride `0x2000`; valid while `INTR_1` is pending).
pub const PPBDMA_HCE_DBG0_BASE: u32 = 0x0004_0150;
/// `NV_PPBDMA_HCE_DBG1(0)` (`0x040154`, stride `0x2000`; valid while `INTR_1` is pending).
pub const PPBDMA_HCE_DBG1_BASE: u32 = 0x0004_0154;
pub const PPBDMA_STRIDE: u32 = 0x2000;
/// Maximum PFIFO/PGRAPH leaf drain iterations per IRQ service pass.
pub const MAX_PFIFO_DRAIN_PASSES: u8 = 64;
/// `NV_PFIFO_PBDMA_STATUS_INST(0)` (`0x2790`, stride `4`, GV100 `dev_fifo.ref`):
/// bit 31 = `VALID`, bits `29:28` = `TARGET`, bits `27:0` = `inst_ptr >> 12`.
pub const PFIFO_PBDMA_STATUS_INST_BASE: u32 = 0x0000_2790;
/// `NV_PFIFO_PBDMA_STATUS(0)` (`0x3080`, stride `4`, GV100 `dev_fifo.ref`):
/// bits `15:13` = `CHAN_STATUS`, bit 12 = `ID_TYPE` (`0` = CHID, `1` = TSGID), bits `11:0` = `ID`.
pub const PFIFO_PBDMA_STATUS_BASE: u32 = 0x0000_3080;
/// `NV_PCCSR_CHANNEL_INST(0)` (`0x800000`, stride `8`, GV100 CCSR):
/// bit 31 = `BIND`, bits `29:28` = `TARGET`, bits `27:0` = `inst_ptr >> 12`.
pub const PCCSR_CHANNEL_INST_BASE: u32 = 0x0080_0000;
/// GV100 PBDMA count (`NV_PFIFO_INTR_PBDMA_ID_STATUS__SIZE_1 = 14`).
pub const GV100_PBDMA_COUNT: u32 = 14;
/// `_nv028072rm`: `NV_PFIFO_INTR_SCHED_ERROR_CODE_CTXSW_TIMEOUT` (`0x0a`).
pub const PFIFO_SCHED_ERROR_CTXSW_TIMEOUT: u32 = 0x0a;
/// `NV_PFIFO_INTR_SCHED_ERROR_CODE_RL_REQ_TIMEOUT` (`0x0c`, GV100/GP10x `dev_fifo.ref`).
pub const PFIFO_SCHED_ERROR_RL_REQ_TIMEOUT: u32 = 0x0c;
/// `NV_PFIFO_INTR_SCHED_ERROR_CODE_NEW_RUNLIST` (`0x0d`, GV100/GP10x `dev_fifo.ref`):
/// clears on each IRQ pass and can re-assert across passes when GR/runlist state is wedged.
pub const PFIFO_SCHED_ERROR_NEW_RUNLIST: u32 = 0x0d;
/// Consecutive IRQ passes observing the same repeating `SCHED_ERROR` (`0x0c`/`0x0d`)
/// before escalating once to Xid 8 RC recovery (stock divergence SD-5148).
pub const PFIFO_REPEAT_SCHED_ERR_RC_THRESHOLD: u8 = 4;
/// Consecutive IRQ passes observing the same repeating `SCHED_ERROR` (`0x0c`/`0x0d`)
/// before quarantining `PMC_BIT_PFIFO` out of `active_mask` while keeping other sources armed
/// (stock divergence SD-5148).
pub const PFIFO_REPEAT_SCHED_ERR_QUARANTINE_THRESHOLD: u8 = 16;
const SCHED_ERR_RC_SENT_BIT: u8 = 0x80;
const SCHED_ERR_QUARANTINED_BIT: u8 = 0x40;
const SCHED_ERR_STREAK_MASK: u8 = 0x3f;
/// NVIDIA Xid 8 (`ROBUST_CHANNEL_FIFO_ERROR_IDLE_TIMEOUT` / `CTXSW_TIMEOUT`).
pub const XID_FIFO_CTXSW_TIMEOUT: u32 = 8;
/// NVIDIA Xid 31 (`ROBUST_CHANNEL_FIFO_ERROR_MMU_ERR_FLT`).
pub const XID_MMU_FAULT: u32 = crate::gpu::rc_recovery::xid::FIFO_MMU_FAULT;
/// `NV_PFIFO_ENGINE_STATUS__SIZE_1`.
const GV100_ENGINE_STATUS_COUNT: usize = 15;

/// `ID_TYPE:ID` (`ID_TYPE` 1 = TSGID) of the context that a context switch waits for, from an
/// `NV_PFIFO_ENGINE_STATUS` word (GV100 `dev_fifo.ref`: `CTX_STATUS` in bits `15:13`): the
/// incoming one of `CTXSW_LOAD` (5), the outgoing one of `CTXSW_SAVE` (6) and of `CTXSW_SWITCH` (7,
/// "engine save hasn't started yet"). `None` when the engine is not in a context switch.
const fn switching_context(status: u32) -> Option<u32> {
    match (status >> 13) & 7 {
        5 => Some((status >> 16) & 0x1fff),
        6 | 7 => Some(status & 0x1fff),
        _ => None,
    }
}

/// Returns `true` when the graphics engine stays in one context switch that waits for group `tsg`
/// for a whole `window_ns`, from the first pass over the engine status words to a pass taken after
/// the window, and no other engine stays in a switch that waits for another context.
///
/// A word of another engine that cannot be read says nothing. One readable word that is not in the
/// same switch is enough to know that the engine is not stuck, also when other reads fail; an engine
/// whose word is never readable can be the stuck one, so the answer is `false`.
///
/// `NV_PFIFO_INTR_SCHED_ERROR` does not say which engine timed out. A healthy engine is often in a
/// switch too, but its status word moves on. The graphics engine is word 0.
///
/// The window starts after the first pass, so a delay before it (a descheduled worker) cannot
/// shorten it: the first and the confirming pass are always a full window apart. `now` returns
/// nanoseconds, `sleep` delays one tick.
pub fn gr_switch_is_stuck_on(
    tsg: u32,
    mut read: impl FnMut(u32) -> Option<u32>,
    mut now: impl FnMut() -> u64,
    window_ns: u64,
    mut sleep: impl FnMut(),
) -> bool {
    // The word of each engine that has been in the same switch in every pass that could read it,
    // else 0. `UNREAD` until it is read; status words are kept without bits 31:29.
    const UNREAD: u32 = u32::MAX;
    let mut held = [UNREAD; GV100_ENGINE_STATUS_COUNT];
    let on_group = |status| status != UNREAD && switching_context(status) == Some(0x1000 | tsg);
    // `false` as soon as graphics is in no switch or waits for another group: the words of the
    // other engines can't change that answer, and are not read.
    let mut pass = |held: &mut [u32; GV100_ENGINE_STATUS_COUNT]| -> bool {
        for (engine, held) in held.iter_mut().enumerate() {
            // Bits 31:29 (engine busy, faulted, reload) can change in one and the same switch.
            match read(crate::fifo::load::ENGINE_STATUS + 8 * engine as u32) {
                Some(word) => {
                    let status = word & 0x1fff_ffff;
                    let same = *held == UNREAD || *held == status;
                    *held = if same && switching_context(status).is_some() {
                        status
                    } else {
                        0
                    };
                }
                None if engine == 0 => return false,
                None => {}
            }
            if engine == 0 && !on_group(*held) {
                return false;
            }
        }
        true
    };
    // Set after the first pass: the window starts there, not when the check was entered.
    let mut deadline = None;
    loop {
        if !pass(&mut held) {
            return false;
        }
        let time = now();
        let deadline = *deadline.get_or_insert_with(|| time.saturating_add(window_ns));
        if time >= deadline {
            // One more pass, after the window, confirms the words of the passes before it.
            return pass(&mut held)
                && held
                    .iter()
                    .all(|&status| switching_context(status).is_none() || on_group(status));
        }
        sleep();
    }
}
/// NVIDIA Xid 32 (`ROBUST_CHANNEL_PBDMA_ERROR`).
pub const XID_PBDMA_ERROR: u32 = 32;
/// NVIDIA Xid 80 (`ROBUST_CHANNEL_PBDMA_PUSHBUFFER_CRC_MISMATCH`, `PPBDMA_INTR_0` bit 19).
pub const XID_PBDMA_PUSHBUFFER_CRC_MISMATCH: u32 = 80;

/// GV100 non-replayable HUB MMU fault PRI registers (`580.196.07` `_nv040892rm`,
/// `_nv040901rm`, `_nv040898rm`, `_nv040904rm`, `_nv040998rm`).
pub const MMU_FAULT_ADDR_LO: u32 = 0x0010_0e4c;
pub const MMU_FAULT_ADDR_HI: u32 = 0x0010_0e50;
pub const MMU_FAULT_INST_LO: u32 = 0x0010_0e54;
pub const MMU_FAULT_INST_HI: u32 = 0x0010_0e58;
pub const MMU_FAULT_INFO: u32 = 0x0010_0e5c;
pub const MMU_FAULT_STATUS: u32 = 0x0010_0e60;
pub const MMU_FAULT_STATUS_VALID: u32 = 0x8000_0000;

/// Decoded GV100 non-replayable HUB MMU fault latched in `0x100e4c..0x100e60`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NonReplayableMmuFault {
    pub fault_va: u64,
    pub inst_ptr: u64,
    pub fault_info: u32,
    pub fault_status: u32,
}

/// Peeks a latched GV100 non-replayable HUB MMU fault (`0x100e60` bit 31 `VALID`; stock
/// `_nv040886rm` reads `0x100e4c`/`0x100e50`, `_nv040895rm` `0x100e54`/`0x100e58`, and
/// `_nv040892rm` `0x100e5c`) without clearing `VALID`, rejecting PCI bus-error / PRI fault
/// words in status and in snapshot fields that cannot legitimately carry `0xbad0_xxxx`.
pub fn peek_non_replayable_mmu_fault(
    io: &mut impl RegisterIo,
) -> Result<Option<NonReplayableMmuFault>, NvStatus> {
    use crate::gpu::bar0_poll::is_pri_fault_word;

    let fstat = io.read32(MMU_FAULT_STATUS)?;
    if is_pri_fault_word(fstat) {
        return Err(NvStatus(0x0000_0065));
    }
    if (fstat & MMU_FAULT_STATUS_VALID) == 0 {
        return Ok(None);
    }
    let addr_lo = io.read32(MMU_FAULT_ADDR_LO)?;
    let addr_hi = io.read32(MMU_FAULT_ADDR_HI)?;
    let inst_lo = io.read32(MMU_FAULT_INST_LO)?;
    let inst_hi = io.read32(MMU_FAULT_INST_HI)?;
    let fault_info = io.read32(MMU_FAULT_INFO)?;
    // On GV100 (`dev_fb.h:78-98`), `MMU_FAULT_ADDR_LO` defines bits 31:12 (address) and 1:0
    // (aperture) with bits 11:2 undefined (`0x0ffc`), while `MMU_FAULT_INST_LO` defines bits
    // 31:12 (address), 11:10 (aperture), and 8:0 (engine ID) with bit 9 undefined (`0x0200`).
    // Both `_HI` fields are 32-bit in `dev_fb.h`, while GV100 virtual/physical address widths
    // leave `0xbad0_0000..` and `0xffff_ffff` out of range. Reject sentinel words
    // distinguishable from valid aligned addresses: `addr_lo` with any undefined bit in 11:2
    // set, `inst_lo` with undefined bit 9 set (which includes `u32::MAX`), PRI fault words on
    // `_HI`, `fault_info == u32::MAX`, or paired PRI faults on `addr_lo`+`fault_info`
    // (covering aligned `0xbad0_x000` sentinels).
    if (is_pri_fault_word(addr_lo) && (addr_lo & 0x0ffc) != 0)
        || (is_pri_fault_word(inst_lo) && (inst_lo & 0x0200) != 0)
        || is_pri_fault_word(inst_hi)
        || is_pri_fault_word(addr_hi)
        || fault_info == u32::MAX
        || (is_pri_fault_word(addr_lo) && is_pri_fault_word(fault_info))
    {
        return Err(NvStatus(0x0000_0065));
    }
    let fault_va = (u64::from(addr_hi) << 32) | u64::from(addr_lo & !0xfff);
    let inst_ptr = (u64::from(inst_hi) << 32) | u64::from(inst_lo & !0xfff);
    Ok(Some(NonReplayableMmuFault {
        fault_va,
        inst_ptr,
        fault_info,
        fault_status: fstat,
    }))
}

/// W1C-clears `MMU_FAULT_STATUS.VALID` (`0x100e60` bit 31) after recovery has accepted the
/// peeked non-replayable fault.
pub fn ack_non_replayable_mmu_fault(io: &mut impl RegisterIo) -> Result<(), NvStatus> {
    io.write32(MMU_FAULT_STATUS, MMU_FAULT_STATUS_VALID)
}

/// Polls and W1C-clears a latched GV100 non-replayable HUB MMU fault (`0x100e4c..0x100e60`).
pub fn poll_non_replayable_mmu_fault(
    io: &mut impl RegisterIo,
) -> Result<Option<NonReplayableMmuFault>, NvStatus> {
    let Some(fault) = peek_non_replayable_mmu_fault(io)? else {
        return Ok(None);
    };
    ack_non_replayable_mmu_fault(io)?;
    Ok(Some(fault))
}

/// Result of one storm-guarded top/bottom IRQ service pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ServiceOutcome {
    pub pfifo_serviced: u32,
    pub pfifo_bind_error: u32,
    pub pfifo_sched_error: u32,
    /// `true` once this logical IRQ (across drain iterations and transient-I/O retries)
    /// has already advanced the repeating `PFIFO_INTR_SCHED_ERROR` (`0x0c`/`0x0d`) streak.
    pub pfifo_sched_err_counted: bool,
    pub pfifo_chsw_error: u32,
    pub pfifo_lb_error: u32,
    pub pbdma_id_mask: u32,
    /// Bitmask of PBDMAs for which at least one `NV_PPBDMA_INTR_0/1` W1C
    /// acknowledgement write succeeded during this pass.
    pub pbdma_acked_mask: u32,
    pub pbdma_intr0: u32,
    pub pbdma_intr1: u32,
    /// Bitmask of PBDMAs whose `PPBDMA_INTR_0_DEVICE` SW-method service hit an unreadable slot
    /// or failed ack and therefore kept `DEVICE` pending for retry.
    pub pbdma_device_error_mask: u32,
    /// First fatal PBDMA Xid reported during this pass (`0`, `32`, or `80`).
    pub pbdma_fatal_xid: u32,
    /// `true` when `pbdma_fatal_xid` came from `PPBDMA_INTR_1` (`HCE` bits `0x1f`) rather than `INTR_0`.
    pub pbdma_fatal_from_intr1: bool,
    /// `NV_PPBDMA_HCE_DBG0` captured for the first fatal `PPBDMA_INTR_1` event in this pass.
    pub pbdma_hce_dbg0: u32,
    /// `NV_PPBDMA_HCE_DBG1` captured for the first fatal `PPBDMA_INTR_1` event in this pass.
    pub pbdma_hce_dbg1: u32,
    /// PMC source bitmask (`PMC_BIT_*`) that encountered an I/O or PRI-fault error.
    pub error_source_mask: u32,
    pub pgraph_serviced: u32,
    pub sw_methods_serviced: u32,
    /// A drain stopped before observing zero or acknowledged an unhandled trap.
    pub pgraph_incomplete: bool,
    pub pgraph_exception: u32,
    pub pgraph_exception_detail: u32,
    /// `true` when `pgraph_exception_detail` was populated from a TPC exception summary.
    pub pgraph_exception_detail_valid: bool,
    /// `true` when `pgraph_exception_detail` came from a pass with fatal TPC evidence.
    pub pgraph_exception_detail_fatal: bool,
    pub pgraph_warp_esr: u32,
    pub pgraph_sm_global_esr: u32,
    pub hub_intr_serviced: u32,
    pub non_replayable_mmu_fault: Option<NonReplayableMmuFault>,
    pub hub_paused_for_capacity: bool,
    /// The first exception register that the last attempt with a sweep could not read, or `PGRAPH_FIFO`
    /// or `PGRAPH_INTR` if the last attempt could not read that. 0 if there is none.
    pub pgraph_unread: u32,
    /// `pgraph_unread` is of an earlier attempt, and the next sweep replaces it. If the interrupt is
    /// gone, no sweep comes and it stays: that register may have hidden an error.
    pub pgraph_unread_is_old: bool,
    /// The caller makes no further attempt, so an unread register must not fail this one.
    pub last_attempt: bool,
    pub fatal_xid: u32,
    pub fatal_inst_ptr: u64,
    pub stuck_mask: u32,
    pub rearmed_mask: u32,
}

impl ServiceOutcome {
    /// Keep the bringup note for abnormal or mixed interrupts. A completed
    /// software method alone is routine and would log at info level on every IRQ.
    pub fn should_note_irq_serviced(&self, succeeded: bool) -> bool {
        if self.pgraph_serviced == 0
            && self.sw_methods_serviced == 0
            && !self.pgraph_incomplete
            && self.hub_intr_serviced == 0
            && self.non_replayable_mmu_fault.is_none()
        {
            return false;
        }
        !succeeded
            || self.pgraph_serviced != PGRAPH_INTR_SW_METHOD
            || self.sw_methods_serviced == 0
            || self.pgraph_incomplete
            || self.pfifo_serviced != 0
            // A retry can retain detail from before the PFIFO acknowledgement
            // even if the next pass sees only the software method.
            || self.pfifo_bind_error != 0
            || self.pfifo_sched_error != 0
            || self.pfifo_chsw_error != 0
            || self.pfifo_lb_error != 0
            || self.pbdma_id_mask != 0
            || self.pbdma_intr0 != 0
            || self.pbdma_intr1 != 0
            || self.pbdma_device_error_mask != 0
            || self.pgraph_exception != 0
            || self.pgraph_sm_global_esr != 0
            || self.hub_intr_serviced != 0
            || self.non_replayable_mmu_fault.is_some()
            || self.fatal_xid != 0
            || self.stuck_mask != 0
    }
}

/// Resolves the faulting channel's instance-block descriptor (`bit 31 = VALID`,
/// `bits 27:0 = inst_ptr >> 12`, matching `FECS_CURRENT_CTX` / `NV_PFIFO_PBDMA_STATUS_INST`)
/// for GV100 PBDMA `p` (`0..14`) while its stalling interrupt is still pending.
///
/// Primary source: `NV_PFIFO_PBDMA_STATUS_INST(p)` (`0x2790 + p * 4`, GV100 `dev_fifo.ref`).
/// Fallback: when `STATUS_INST` is invalid (`VALID == 0`) but `NV_PFIFO_PBDMA_STATUS(p)`
/// (`0x3080 + p * 4`) reports a loaded/switching channel (`CHAN_STATUS != 0`), resolve `CHID`
/// from `STATUS.ID` / `STATUS.NEXT_ID` (when `ID_TYPE == CHID`) or `NV_PPBDMA_CHANNEL(p)`
/// (`0x40120 + p * 0x2000`, when `ID_TYPE == TSGID` and not mid-`CHSW_LOAD`), then read
/// `NV_PCCSR_CHANNEL_INST(chid)` (`0x800000 + chid * 8`).
fn read_pbdma_faulting_ctx(io: &mut impl RegisterIo, p: u32) -> Result<u32, NvStatus> {
    use crate::gpu::bar0_poll::is_pri_fault_word;

    let valid_inst = |word: u32| {
        !is_pri_fault_word(word) && (word & 0x8000_0000) != 0 && (word & 0x0fff_ffff) != 0
    };
    let inst = io.read32(PFIFO_PBDMA_STATUS_INST_BASE + p * 4)?;
    if valid_inst(inst) {
        return Ok(inst);
    }
    let st = io.read32(PFIFO_PBDMA_STATUS_BASE + p * 4)?;
    if is_pri_fault_word(st) {
        return Ok(0);
    }
    let chan_status = (st >> 13) & 0x7;
    if chan_status == 0 {
        return Ok(0);
    }
    let chid = if chan_status == 5 {
        // NV_PFIFO_PBDMA_STATUS_CHAN_STATUS_CHSW_LOAD: incoming channel is in NEXT_ID;
        // do not read NV_PPBDMA_CHANNEL(p) during CHSW_LOAD because it may still hold the
        // previous channel's CHID (`dev_pbdma.ref`).
        if ((st >> 28) & 1) == 0 {
            Some((st >> 16) & 0x0fff)
        } else {
            None
        }
    } else if ((st >> 12) & 1) == 0 {
        // ID_TYPE == CHID
        Some(st & 0x0fff)
    } else {
        // ID_TYPE == TSGID: active channel CHID is held in NV_PPBDMA_CHANNEL(p).
        let ch_reg = io.read32(PPBDMA_CHANNEL_BASE + p * PPBDMA_STRIDE)?;
        (!is_pri_fault_word(ch_reg)).then_some(ch_reg & 0x0fff)
    };
    let Some(chid) = chid else {
        return Ok(0);
    };
    let ch_inst = io.read32(PCCSR_CHANNEL_INST_BASE + chid * 8)?;
    if valid_inst(ch_inst) {
        Ok(ch_inst)
    } else {
        Ok(0)
    }
}

/// Outcome of servicing one PBDMA's `NV_PPBDMA_INTR_0/1` registers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PbdmaServiceStep {
    Serviced,
    DeferredForSink,
    /// One or more `NV_PPBDMA_METHOD0..3` slots read as unreadable (`u32::MAX` /
    /// PRI fault word) so `PPBDMA_INTR_0_DEVICE` was intentionally left pending.
    DeviceIncomplete,
    /// Persistent PRI fault reading `NV_PPBDMA_INTR_0/1` (SD-80 quarantine path).
    UnreadableBank,
}

/// Selects which of the 4 `NV_PPBDMA_METHOD0..3` slots must be cleared to
/// `(PPBDMA_METHOD_NOP, 0)` before acknowledging `PPBDMA_INTR_0_DEVICE`,
/// shared by both RM (`service_pbdma_device_methods`) and `uvm_bridge`
/// so handback preserves the exact same completion rule. Returns `None` if any
/// `METHOD` slot reads as a PRI fault word.
///
/// Selected slots are cleared in descending order (`3 -> 2 -> 1 -> 0`) with `DATA`
/// zeroed before overwriting `METHOD` with `PPBDMA_METHOD_NOP`, so once `methods[0]`
/// holds `PPBDMA_METHOD_NOP`, every higher selected slot is already complete.
pub fn select_pbdma_device_clear_mask(
    methods: &[u32; PPBDMA_METHOD_SLOTS as usize],
    datas: &[u32; PPBDMA_METHOD_SLOTS as usize],
) -> Option<u8> {
    for &m in methods {
        if is_pri_fault_word(m) {
            return None;
        }
    }
    if methods[0] == PPBDMA_METHOD_NOP {
        return Some(if datas[0] != 0 { 1 } else { 0 });
    }
    let mut clear_mask = 0u8;
    let mut slot0_unserviced_valid = false;
    let mut any_already_cleared = false;
    for slot in 0..PPBDMA_METHOD_SLOTS {
        let m = methods[slot as usize];
        let d = datas[slot as usize];
        if (m & PPBDMA_METHOD0_VALID) == 0 {
            continue;
        }
        if m == PPBDMA_METHOD_NOP {
            if d != 0 {
                clear_mask |= 1u8 << slot;
            } else {
                any_already_cleared = true;
            }
            continue;
        }
        if slot == 0 {
            slot0_unserviced_valid = true;
        }
        let method = m & 0x3ffc;
        let subch = (m >> 16) & 0x7;
        if method != 0 && method <= 0x80 {
            break;
        }
        if method == 0 || subch > 4 {
            clear_mask |= 1u8 << slot;
        }
    }
    if clear_mask == 0 && slot0_unserviced_valid && !any_already_cleared {
        clear_mask = 1;
    }
    Some(clear_mask)
}

/// Services all 4 `NV_PPBDMA_METHOD0..3` slots for `pbdma` matching stock 580
/// `_nv028256rm` + `_nv027742rm` (`pbdmaClearMethod`): overwrites each valid
/// SW/SET_OBJECT slot with `PPBDMA_METHOD_NOP` (`0x8040_0008`) and zeros
/// `PPBDMA_DATA<slot>`. Returns `Ok(false)` when any slot reads as a PRI fault
/// so the caller leaves `PPBDMA_INTR_0_DEVICE` (`0x0080_0000`) unacknowledged.
pub fn service_pbdma_device_methods(
    io: &mut impl RegisterIo,
    pbdma: u32,
) -> Result<bool, NvStatus> {
    let m_base = PPBDMA_METHOD0_BASE + pbdma * PPBDMA_STRIDE;
    let mut methods = [0u32; PPBDMA_METHOD_SLOTS as usize];
    let mut datas = [0u32; PPBDMA_METHOD_SLOTS as usize];
    for slot in 0..PPBDMA_METHOD_SLOTS {
        let m_reg = m_base + slot * PPBDMA_METHOD_SLOT_STRIDE;
        methods[slot as usize] = io.read32(m_reg)?;
        datas[slot as usize] = io.read32(m_reg + 4)?;
    }
    let Some(clear_mask) = select_pbdma_device_clear_mask(&methods, &datas) else {
        return Ok(false);
    };
    for slot in (0..PPBDMA_METHOD_SLOTS).rev() {
        if (clear_mask & (1u8 << slot)) != 0 {
            let m_reg = m_base + slot * PPBDMA_METHOD_SLOT_STRIDE;
            io.write32(m_reg + 4, 0)?;
            io.write32(m_reg, PPBDMA_METHOD_NOP)?;
        }
    }
    Ok(true)
}

/// Classifies PBDMA `INTR_0`/`INTR_1` bits into stock `580.178.04` Xid reports (`INTR_0` first):
/// returns `Some((xid_code, from_intr1))` or `None` when stock silently clears the bits.
///
/// On Maxwell/Pascal (`boot0_arch` in `0x110 | 0x120 | 0x130`), matches offline stock `580.178.04`
/// GM107/Pascal REA (`#1611`):
/// - `INTR_0 & 0x4e67_e000` -> Xid 32
/// - `INTR_0` bit 19 (`PBCRC`) -> Xid 80
/// - `INTR_1 & 0x1f` -> Xid 32 (with `HCE_DBG0` / `HCE_DBG1` read before W1C)
/// - all other bits are cleared silently without reporting an Xid.
pub const fn classify_pbdma_fatal(
    boot0_arch: u32,
    valid_i0: u32,
    valid_i1: u32,
) -> Option<(u32, bool)> {
    if matches!(boot0_arch, 0x110 | 0x120 | 0x130) {
        if (valid_i0 & PPBDMA_INTR_0_GM107_XID32_MASK) != 0 {
            Some((XID_PBDMA_ERROR, false))
        } else if (valid_i0 & PPBDMA_INTR_0_PBCRC) != 0 {
            Some((XID_PBDMA_PUSHBUFFER_CRC_MISMATCH, false))
        } else if (valid_i1 & PPBDMA_INTR_1_HCE_XID32_MASK) != 0 {
            Some((XID_PBDMA_ERROR, true))
        } else {
            None
        }
    } else {
        let fatal_i0 = valid_i0 & !PPBDMA_INTR_0_DEVICE;
        if fatal_i0 != 0 {
            if fatal_i0 == PPBDMA_INTR_0_PBCRC {
                Some((XID_PBDMA_PUSHBUFFER_CRC_MISMATCH, false))
            } else {
                Some((XID_PBDMA_ERROR, false))
            }
        } else if valid_i1 != 0 {
            Some((
                XID_PBDMA_ERROR,
                (valid_i1 & PPBDMA_INTR_1_HCE_XID32_MASK) != 0,
            ))
        } else {
            None
        }
    }
}

/// Returns the `INTR_0` bits requiring slot-0 NOP replacement before W1C acknowledgement.
/// Stock `_nv028254rm` replaces slot 0 for `METHOD` (21) and `SEMAPHORE` (25) on GM107..GV100
/// when a channel is active (`has_channel`), and `_nv028215rm` replaces slot 0 for
/// `CLEAR_FAULTED_ERROR` (20) on GV100 (`0x140`) only.
const fn failed_pbdma_method_mask(boot0_arch: u32, intr0: u32, has_channel: bool) -> u32 {
    let mut mask = 0u32;
    if has_channel {
        mask |= intr0 & PPBDMA_INTR_0_METHOD_OR_SEMAPHORE;
    }
    if boot0_arch == 0x140 {
        mask |= intr0 & PPBDMA_INTR_0_CLEAR_FAULTED_ERROR;
    }
    mask
}

/// Writes a valid host NOP (`0x8040_0008`, data `0`) into PBDMA `p` slot 0 (`_nv027740rm`).
fn write_pbdma_slot0_nop(io: &mut impl RegisterIo, p: u32) -> Result<(), NvStatus> {
    let method = PPBDMA_METHOD0_BASE + p * PPBDMA_STRIDE;
    io.write32(method, PPBDMA_METHOD_NOP)?;
    io.write32(method + 4, 0)?;
    Ok(())
}

/// Services one PBDMA's `NV_PPBDMA_INTR_0/1` registers for both the IRQ thread
/// (`StormGuardedServicer`) and synchronous active polling (`clear_pfifo_pbdma_intrs`):
/// - Uses SD-80 `read_non_pri_fault` for `INTR_0/1` so persistent PRI faults return
///   `UnreadableBank` (allowing isolated PFIFO quarantine).
/// - Always services benign `PPBDMA_INTR_0_DEVICE` SW methods even under sink backpressure.
/// - Applies stock `580.178.04` GM107/Pascal/GV100 Xid 32/80 + `HCE_DBG0/1` classification
///   and slot-0 NOP replacement before W1C acknowledgement.
pub fn service_pbdma_intr_with_sink(
    io: &mut impl RegisterIo,
    p: u32,
    outcome: &mut ServiceOutcome,
    sink: &mut impl FatalFaultSink,
    capture_fatal: bool,
) -> Result<PbdmaServiceStep, NvStatus> {
    let reg0 = PPBDMA_INTR_0_BASE + p * PPBDMA_STRIDE;
    let reg1 = PPBDMA_INTR_1_BASE + p * PPBDMA_STRIDE;
    let i0 = read_non_pri_fault(io, reg0)?;
    let i1 = read_non_pri_fault(io, reg1)?;
    let mut unreadable_bank = i0.is_none() || i1.is_none();
    let valid_i0 = i0.unwrap_or(0);
    let valid_i1 = i1.unwrap_or(0);
    if valid_i0 == 0 && valid_i1 == 0 {
        return Ok(if unreadable_bank {
            PbdmaServiceStep::UnreadableBank
        } else {
            PbdmaServiceStep::Serviced
        });
    }
    let boot0_word = read_non_pri_fault(io, PMC_BOOT_0)?;
    let boot0_arch = boot0_word
        .map(|w| crate::gpu::chip_arch::BootId::decode(w, 0).boot0_arch)
        .unwrap_or(0);
    let fatal_report = if capture_fatal {
        classify_pbdma_fatal(boot0_arch, valid_i0, valid_i1)
    } else {
        None
    };
    if fatal_report.is_some() && !sink.can_accept() {
        if (valid_i0 & PPBDMA_INTR_0_DEVICE) != 0 {
            match service_pbdma_device_methods(io, p) {
                Ok(true) => {
                    if io.write32(reg0, PPBDMA_INTR_0_DEVICE).is_ok() {
                        outcome.pbdma_id_mask |= 1u32 << p;
                        outcome.pbdma_acked_mask |= 1u32 << p;
                        outcome.pbdma_intr0 |= PPBDMA_INTR_0_DEVICE;
                    } else {
                        outcome.pbdma_device_error_mask |= 1u32 << p;
                    }
                }
                Ok(false) | Err(_) => {
                    outcome.pbdma_device_error_mask |= 1u32 << p;
                }
            }
        }
        return Ok(PbdmaServiceStep::DeferredForSink);
    }
    let needs_ctx = fatal_report.is_some() || (valid_i0 & PPBDMA_INTR_0_METHOD_OR_SEMAPHORE) != 0;
    let pbdma_ctx = if needs_ctx {
        read_pbdma_faulting_ctx(io, p)?
    } else {
        0
    };
    let (hce_dbg0, hce_dbg1) = if fatal_report.is_some_and(|(_, from_i1)| from_i1) {
        let d0 = read_non_pri_fault(io, PPBDMA_HCE_DBG0_BASE + p * PPBDMA_STRIDE)?.unwrap_or(0);
        let d1 = read_non_pri_fault(io, PPBDMA_HCE_DBG1_BASE + p * PPBDMA_STRIDE)?.unwrap_or(0);
        (d0, d1)
    } else {
        (0, 0)
    };
    let mut i0_clear = valid_i0;
    let mut device_incomplete = false;
    let mut device_err: Option<NvStatus> = None;
    if (valid_i0 & PPBDMA_INTR_0_DEVICE) != 0 {
        match service_pbdma_device_methods(io, p) {
            Ok(true) => {}
            Ok(false) => {
                i0_clear &= !PPBDMA_INTR_0_DEVICE;
                device_incomplete = true;
                outcome.pbdma_device_error_mask |= 1u32 << p;
            }
            Err(e) => {
                i0_clear &= !PPBDMA_INTR_0_DEVICE;
                device_err = Some(e);
            }
        }
    }
    let summary_i0 = i0_clear;
    let mut w_err: Option<NvStatus> = None;
    if boot0_word.is_none()
        && (i0_clear & (PPBDMA_INTR_0_METHOD_OR_SEMAPHORE | PPBDMA_INTR_0_CLEAR_FAULTED_ERROR)) != 0
    {
        i0_clear &= !(PPBDMA_INTR_0_METHOD_OR_SEMAPHORE | PPBDMA_INTR_0_CLEAR_FAULTED_ERROR);
        unreadable_bank = true;
    } else {
        let drop_mask = failed_pbdma_method_mask(boot0_arch, i0_clear, pbdma_ctx != 0);
        if drop_mask != 0 {
            if device_incomplete || device_err.is_some() {
                i0_clear &= !drop_mask;
            } else if let Err(e) = write_pbdma_slot0_nop(io, p) {
                i0_clear &= !drop_mask;
                w_err.get_or_insert(e);
            }
        }
    }
    if i0_clear != 0 || valid_i1 != 0 {
        outcome.pbdma_id_mask |= 1u32 << p;
    }
    if i0_clear != 0 {
        outcome.pbdma_intr0 |= i0_clear;
        match io.write32(reg0, i0_clear) {
            Ok(()) => outcome.pbdma_acked_mask |= 1u32 << p,
            Err(e) => {
                w_err.get_or_insert(e);
            }
        }
    }
    if valid_i1 != 0 {
        outcome.pbdma_intr1 |= valid_i1;
        match io.write32(reg1, valid_i1) {
            Ok(()) => outcome.pbdma_acked_mask |= 1u32 << p,
            Err(e) => {
                w_err.get_or_insert(e);
            }
        }
    }
    if let Some((xid, from_intr1)) = fatal_report {
        let summary = PgraphExceptionSummary {
            exception: summary_i0,
            gpc_detail: valid_i1,
            warp_esr: 1u32 << p,
            current_ctx: pbdma_ctx,
            pbdma_hce_dbg0: hce_dbg0,
            pbdma_hce_dbg1: hce_dbg1,
            ..PgraphExceptionSummary::default()
        };
        if outcome.pbdma_fatal_xid == 0 {
            outcome.pbdma_fatal_xid = xid;
            outcome.pbdma_fatal_from_intr1 = from_intr1;
            outcome.pbdma_hce_dbg0 = hce_dbg0;
            outcome.pbdma_hce_dbg1 = hce_dbg1;
        }
        if outcome.fatal_xid == 0 {
            outcome.fatal_xid = xid;
            outcome.fatal_inst_ptr = summary.faulting_inst_ptr().unwrap_or(0);
        }
        sink.record(summary, xid);
    }
    if let Some(e) = w_err.or(device_err) {
        return Err(e);
    }
    if device_incomplete {
        return Ok(PbdmaServiceStep::DeviceIncomplete);
    }
    if unreadable_bank {
        return Ok(PbdmaServiceStep::UnreadableBank);
    }
    Ok(PbdmaServiceStep::Serviced)
}

// stock divergence SD-80: retry once on a PRI fault word, then refuse persistent fault words.
fn read_non_pri_fault(io: &mut impl RegisterIo, reg: u32) -> Result<Option<u32>, NvStatus> {
    let word = io.read32(reg)?;
    if !crate::gpu::bar0_poll::is_pri_fault_word(word) {
        return Ok(Some(word));
    }
    let word = io.read32(reg)?;
    Ok((!crate::gpu::bar0_poll::is_pri_fault_word(word)).then_some(word))
}

fn read_pfifo_detail(io: &mut impl RegisterIo, reg: u32, dst: &mut u32) -> Result<bool, NvStatus> {
    Ok(read_non_pri_fault(io, reg)?.map(|v| *dst = v).is_none())
}

/// Whose trapped software method it is, read before it is acknowledged, as stock does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrappedClass {
    /// Not a GV100: its methods go by number only.
    OtherChip,
    Gv100(u32),
    /// The chip or the class is not known.
    Unread,
}

/// The class of the subchannel that sent the trapped method at `address`. With bit 31 of the address
/// set, which a failed read has too, stock can take another subchannel: not known here.
pub fn gv100_trapped_class(io: &mut impl RegisterIo, address: u32) -> TrappedClass {
    let Ok(Some(boot0)) = read_non_pri_fault(io, PMC_BOOT_0) else {
        return TrappedClass::Unread;
    };
    if crate::gpu::chip_arch::BootId::decode(boot0, 0).boot0_arch != 0x140 {
        return TrappedClass::OtherChip;
    }
    if (address >> 31) != 0 {
        return TrappedClass::Unread;
    }
    match read_non_pri_fault(io, PGRAPH_SUBCHANNEL_CLASS + 4 * ((address >> 16) & 7)) {
        Ok(Some(class)) => TrappedClass::Gv100(class & 0xffff),
        _ => TrappedClass::Unread,
    }
}

/// Serves the GV100 software methods that stock 580.178.04 `_nv031677rm` picks by class and number:
/// 3D (C397) `0x10bc`, `0x10c8`, `0x10b0` and `0x1528`, and compute (C3C0) `0x0238`, the twin of
/// `0x10bc`. The interrupt and the poll give it the words that they read before the acknowledge. The
/// writes are for the context of the sender. That it stays loaded until the acknowledge is an
/// assumption. Unlike stock it does not wait for an idle engine first (stock divergence SD-3343).
///
/// `None`: not one of these methods, or another chip. `Some(false)`: something was not written,
/// because a word is unread or the class does not have the method. That is no `Err`: after four of
/// them the interrupt of the GPU goes off.
#[inline(never)]
pub fn serve_gv100_sw_method(
    io: &mut impl RegisterIo,
    address: u32,
    data: u32,
    class: TrappedClass,
) -> Result<Option<bool>, NvStatus> {
    use crate::gpu::gv11b_gr as sm;
    let method = address & 0x3ffc;
    if class == TrappedClass::OtherChip
        || !matches!(method, 0x0238 | 0x10b0 | 0x10bc | 0x10c8 | 0x1528)
    {
        return Ok(None);
    }
    let TrappedClass::Gv100(class) = class else {
        return Ok(Some(false));
    };
    if is_pri_fault_word(data) {
        return Ok(Some(false));
    }
    let bit0 = data & 1;
    let written = match (class, method) {
        (0xc397, 0x10bc) | (0xc3c0, 0x0238) => {
            let tex = update_word(io, PGRAPH_TEX_IN_DBG, 1 << 19, bit0 << 19)?;
            let bits = ((data & 2) << 4) | ((data & 4) << 8);
            update_word(io, PGRAPH_SW_0238_0250_REG, 0x420, bits)? && tex
        }
        (0xc397, 0x10c8) => update_word(io, PGRAPH_SW_0238_0250_REG, 1 << 28, bit0 << 28)?,
        (0xc397, 0x10b0) => update_word(io, PGRAPH_CROP_DEBUG4, 1 << 18, bit0 << 18)?,
        (0xc397, 0x1528) => {
            let all = 0u32.wrapping_sub(bit0);
            let warp = all & PGRAPH_WARP_REPORT_1528;
            io.write32(sm::GPCS_TPCS_SMS_HWW_WARP_ESR_REPORT_MASK, warp)?;
            io.write32(sm::GPCS_TPCS_SMS_HWW_GLOBAL_ESR_REPORT_MASK, all)?;
            true
        }
        _ => false,
    };
    Ok(Some(written))
}

/// Replaces the bits `mask` of a register with `bits`. `false`: it can't be read, and is not written.
fn update_word(io: &mut impl RegisterIo, reg: u32, mask: u32, bits: u32) -> Result<bool, NvStatus> {
    let Ok(Some(word)) = read_non_pri_fault(io, reg) else {
        return Ok(false);
    };
    io.write32(reg, (word & !mask) | bits)?;
    Ok(true)
}

/// Stateful storm-guarded GV100 stall interrupt servicer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StormGuardedServicer {
    pub active_mask: u32,
    pub stuck_mask: u32,
    pub total_serviced: u32,
    /// Bits of [`PFIFO_INTR_0`] that this service leaves alone, because another interrupt acknowledges them.
    pub pfifo_left: u32,
    /// True when `PGRAPH_INTR` was acknowledged but restoring `NV_PGRAPH_FIFO` (`0x400500`)
    /// bit 0 has not yet been confirmed. Retried at the start of the next PGRAPH drain even
    /// when `PGRAPH_INTR` already reads zero so FIFO access cannot remain stalled.
    pub pgraph_fifo_restore_pending: bool,
    /// `true` when `PMC_BIT_HUB` was temporarily masked (without quarantining it in
    /// `stuck_mask`) because the deferred RC recovery ring had no capacity to accept a
    /// latched non-replayable MMU fault. Cleared when [`Self::resume_hub_after_capacity`]
    /// re-enables HUB after recovery capacity opens.
    pub hub_paused_for_capacity: bool,
    /// Last accepted non-replayable HUB MMU fault whose latch was confirmed stuck or not yet
    /// confirmed cleared. Retained across retries, capacity pause, and `PMC_BIT_HUB` quarantine
    /// so neither retries nor fallback polling recapture an unchanged stuck latch, and cleared
    /// once a confirming read proves the latch cleared or transitioned to a distinct fault.
    pub quarantined_hub_fault: Option<NonReplayableMmuFault>,
    /// Last repeating `PFIFO_INTR_SCHED_ERROR` code (`0x0c`/`0x0d`) observed across IRQ passes.
    pub pfifo_last_sched_err: u8,
    /// Consecutive IRQ passes observing `pfifo_last_sched_err` without intervening
    /// non-`SCHED_ERROR` PFIFO progress (clamped to `0..=63`).
    pub pfifo_sched_err_streak: u8,
    /// `true` once the current repeating `SCHED_ERROR` streak has recorded its single Xid 8
    /// RC escalation into the fatal-fault sink.
    pub pfifo_sched_err_rc_sent: bool,
    /// `true` when `PMC_BIT_PFIFO` was quarantined specifically by the repeating
    /// `PFIFO_INTR_SCHED_ERROR` (`0x0c`/`0x0d`) breaker (distinct from unrelated I/O
    /// retry-exhaustion quarantines, which recovery refreshes must still probe and clear).
    pub pfifo_sched_err_quarantined: bool,
}

impl StormGuardedServicer {
    pub const fn new(initial_mask: u32) -> Self {
        Self {
            active_mask: initial_mask,
            stuck_mask: 0,
            total_serviced: 0,
            pfifo_left: 0,
            pgraph_fifo_restore_pending: false,
            hub_paused_for_capacity: false,
            quarantined_hub_fault: None,
            pfifo_last_sched_err: 0,
            pfifo_sched_err_streak: 0,
            pfifo_sched_err_rc_sent: false,
            pfifo_sched_err_quarantined: false,
        }
    }

    /// Packs `(pfifo_last_sched_err, pfifo_sched_err_streak, pfifo_sched_err_rc_sent,
    /// pfifo_sched_err_quarantined)` into a single `u16` for lock-free atomic persistence
    /// across IRQ callbacks.
    #[inline]
    pub const fn packed_sched_err_state(&self) -> u16 {
        let low = (self.pfifo_sched_err_streak & SCHED_ERR_STREAK_MASK)
            | if self.pfifo_sched_err_quarantined {
                SCHED_ERR_QUARANTINED_BIT
            } else {
                0
            }
            | if self.pfifo_sched_err_rc_sent {
                SCHED_ERR_RC_SENT_BIT
            } else {
                0
            };
        ((self.pfifo_last_sched_err as u16) << 8) | (low as u16)
    }

    /// Unpacks `(pfifo_last_sched_err, pfifo_sched_err_streak, pfifo_sched_err_rc_sent,
    /// pfifo_sched_err_quarantined)` previously produced by [`Self::packed_sched_err_state`].
    #[inline]
    pub const fn unpack_sched_err_state(packed: u16) -> (u8, u8, bool, bool) {
        let code = (packed >> 8) as u8;
        let low = (packed & 0xff) as u8;
        (
            code,
            low & SCHED_ERR_STREAK_MASK,
            (low & SCHED_ERR_RC_SENT_BIT) != 0,
            (low & SCHED_ERR_QUARANTINED_BIT) != 0,
        )
    }

    #[inline]
    fn reset_pfifo_sched_err_streak(&mut self) {
        self.pfifo_last_sched_err = 0;
        self.pfifo_sched_err_streak = 0;
        self.pfifo_sched_err_rc_sent = false;
        self.pfifo_sched_err_quarantined = false;
    }

    #[inline]
    fn note_pfifo_non_sched_progress(&mut self, outcome: &mut ServiceOutcome) {
        self.reset_pfifo_sched_err_streak();
        outcome.pfifo_sched_err_counted = false;
    }

    /// Copies the 4-field repeating `PFIFO_INTR_SCHED_ERROR` state
    /// (`pfifo_last_sched_err`, `pfifo_sched_err_streak`, `pfifo_sched_err_rc_sent`,
    /// `pfifo_sched_err_quarantined`) from `src` across servicer refresh/retry paths.
    #[inline]
    pub fn copy_pfifo_sched_err_state_from(&mut self, src: &Self) {
        self.pfifo_last_sched_err = src.pfifo_last_sched_err;
        self.pfifo_sched_err_streak = src.pfifo_sched_err_streak;
        self.pfifo_sched_err_rc_sent = src.pfifo_sched_err_rc_sent;
        self.pfifo_sched_err_quarantined = src.pfifo_sched_err_quarantined;
    }

    fn record_pfifo_ctxsw_timeout(
        current_ctx: u32,
        outcome: &mut ServiceOutcome,
        sink: &mut impl FatalFaultSink,
    ) {
        let summary = PgraphExceptionSummary {
            current_ctx,
            ..PgraphExceptionSummary::default()
        };
        if outcome.fatal_xid == 0 {
            outcome.fatal_xid = XID_FIFO_CTXSW_TIMEOUT;
            outcome.fatal_inst_ptr = summary.faulting_inst_ptr().unwrap_or(0);
        }
        sink.record(summary, XID_FIFO_CTXSW_TIMEOUT);
    }

    /// Updates repeating `PFIFO_INTR_SCHED_ERROR` (`0x0c` / `0x0d`) streak state at the
    /// exact point `PFIFO_INTR_0` acknowledges an iteration, so early I/O errors later in
    /// the pass preserve acknowledged progress without recounting `ServiceOutcome`.
    /// Advances the same-code streak at most once per logical IRQ (`outcome.pfifo_sched_err_counted`),
    /// preventing a multi-iteration drain burst inside a single IRQ from reaching cross-IRQ
    /// thresholds prematurely.
    fn account_acknowledged_pfifo(
        &mut self,
        io: &mut impl RegisterIo,
        outcome: &mut ServiceOutcome,
        sink: &mut impl FatalFaultSink,
        acct_fifo: u32,
        sched_err_word: Option<u32>,
    ) {
        if acct_fifo == 0 {
            return;
        }
        // Any acknowledged non-SCHED_ERROR PFIFO progress (including within the same
        // pass/iteration as a repeating SCHED_ERROR) resets the repeating error streak.
        if (acct_fifo & !0x0000_0100) != 0 {
            self.note_pfifo_non_sched_progress(outcome);
            return;
        }
        let code = sched_err_word.map_or(0, |v| (v & 0xff) as u8);
        let repeating = code == PFIFO_SCHED_ERROR_NEW_RUNLIST as u8
            || code == PFIFO_SCHED_ERROR_RL_REQ_TIMEOUT as u8;
        if !repeating {
            self.note_pfifo_non_sched_progress(outcome);
            return;
        }
        if code != self.pfifo_last_sched_err {
            self.pfifo_last_sched_err = code;
            self.pfifo_sched_err_streak = 1;
            self.pfifo_sched_err_rc_sent = false;
            outcome.pfifo_sched_err_counted = true;
        } else if !outcome.pfifo_sched_err_counted {
            self.pfifo_sched_err_streak = self
                .pfifo_sched_err_streak
                .saturating_add(1)
                .min(SCHED_ERR_STREAK_MASK);
            outcome.pfifo_sched_err_counted = true;
        }
        // stock divergence SD-5148: escalate repeating 0x0c/0x0d once to Xid 8 at streak 4
        // using a valid `FECS_CURRENT_CTX` (bit 31 VALID + non-zero instance pointer) as a
        // candidate hint; downstream RC recovery (`rmapi_node::unproven_ctxsw_timeout` ->
        // `gr_ctxsw_timeout_confirmed` / `gr_switch_is_stuck_on`) verifies `NV_PFIFO_ENGINE_STATUS`
        // before tearing down any resident graphics TSG so unrelated healthy channels are spared.
        if self.pfifo_sched_err_streak >= PFIFO_REPEAT_SCHED_ERR_RC_THRESHOLD
            && !self.pfifo_sched_err_rc_sent
            && sink.can_accept()
            && let Ok(Some(cur_ctx)) = read_non_pri_fault(io, FECS_CURRENT_CTX)
            && (PgraphExceptionSummary {
                current_ctx: cur_ctx,
                ..PgraphExceptionSummary::default()
            })
            .faulting_inst_ptr()
            .is_some()
        {
            Self::record_pfifo_ctxsw_timeout(cur_ctx, outcome, sink);
            self.pfifo_sched_err_rc_sent = true;
        }
    }

    /// The same service without `pfifo_left`. On a GV100 the non-stall interrupt acknowledges
    /// [`PFIFO_INTR_0_CHANNEL_INTR`] and posts its event. Stock's stall service (`_nv028265rm`) leaves that bit only
    /// because `0x2140` does not enable it.
    pub const fn leaving_pfifo(self, pfifo_left: u32) -> Self {
        Self { pfifo_left, ..self }
    }

    /// Re-enables GV100 HUB non-replayable fault delivery after a capacity-driven pause
    /// (`hub_paused_for_capacity`), restoring `PMC_BIT_HUB` into `active_mask` if HUB is
    /// not permanently quarantined in `stuck_mask`. The caller is responsible for re-arming
    /// `PMC_INTR_EN_SET_0` (for example via `live_irq_unmask` after quiesce).
    pub fn resume_hub_after_capacity(
        &mut self,
        io: &mut impl RegisterIo,
    ) -> Result<bool, NvStatus> {
        if !self.hub_paused_for_capacity || (self.stuck_mask & PMC_BIT_HUB) != 0 {
            self.hub_paused_for_capacity = false;
            return Ok(false);
        }
        io.write32(PFB_NISO_INTR_EN_SET, GV100_HUB_NON_REPLAYABLE_INTR_MASK)?;
        self.hub_paused_for_capacity = false;
        self.quarantined_hub_fault = None;
        self.active_mask |= PMC_BIT_HUB;
        Ok(true)
    }

    /// Masks all PMC stall and non-stall interrupts, flushes the write, and verifies the
    /// readback is zero: a remaining enable bit (or an unreadable `u32::MAX` word) fails
    /// closed with `NV_ERR_INVALID_STATE` (0x40) so callers do not bind/publish a mask
    /// that is not actually in effect.
    pub fn mask_all(io: &mut impl RegisterIo) -> Result<(), NvStatus> {
        io.write32(PMC_INTR_EN_CLEAR_0, u32::MAX)?;
        io.write32(PMC_INTR_EN_CLEAR_1, u32::MAX)?;
        if io.read32(PMC_INTR_EN_0)? != 0 || io.read32(PMC_INTR_EN_1)? != 0 {
            return Err(NvStatus(0x40));
        }
        Ok(())
    }

    /// Clears only `mask` in the stall enable bank (`NV_PMC_INTR_EN_CLEAR_0 = 0x180`),
    /// flushes `NV_PMC_INTR_EN_0`, and verifies all `mask` bits read back clear (and that
    /// the readback is not a PRI fault word such as `u32::MAX` or `0xbad*`), preserving
    /// unrelated stall bits and the non-stall enable bank (`0x184`).
    pub fn mask_stall(io: &mut impl RegisterIo, mask: u32) -> Result<(), NvStatus> {
        if mask != 0 {
            io.write32(PMC_INTR_EN_CLEAR_0, mask)?;
        }
        let en = io.read32(PMC_INTR_EN_0)?;
        if is_pri_fault_word(en) || (en & mask) != 0 {
            return Err(NvStatus(0x40));
        }
        Ok(())
    }

    /// Hardirq top-half: checks `NV_PMC_INTR_0 & active_mask`; if non-zero, masks
    /// `active_mask` in `0x180`, flushes `0x140`, and returns `true` to wake thread.
    /// If the clear write succeeds after confirming a pending managed interrupt, an
    /// uncertain post-write `0x140` readback retries the clear once and wakes the IRQ
    /// thread for bounded recovery rather than dropping the wake with sources masked.
    pub fn top_half(&self, io: &mut impl RegisterIo) -> Result<bool, NvStatus> {
        self.top_half_with_status(io).map(|(wake, _)| wake)
    }

    /// Also returns the raw stall status sampled by the top half, if it read the register.
    pub fn top_half_with_status(
        &self,
        io: &mut impl RegisterIo,
    ) -> Result<(bool, Option<u32>), NvStatus> {
        if self.active_mask == 0 {
            return Ok((false, None));
        }
        let intr = io.read32(PMC_INTR_0)?;
        if is_pri_fault_word(intr) {
            return Err(NvStatus(0x40));
        }
        if (intr & self.active_mask) == 0 {
            return Ok((false, Some(intr)));
        }
        io.write32(PMC_INTR_EN_CLEAR_0, self.active_mask)?;
        match io.read32(PMC_INTR_EN_0) {
            Ok(en) if !is_pri_fault_word(en) && (en & self.active_mask) == 0 => {
                Ok((true, Some(intr)))
            }
            _ => {
                let _ = io.write32(PMC_INTR_EN_CLEAR_0, self.active_mask);
                let _ = io.read32(PMC_INTR_EN_0);
                Ok((true, Some(intr)))
            }
        }
    }

    /// Bottom-half threaded service with mandatory post-service storm breaker:
    /// services PFIFO (`0x2100`/`0x2a00`) and PGRAPH (`0x400100` + SW methods),
    /// then verifies `NV_PMC_INTR_0 & active_mask` cleared before re-arming `XVE_EOI` + `0x160`.
    pub fn thread_service(&mut self, io: &mut impl RegisterIo) -> Result<ServiceOutcome, NvStatus> {
        let mut outcome = ServiceOutcome::default();
        self.thread_service_into(io, &mut outcome)?;
        Ok(outcome)
    }

    #[inline]
    const fn is_pure_pgraph_exception_or_sw(bits: u32) -> bool {
        (bits & PGRAPH_INTR_EXCEPTION) != 0
            && (bits & !(PGRAPH_INTR_EXCEPTION | PGRAPH_INTR_SW_METHOD)) == 0
    }

    /// Turns the access of the front end to the FIFO on, if it is off. An unread word is not written
    /// back. The last attempt then only names the register for the log, because a failure there would
    /// turn the interrupt of the whole GPU off. The next service pass tries again; after the interrupt
    /// thread's last attempt the RC worker is asked for that pass.
    fn restore_pgraph_fifo(
        &mut self,
        io: &mut impl RegisterIo,
        outcome: &mut ServiceOutcome,
    ) -> Result<(), NvStatus> {
        self.pgraph_fifo_restore_pending = true;
        let ctl = match io.read32(PGRAPH_FIFO) {
            Ok(ctl) if !is_pri_fault_word(ctl) => ctl,
            _ if outcome.last_attempt => {
                outcome.pgraph_unread = PGRAPH_FIFO;
                return Ok(());
            }
            Ok(_) => return Err(NvStatus(0x40)),
            Err(status) => return Err(status),
        };
        if (ctl & 1) == 0 {
            io.write32(PGRAPH_FIFO, ctl | 1)?;
        }
        self.pgraph_fifo_restore_pending = false;
        Ok(())
    }

    /// `PGRAPH_INTR` answered with a PRI fault word, as during a reset of GR0. The last attempt does not
    /// fail for it: if `PMC_INTR_0` still shows PGRAPH, the storm breaker turns only that source off, and
    /// PFIFO stays on. All ones is a GPU that does not answer, which stays a failure.
    fn unread_pgraph_intr(outcome: &mut ServiceOutcome, word: u32) -> Result<(), NvStatus> {
        if word == u32::MAX || !outcome.last_attempt {
            return Err(NvStatus(0x40));
        }
        outcome.pgraph_unread = PGRAPH_INTR;
        Ok(())
    }

    /// Drains pending `PGRAPH_INTR` bits using at most `*budget` passes. Returns
    /// `Ok((drained, deferred, last_real_ex))` where `drained` is `true` when `PGRAPH_INTR`
    /// read `0` before exhausting budget, `deferred` is `true` when draining stopped BEFORE
    /// clearing a pending `PGRAPH_INTR_EXCEPTION` due to sink backpressure, and `last_real_ex`
    /// records whether the final budgeted pass serviced a real `PGRAPH_INTR_EXCEPTION`.
    fn drain_pgraph_intr(
        &mut self,
        io: &mut impl RegisterIo,
        outcome: &mut ServiceOutcome,
        sink: &mut impl FatalFaultSink,
        budget: &mut u8,
    ) -> Result<(bool, bool, bool), NvStatus> {
        // Only a read of zero proves completion. Keep the flag on deferral,
        // the iteration cap or I/O error, even if a later drain succeeds.
        let mut incomplete = core::mem::replace(&mut outcome.pgraph_incomplete, true);
        let mut last_gr_intr = 0u32;
        let mut last_serviced_real_exception = false;
        while *budget != 0 {
            let gr_intr = io.read32(PGRAPH_INTR)?;
            if gr_intr == 0 {
                // An earlier attempt or pass can have cleared the error and failed before it turned
                // the front end on. While an exception is pending, that waits for its acknowledge.
                if self.pgraph_fifo_restore_pending {
                    self.restore_pgraph_fifo(io, outcome)?;
                }
                outcome.pgraph_incomplete = incomplete;
                return Ok((true, false, false));
            }
            if is_pri_fault_word(gr_intr) {
                Self::unread_pgraph_intr(outcome, gr_intr)?;
                return Ok((false, false, false));
            }
            if (gr_intr & PGRAPH_INTR_EXCEPTION) != 0 && !sink.can_accept() {
                return Ok((false, true, false));
            }
            *budget -= 1;
            last_gr_intr = gr_intr;
            last_serviced_real_exception = false;
            outcome.pgraph_serviced |= gr_intr;
            if (gr_intr & PGRAPH_INTR_SW_METHOD) != 0 {
                let trap_addr = io.read32(PGRAPH_TRAPPED_ADDR)?;
                let trap_data = io.read32(PGRAPH_TRAPPED_DATA_LO)?;
                let ctl = io.read32(PGRAPH_FIFO)?;
                if is_pri_fault_word(ctl) {
                    incomplete = true;
                } else {
                    io.write32(PGRAPH_FIFO, ctl | 0x1_0000)?;
                    self.pgraph_fifo_restore_pending = true;
                }
                if is_pri_fault_word(trap_addr) {
                    incomplete = true;
                } else {
                    let class = gv100_trapped_class(io, trap_addr);
                    let method = trap_addr & 0x3ffc;
                    let served = serve_gv100_sw_method(io, trap_addr, trap_data, class)?;
                    match method {
                        _ if served.is_some() => incomplete |= served == Some(false),
                        0x023c => match trap_data & 3 {
                            1 => {
                                let v = io.read32(PGRAPH_SW_023C_REG)?;
                                io.write32(PGRAPH_SW_023C_REG, v & !0x0200_0000)?;
                            }
                            2 => {
                                let v = io.read32(PGRAPH_SW_023C_REG)?;
                                io.write32(PGRAPH_SW_023C_REG, v | 0x0200_0000)?;
                            }
                            _ => incomplete = true,
                        },
                        0x0238 => {
                            let mut v = io.read32(PGRAPH_SW_0238_0250_REG)?;
                            if (trap_data & 2) != 0 {
                                v |= 0x20;
                            } else {
                                v &= !0x20;
                            }
                            if (trap_data & 4) != 0 {
                                v |= 0x400;
                            } else {
                                v &= !0x400;
                            }
                            io.write32(PGRAPH_SW_0238_0250_REG, v)?;
                        }
                        0x0250 => {
                            let v = io.read32(PGRAPH_SW_0238_0250_REG)?;
                            let next = if (trap_data & 1) != 0 {
                                v | 0x1000_0000
                            } else {
                                v & !0x1000_0000
                            };
                            io.write32(PGRAPH_SW_0238_0250_REG, next)?;
                        }
                        _ => incomplete = true,
                    }
                }
                io.write32(PGRAPH_INTR, PGRAPH_INTR_SW_METHOD)?;
                outcome.sw_methods_serviced = outcome.sw_methods_serviced.saturating_add(1);
            }
            if (gr_intr & PGRAPH_INTR_EXCEPTION) != 0 {
                // The sweep can clear the error, so that the next attempt finds no interrupt.
                self.pgraph_fifo_restore_pending = true;
                let mut summary = PgraphExceptionSummary::default();
                let retry = |_| !outcome.last_attempt;
                let clear_res = clear_pgraph_exceptions_capturing(io, false, &retry, &mut summary);
                let old = core::mem::take(&mut outcome.pgraph_unread_is_old);
                if old || summary.unread != 0 {
                    outcome.pgraph_unread = summary.unread;
                }
                // Forward captured telemetry and fatal fault BEFORE propagating any
                // clear-write error so an earlier ESR clear cannot lose the fault record.
                outcome.pgraph_exception |= summary.exception;
                outcome.pgraph_sm_global_esr |= summary.sm_global_esr;
                merge_gpc_detail(
                    &mut outcome.pgraph_exception_detail,
                    &mut outcome.pgraph_exception_detail_valid,
                    &mut outcome.pgraph_exception_detail_fatal,
                    &summary,
                );
                if outcome.pgraph_warp_esr == 0 && summary.warp_esr != 0 {
                    outcome.pgraph_warp_esr = summary.warp_esr;
                }
                if summary.exception != 0 {
                    last_serviced_real_exception = true;
                }
                if let Some(xid) = summary.fatal_xid_code() {
                    if outcome.fatal_xid == 0 {
                        outcome.fatal_xid = xid;
                    }
                    if outcome.fatal_inst_ptr == 0 {
                        if let Some(inst_ptr) = summary.faulting_inst_ptr() {
                            outcome.fatal_inst_ptr = inst_ptr;
                        }
                    }
                    sink.record(summary, xid);
                }
                clear_res.map_err(PgraphClearPhaseError::status)?;
            }
            let other = gr_intr & !PGRAPH_INTR_SW_METHOD;
            if other != 0 {
                self.pgraph_fifo_restore_pending = true;
                io.write32(PGRAPH_INTR, other)?;
            }
            self.restore_pgraph_fifo(io, outcome)?;
        }
        let tail = io.read32(PGRAPH_INTR)?;
        if is_pri_fault_word(tail) {
            Self::unread_pgraph_intr(outcome, tail)?;
            return Ok((false, false, false));
        }
        if tail == 0 {
            outcome.pgraph_incomplete = incomplete;
            return Ok((true, false, false));
        }
        let last_real_ex =
            Self::is_pure_pgraph_exception_or_sw(last_gr_intr) && last_serviced_real_exception;
        Ok((false, false, last_real_ex))
    }

    fn drain_pfifo_intr(
        &mut self,
        io: &mut impl RegisterIo,
        outcome: &mut ServiceOutcome,
        sink: &mut impl FatalFaultSink,
        budget: &mut u8,
    ) -> Result<(bool, bool), NvStatus> {
        let mut drained = false;
        let mut deferred_for_batch = false;
        while *budget != 0 {
            let Some(raw_fifo) = read_non_pri_fault(io, PFIFO_INTR_0)? else {
                // SD-80: persistent PRI fault leaves PFIFO undrained for isolated quarantine.
                return Ok((false, deferred_for_batch));
            };
            let fifo = raw_fifo & !self.pfifo_left;
            if fifo == 0 {
                drained = true;
                break;
            }
            *budget -= 1;
            let mut unserviced_fifo = 0u32;
            let mut non_sched_leaf_serviced = false;
            if (fifo & PFIFO_INTR_0_RUNLIST_EVENT) != 0 {
                match read_non_pri_fault(io, PFIFO_INTR_RUNLIST)? {
                    None => unserviced_fifo |= PFIFO_INTR_0_RUNLIST_EVENT,
                    Some(0) => {}
                    Some(rl_evt) => {
                        io.write32(PFIFO_INTR_RUNLIST, rl_evt)?;
                        // Reset repeating SCHED_ERROR streak immediately once the
                        // runlist leaf acknowledgement succeeds, before any later
                        // register read in this iteration can fail.
                        non_sched_leaf_serviced = true;
                        self.note_pfifo_non_sched_progress(outcome);
                    }
                }
            }
            let mut defer_pbdma = false;
            let mut pbdma_incomplete = false;
            if (fifo & PFIFO_INTR_0_PBDMA_INTR) != 0 {
                if let Some(pbdma_ids) = read_non_pri_fault(io, PFIFO_INTR_PBDMA_ID)? {
                    let mut pbdma_unreadable = false;
                    let mut rem = pbdma_ids & ((1u32 << GV100_PBDMA_COUNT) - 1);
                    while rem != 0 {
                        let p = rem.trailing_zeros();
                        rem &= !(1u32 << p);
                        let prev_acked = outcome.pbdma_acked_mask;
                        outcome.pbdma_acked_mask &= !(1u32 << p);
                        let step_res = service_pbdma_intr_with_sink(io, p, outcome, sink, true);
                        let this_acked = (outcome.pbdma_acked_mask & (1u32 << p)) != 0;
                        outcome.pbdma_acked_mask |= prev_acked;
                        if this_acked {
                            // Preserve completed PBDMA leaf progress immediately
                            // before any later PBDMA/SCHED write or read error returns.
                            non_sched_leaf_serviced = true;
                            self.note_pfifo_non_sched_progress(outcome);
                        }
                        let step = step_res?;
                        match step {
                            PbdmaServiceStep::Serviced => {}
                            PbdmaServiceStep::DeferredForSink => {
                                defer_pbdma = true;
                                deferred_for_batch = true;
                                break;
                            }
                            PbdmaServiceStep::DeviceIncomplete => {
                                pbdma_incomplete = true;
                            }
                            PbdmaServiceStep::UnreadableBank => {
                                pbdma_unreadable = true;
                            }
                        }
                    }
                    if pbdma_unreadable {
                        unserviced_fifo |= PFIFO_INTR_0_PBDMA_INTR;
                    }
                } else {
                    unserviced_fifo |= PFIFO_INTR_0_PBDMA_INTR;
                }
            }
            if (fifo & 0x0000_0001) != 0
                && read_pfifo_detail(io, PFIFO_INTR_BIND_ERROR, &mut outcome.pfifo_bind_error)?
            {
                unserviced_fifo |= 0x0000_0001;
            }
            let mut defer_sched_bit = false;
            let mut sched_err_word: Option<u32> = None;
            if (fifo & 0x0000_0100) != 0 {
                let sched_err = read_non_pri_fault(io, PFIFO_INTR_SCHED_ERROR)?;
                match sched_err {
                    Some(v) => {
                        outcome.pfifo_sched_error = v;
                        sched_err_word = Some(v);
                    }
                    None => unserviced_fifo |= 0x0000_0100,
                }
                if sched_err.is_some_and(|v| (v & 0xff) == PFIFO_SCHED_ERROR_CTXSW_TIMEOUT) {
                    if !sink.can_accept() {
                        defer_sched_bit = true;
                        unserviced_fifo |= 0x0000_0100;
                        deferred_for_batch = true;
                    } else {
                        let current_ctx = read_non_pri_fault(io, FECS_CURRENT_CTX)?.unwrap_or(0);
                        Self::record_pfifo_ctxsw_timeout(current_ctx, outcome, sink);
                    }
                }
            }
            if (fifo & 0x0001_0000) != 0
                && read_pfifo_detail(io, PFIFO_INTR_CHSW_ERROR, &mut outcome.pfifo_chsw_error)?
            {
                unserviced_fifo |= 0x0001_0000;
            }
            if (fifo & 0x0100_0000) != 0
                && read_pfifo_detail(io, PFIFO_INTR_LB_ERROR, &mut outcome.pfifo_lb_error)?
            {
                unserviced_fifo |= 0x0100_0000;
            }
            let other_fifo =
                fifo & !(PFIFO_INTR_0_RUNLIST_EVENT | PFIFO_INTR_0_PBDMA_INTR | unserviced_fifo);
            if other_fifo != 0 {
                io.write32(PFIFO_INTR_0, other_fifo)?;
            }
            let mut serviced_fifo = fifo & !unserviced_fifo;
            if pbdma_incomplete {
                serviced_fifo &= !PFIFO_INTR_0_PBDMA_INTR;
            }
            outcome.pfifo_serviced |= serviced_fifo;
            let acct_fifo = if defer_pbdma {
                serviced_fifo & !PFIFO_INTR_0_PBDMA_INTR
            } else {
                serviced_fifo
            };
            if non_sched_leaf_serviced {
                self.note_pfifo_non_sched_progress(outcome);
            } else {
                self.account_acknowledged_pfifo(io, outcome, sink, acct_fifo, sched_err_word);
            }
            if pbdma_incomplete {
                // Report unreadable/incomplete PBDMA device service as a PFIFO error
                // so the storm breaker does not classify PFIFO as stuck while the
                // enclosing servicer still continues independent PGRAPH work.
                return Err(NvStatus(0x40));
            }
            if defer_sched_bit || defer_pbdma || unserviced_fifo != 0 {
                break;
            }
        }
        if !drained && !deferred_for_batch {
            if let Some(tail) = read_non_pri_fault(io, PFIFO_INTR_0)?
                && (tail & !self.pfifo_left) == 0
            {
                drained = true;
            }
        }
        Ok((drained, deferred_for_batch))
    }

    #[inline]
    fn tag_err<T>(
        res: Result<T, NvStatus>,
        outcome: &mut ServiceOutcome,
        mask: u32,
    ) -> Result<T, NvStatus> {
        if res.is_err() {
            outcome.error_source_mask |= mask;
        }
        res
    }

    fn read_remaining_pmc(io: &mut impl RegisterIo, active_mask: u32) -> Result<u32, NvStatus> {
        let raw = io.read32(PMC_INTR_0)?;
        if is_pri_fault_word(raw) {
            return Err(NvStatus(0x40));
        }
        Ok(raw & active_mask)
    }

    fn evaluate_remaining_pfifo(
        &mut self,
        io: &mut impl RegisterIo,
        outcome: &mut ServiceOutcome,
        sink: &mut impl FatalFaultSink,
        remaining: &mut u32,
        pfifo_drained: &mut bool,
        pfifo_deferred_for_batch: &mut bool,
        pfifo_budget: &mut u8,
    ) -> Result<(), NvStatus> {
        while (*remaining & PMC_BIT_PFIFO) != 0 {
            if *pfifo_deferred_for_batch {
                *remaining &= !PMC_BIT_PFIFO;
                return Ok(());
            }
            if !*pfifo_drained {
                break;
            }
            let Some(raw_fresh) =
                Self::tag_err(read_non_pri_fault(io, PFIFO_INTR_0), outcome, PMC_BIT_PFIFO)?
            else {
                // SD-80: persistent PRI fault leaves PFIFO in `remaining` for isolated quarantine.
                break;
            };
            let fresh_fifo = raw_fresh & !self.pfifo_left;
            if fresh_fifo == 0 || *pfifo_budget == 0 {
                break;
            }
            let (drained2, deferred2) = Self::tag_err(
                self.drain_pfifo_intr(io, outcome, sink, pfifo_budget),
                outcome,
                PMC_BIT_PFIFO,
            )?;
            *pfifo_drained = drained2;
            *pfifo_deferred_for_batch = deferred2;
            *remaining = Self::tag_err(
                Self::read_remaining_pmc(io, self.active_mask),
                outcome,
                self.active_mask,
            )?;
        }
        Ok(())
    }

    /// Accumulates serviced interrupt and exception telemetry into `outcome` as each source is
    /// cleared so callers retrying a transient `XVE_EOI` / rearm error keep telemetry for
    /// exceptions already cleared on an earlier attempt.
    pub fn thread_service_into(
        &mut self,
        io: &mut impl RegisterIo,
        outcome: &mut ServiceOutcome,
    ) -> Result<(), NvStatus> {
        let mut noop = ();
        self.thread_service_into_with_sink(io, outcome, &mut noop)
    }

    /// Variant of [`Self::thread_service_into`] that forwards every fatal PGRAPH
    /// exception cleared during the pass into `sink` and stops BEFORE clearing an
    /// exception if `sink.can_accept()` returns `false` (leaving it pending for the
    /// next IRQ pass without quarantining `PMC_BIT_PGRAPH`).
    pub fn thread_service_into_with_sink(
        &mut self,
        io: &mut impl RegisterIo,
        outcome: &mut ServiceOutcome,
        sink: &mut impl FatalFaultSink,
    ) -> Result<(), NvStatus> {
        self.thread_service_inner(io, outcome, sink, true)
    }

    /// Drains and storm-quarantines managed sources like [`Self::thread_service_into_with_sink`],
    /// but leaves `PMC_INTR_EN_0` masked (skipping `XVE_EOI` and `PMC_INTR_EN_SET_0`) so
    /// callers can bind and arm the Linux IRQ owner before unmasking hardware sources.
    pub fn thread_service_masked_into_with_sink(
        &mut self,
        io: &mut impl RegisterIo,
        outcome: &mut ServiceOutcome,
        sink: &mut impl FatalFaultSink,
    ) -> Result<(), NvStatus> {
        self.thread_service_inner(io, outcome, sink, false)
    }

    fn thread_service_inner<I: RegisterIo>(
        &mut self,
        io: &mut I,
        outcome: &mut ServiceOutcome,
        sink: &mut impl FatalFaultSink,
        reenable: bool,
    ) -> Result<(), NvStatus> {
        outcome.error_source_mask = 0;
        outcome.pgraph_unread_is_old = outcome.pgraph_unread != 0;
        if reenable && self.active_mask != 0 {
            let en = Self::tag_err(io.read32(PMC_INTR_EN_0), outcome, self.active_mask)?;
            if is_pri_fault_word(en) || (en & self.active_mask) != 0 {
                Self::tag_err(
                    Self::mask_stall(io, self.active_mask),
                    outcome,
                    self.active_mask,
                )?;
            }
        }
        let mut pfifo_budget = MAX_PFIFO_DRAIN_PASSES;
        let mut pfifo_err: Option<NvStatus> = None;
        let (mut pfifo_drained, mut pfifo_deferred_for_batch) =
            if (self.active_mask & PMC_BIT_PFIFO) != 0 {
                match Self::tag_err(
                    self.drain_pfifo_intr(io, outcome, sink, &mut pfifo_budget),
                    outcome,
                    PMC_BIT_PFIFO,
                ) {
                    Ok(v) => v,
                    Err(e) => {
                        pfifo_err = Some(e);
                        (false, false)
                    }
                }
            } else {
                (false, false)
            };

        let mut pgraph_budget = MAX_PFIFO_DRAIN_PASSES;
        let (mut pgraph_drained, mut pgraph_deferred_for_batch, _) =
            if (self.active_mask & PMC_BIT_PGRAPH) != 0 {
                Self::tag_err(
                    self.drain_pgraph_intr(io, outcome, sink, &mut pgraph_budget),
                    outcome,
                    PMC_BIT_PGRAPH,
                )?
            } else {
                (false, false, false)
            };
        let mut ever_drained_pgraph = pgraph_drained;
        let mut pgraph_recheck_budget_ex = false;

        if (self.active_mask & PMC_BIT_PMU) != 0 {
            let pmu_intr = Self::tag_err(io.read32(PPWR_FALCON_IRQSTAT), outcome, PMC_BIT_PMU)?;
            if pmu_intr != 0 {
                Self::tag_err(
                    io.write32(PPWR_FALCON_IRQSCLR, pmu_intr),
                    outcome,
                    PMC_BIT_PMU,
                )?;
            }
        }

        if (self.active_mask & PMC_BIT_THERM) != 0 {
            let therm_intr = Self::tag_err(io.read32(THERM_INTR_0), outcome, PMC_BIT_THERM)?;
            if therm_intr != 0 {
                Self::tag_err(io.write32(THERM_INTR_0, therm_intr), outcome, PMC_BIT_THERM)?;
            }
        }

        let mut hub_deferred_for_batch = false;
        let mut hub_paused_for_capacity = false;
        let mut hub_stuck_latch = false;
        let mut hub_io_failed = false;
        let mut hub_last_fault: Option<NonReplayableMmuFault> = self.quarantined_hub_fault;
        if (self.active_mask & PMC_BIT_HUB) != 0 {
            match io.read32(PFB_NISO_INTR).and_then(|hub_intr| {
                if !is_pri_fault_word(hub_intr) {
                    io.defer_replayable_fault_irq(Some(hub_intr))?;
                }
                Ok(hub_intr)
            }) {
                Err(_) => {
                    // Contain HUB register read failures (and PRI/bus-loss reads) to
                    // PMC_BIT_HUB so PFIFO and PGRAPH stall interrupts stay armed and serviceable.
                    hub_io_failed = true;
                }
                Ok(hub_intr) if is_pri_fault_word(hub_intr) => {
                    hub_io_failed = true;
                }
                Ok(hub_intr) if (hub_intr & GV100_HUB_NON_REPLAYABLE_INTR_MASK) != 0 => {
                    let non_rep_hub = hub_intr & GV100_HUB_NON_REPLAYABLE_INTR_MASK;
                    outcome.hub_intr_serviced |= non_rep_hub;
                    // Drain latched non-replayable / PRI MMU faults (`0x100e4c..0x100e60`,
                    // matching stock 580.178.04 `kgmmuServicePriFaults_GV100` when buffer 0 is
                    // disabled; stock divergence SD-2209). Check `sink.can_accept()` BEFORE
                    // W1C-clearing `VALID` or `PFB_NISO_INTR` so a full recovery ring leaves
                    // the fault latched while temporarily masking only `PMC_BIT_HUB` until
                    // capacity reopens (keeping PFIFO and PGRAPH enabled without spinning).
                    for _ in 0..8u8 {
                        match peek_non_replayable_mmu_fault(io) {
                            Err(_) => {
                                hub_io_failed = true;
                                if let Some(fault) = hub_last_fault {
                                    self.quarantined_hub_fault = Some(fault);
                                }
                                break;
                            }
                            Ok(None) => {
                                self.quarantined_hub_fault = None;
                                hub_last_fault = None;
                                break;
                            }
                            Ok(Some(fault)) => {
                                if hub_last_fault == Some(fault) {
                                    // Stuck VALID latch ignoring W1C: persist the confirmed stuck
                                    // fault identity immediately (before an independent source
                                    // error such as `pfifo_err` can return early) and stop so the
                                    // storm breaker quarantines PMC_BIT_HUB cleanly.
                                    self.quarantined_hub_fault = Some(fault);
                                    hub_stuck_latch = true;
                                    break;
                                }
                                // Confirming read observed a distinct fault, so any prior saved
                                // stuck-fault identity has transitioned off the latch.
                                self.quarantined_hub_fault = None;
                                if !sink.can_accept() {
                                    hub_last_fault = None;
                                    hub_paused_for_capacity = true;
                                    break;
                                }
                                if outcome.non_replayable_mmu_fault.is_none() {
                                    outcome.non_replayable_mmu_fault = Some(fault);
                                }
                                if outcome.fatal_xid == 0 {
                                    outcome.fatal_xid = XID_MMU_FAULT;
                                    outcome.fatal_inst_ptr = fault.inst_ptr;
                                }
                                // Record BEFORE clearing VALID in hardware and save `hub_last_fault`
                                // immediately so a failed W1C acknowledgement still records the
                                // accepted fault identity for quarantine deduplication.
                                sink.record_mmu_fault(fault, XID_MMU_FAULT);
                                hub_last_fault = Some(fault);
                                if ack_non_replayable_mmu_fault(io).is_err() {
                                    self.quarantined_hub_fault = Some(fault);
                                    hub_io_failed = true;
                                    break;
                                }
                            }
                        }
                    }
                    // If the 8-fault drain cap ended with a distinct fault still latched,
                    // keep HUB pending for the next IRQ pass instead of quarantining it.
                    if !hub_io_failed
                        && !hub_stuck_latch
                        && !hub_deferred_for_batch
                        && !hub_paused_for_capacity
                        && hub_last_fault.is_some()
                    {
                        match peek_non_replayable_mmu_fault(io) {
                            Err(_) => {
                                self.quarantined_hub_fault = hub_last_fault;
                                hub_io_failed = true;
                            }
                            Ok(Some(next)) if hub_last_fault != Some(next) => {
                                self.quarantined_hub_fault = None;
                                hub_deferred_for_batch = true;
                            }
                            Ok(Some(stuck)) => {
                                self.quarantined_hub_fault = Some(stuck);
                                hub_stuck_latch = true;
                            }
                            Ok(None) => {
                                self.quarantined_hub_fault = None;
                                hub_last_fault = None;
                            }
                        }
                    }
                    if !hub_io_failed && !hub_deferred_for_batch && !hub_paused_for_capacity {
                        if io.write32(PFB_NISO_INTR, non_rep_hub).is_err() {
                            hub_io_failed = true;
                        }
                    }
                }
                Ok(_) => {
                    if let Some(prev_stuck) = self.quarantined_hub_fault {
                        match peek_non_replayable_mmu_fault(io) {
                            Ok(Some(cur)) if cur == prev_stuck => {
                                hub_stuck_latch = true;
                            }
                            Ok(_) => {
                                self.quarantined_hub_fault = None;
                                hub_last_fault = None;
                            }
                            Err(_) => {
                                hub_io_failed = true;
                            }
                        }
                    }
                }
            }
        }

        if let Some(e) = pfifo_err {
            return Err(e);
        }

        // Storm breaker: any bit still asserted in NV_PMC_INTR_0 is quarantined out of
        // active_mask, EXCEPT a newly arrived PGRAPH SW-method trap (`PGRAPH_INTR == 0x10`),
        // a PGRAPH/PFIFO/HUB fault intentionally deferred for drain cap or paused while the
        // recovery ring has no capacity, a newly arrived distinct HUB fault, or a racing
        // PGRAPH/PFIFO interrupt arriving after its leaf drained to 0.
        let active_mask = self.active_mask;
        let resolve_hub_remaining = |io: &mut I, remaining: &mut u32, hub_io_failed: &mut bool| {
            if *hub_io_failed && (active_mask & PMC_BIT_HUB) != 0 {
                *remaining |= PMC_BIT_HUB;
                return;
            }
            if (*remaining & PMC_BIT_HUB) == 0 {
                return;
            }
            if hub_deferred_for_batch || hub_paused_for_capacity {
                *remaining &= !PMC_BIT_HUB;
                return;
            }
            if hub_stuck_latch {
                return;
            }
            // A queue-1 fault may have arrived since the first NISO read. Mask it
            // before deciding whether a different HUB source is still stuck.
            if io.defer_replayable_fault_irq(None).is_err() {
                *hub_io_failed = true;
                return;
            }
            // Retry a failed PMC read once, whether or not this call masked the queue-1
            // notification. If both samples fail, the HUB latch can still establish a fresh fault.
            let pmc = Self::read_remaining_pmc(io, active_mask);
            let pmc = if pmc.is_err() {
                Self::read_remaining_pmc(io, active_mask)
            } else {
                pmc
            };
            if let Ok(pmc) = pmc
                && (pmc & PMC_BIT_HUB) == 0
            {
                *remaining &= !PMC_BIT_HUB;
                return;
            }
            match peek_non_replayable_mmu_fault(io) {
                Ok(Some(fresh)) if hub_last_fault != Some(fresh) => {
                    *remaining &= !PMC_BIT_HUB;
                }
                Ok(_) => {}
                Err(_) => {
                    *hub_io_failed = true;
                }
            }
        };
        let mut remaining = Self::tag_err(
            Self::read_remaining_pmc(io, self.active_mask),
            outcome,
            self.active_mask,
        )?;
        let mut recheck_pfifo_err: Option<NvStatus> = None;
        loop {
            if recheck_pfifo_err.is_none()
                && let Err(e) = self.evaluate_remaining_pfifo(
                    io,
                    outcome,
                    sink,
                    &mut remaining,
                    &mut pfifo_drained,
                    &mut pfifo_deferred_for_batch,
                    &mut pfifo_budget,
                )
            {
                recheck_pfifo_err = Some(e);
            }
            resolve_hub_remaining(io, &mut remaining, &mut hub_io_failed);
            if (remaining & PMC_BIT_PGRAPH) != 0 {
                if pgraph_deferred_for_batch {
                    remaining &= !PMC_BIT_PGRAPH;
                } else {
                    let fresh_gr = Self::tag_err(io.read32(PGRAPH_INTR), outcome, PMC_BIT_PGRAPH)?;
                    if is_pri_fault_word(fresh_gr) {
                        let unread = Self::unread_pgraph_intr(outcome, fresh_gr);
                        Self::tag_err(unread, outcome, PMC_BIT_PGRAPH)?;
                        break;
                    }
                    let pure_ex = Self::is_pure_pgraph_exception_or_sw(fresh_gr);
                    if fresh_gr == PGRAPH_INTR_SW_METHOD
                        || ((fresh_gr & PGRAPH_INTR_EXCEPTION) != 0
                            && (!sink.can_accept()
                                || (pgraph_budget == 0
                                    && ever_drained_pgraph
                                    && (pgraph_drained || pgraph_recheck_budget_ex)
                                    && pure_ex)))
                    {
                        remaining &= !PMC_BIT_PGRAPH;
                    } else if fresh_gr != 0 && pgraph_drained && pgraph_budget != 0 {
                        let (drained2, deferred2, last_real_ex2) = Self::tag_err(
                            self.drain_pgraph_intr(io, outcome, sink, &mut pgraph_budget),
                            outcome,
                            PMC_BIT_PGRAPH,
                        )?;
                        pgraph_drained = drained2;
                        ever_drained_pgraph |= drained2;
                        pgraph_deferred_for_batch = deferred2;
                        pgraph_recheck_budget_ex = !drained2 && pgraph_budget == 0 && last_real_ex2;
                        remaining = Self::tag_err(
                            Self::read_remaining_pmc(io, self.active_mask),
                            outcome,
                            self.active_mask,
                        )?;
                        continue;
                    }
                }
            }
            break;
        }
        if let Some(e) = recheck_pfifo_err {
            return Err(e);
        }
        // stock divergence SD-5148: cross-IRQ repeating SCHED_ERROR quarantine once a
        // repeating error counted on this logical IRQ reaches streak 16 (and no unserviced
        // PBDMA/SCHED fault is deferred waiting on sink capacity), quarantining ONLY
        // `PMC_BIT_PFIFO` so independent sources (`PMC_BIT_PGRAPH`, `PMC_BIT_HUB`) stay
        // armed. Requiring `outcome.pfifo_sched_err_counted` ensures a quiet pass or
        // recovery probe with a carried streak >= 16 does not quarantine PFIFO without a
        // new repeating error.
        if (self.active_mask & PMC_BIT_PFIFO) != 0
            && !pfifo_deferred_for_batch
            && outcome.pfifo_sched_err_counted
            && self.pfifo_sched_err_streak >= PFIFO_REPEAT_SCHED_ERR_QUARANTINE_THRESHOLD
        {
            self.pfifo_sched_err_quarantined = true;
            remaining |= PMC_BIT_PFIFO;
        }
        if remaining != 0 {
            self.active_mask &= !remaining;
            self.stuck_mask |= remaining;
            if (remaining & PMC_BIT_HUB) != 0 {
                self.hub_paused_for_capacity = false;
                if let Some(stuck_fault) = hub_last_fault {
                    self.quarantined_hub_fault = Some(stuck_fault);
                }
                let _ = io.write32(PFB_NISO_INTR_EN_CLEAR, GV100_HUB_NON_REPLAYABLE_INTR_MASK);
            }
            Self::tag_err(Self::mask_stall(io, remaining), outcome, remaining)?;
        }
        if (hub_paused_for_capacity && (remaining & PMC_BIT_HUB) == 0)
            || self.hub_paused_for_capacity
        {
            // Suspend ONLY PMC_BIT_HUB while the deferred RC ring has no capacity so the
            // preserved VALID latch cannot cause a level-triggered IRQ spin storm; PFIFO
            // and PGRAPH remain enabled, and HUB is not quarantined in `stuck_mask`.
            // Re-issuing both mask clears whenever `self.hub_paused_for_capacity` is active
            // also ensures a retry after a partial hardware write finishes disabling HUB.
            self.active_mask &= !PMC_BIT_HUB;
            self.hub_paused_for_capacity = true;
            outcome.hub_paused_for_capacity = true;
            io.write32(PFB_NISO_INTR_EN_CLEAR, GV100_HUB_NON_REPLAYABLE_INTR_MASK)?;
            Self::tag_err(Self::mask_stall(io, PMC_BIT_HUB), outcome, PMC_BIT_HUB)?;
        }
        outcome.stuck_mask = self.stuck_mask;
        outcome.rearmed_mask = if reenable { self.active_mask } else { 0 };

        if reenable && self.active_mask != 0 {
            Self::tag_err(io.write32(XVE_EOI, 0), outcome, self.active_mask)?;
            Self::tag_err(
                io.write32(PMC_INTR_EN_SET_0, self.active_mask),
                outcome,
                self.active_mask,
            )?;
            let _ = io.read32(PMC_INTR_EN_0)?;
        }

        self.total_serviced = self.total_serviced.saturating_add(1);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::collections::BTreeMap;

    /// The broadcast registers of the SM ECC errors.
    const ECC_BROADCAST: [u32; SM_ECC_REGS] = [0x41_9b58, 0x41_9b6c, 0x41_9e24, 0x41_9e38];

    /// `TPC+0x64c` of a GV100, as measured on a Tesla V100: the register does not exist.
    const NO_REGISTER: u32 = 0xbadf_5040;

    struct FakeGpu {
        regs: BTreeMap<u32, u32>,
        stuck_pmc: u32,
        after_sw: std::collections::VecDeque<(u32, u32)>,
    }

    impl FakeGpu {
        fn new() -> Self {
            Self {
                regs: BTreeMap::new(),
                stuck_pmc: 0,
                after_sw: Default::default(),
            }
        }
        fn set(&mut self, reg: u32, val: u32) {
            self.regs.insert(reg, val);
        }
        fn get(&self, reg: u32) -> u32 {
            self.regs.get(&reg).copied().unwrap_or(0)
        }
    }

    /// What a register answers. A TPC exists if the test has set a register of it, else its
    /// registers answer `0xbadf1300`. Without a chip id the GPU is a GV100. A GPC exception word that is
    /// not set names the TPCs with an exception.
    fn answer(regs: &BTreeMap<u32, u32>, reg: u32) -> u32 {
        let gv100 = regs
            .get(&PMC_BOOT_0)
            .is_none_or(|boot0| boot0 >> 20 == 0x140);
        if gv100 && (0x50_4000..0x53_0000).contains(&reg) && reg & 0x47ff == 0x464c {
            return NO_REGISTER;
        }
        if let Some(&value) = regs.get(&reg) {
            return value;
        }
        if reg == PMC_BOOT_0 {
            return 0x1400_00a1;
        }
        if !(0x0050_0000..0x0053_0000).contains(&reg) {
            return 0;
        }
        let gpc = reg & !0x7fff;
        match reg & 0x7fff {
            GPC_EXCEPTION => (0..7)
                .filter(|tpc| {
                    regs.get(&(gpc + 0x4508 + tpc * 0x800))
                        .is_some_and(|&v| v != 0)
                })
                .fold(0, |named, tpc| named | (1 << (16 + tpc))),
            0x4000..0x7800 if regs.range(reg & !0x7ff..=reg | 0x7ff).next().is_none() => {
                0xbadf_1300
            }
            _ => 0,
        }
    }

    impl RegisterIo for FakeGpu {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            if offset == PMC_INTR_0 {
                let mut pmc = self.stuck_pmc;
                if self.get(PFIFO_INTR_0) != 0 {
                    pmc |= PMC_BIT_PFIFO;
                }
                if self.get(PGRAPH_INTR) != 0 {
                    pmc |= PMC_BIT_PGRAPH;
                }
                return Ok(pmc);
            }
            Ok(answer(&self.regs, offset))
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            match offset {
                PFIFO_INTR_0 | PFIFO_INTR_RUNLIST | PGRAPH_INTR | MMU_FAULT_STATUS => {
                    let cur = self.get(offset);
                    self.regs.insert(offset, cur & !value);
                    if offset == PGRAPH_INTR
                        && value == PGRAPH_INTR_SW_METHOD
                        && let Some((intr, addr)) = self.after_sw.pop_front()
                    {
                        self.set(PGRAPH_INTR, intr);
                        self.set(PGRAPH_TRAPPED_ADDR, addr);
                    }
                }
                PMC_INTR_EN_SET_0 => {
                    let cur = self.get(PMC_INTR_EN_0);
                    self.regs.insert(PMC_INTR_EN_0, cur | value);
                }
                PMC_INTR_EN_CLEAR_0 => {
                    let cur = self.get(PMC_INTR_EN_0);
                    self.regs.insert(PMC_INTR_EN_0, cur & !value);
                }
                _ => {
                    self.regs.insert(offset, value);
                }
            }
            Ok(())
        }
    }

    #[test]
    fn services_pgraph_sw_method_and_rearms_cleanly() {
        let mut gpu = FakeGpu::new();
        gpu.set(PGRAPH_INTR, 0x10);
        gpu.set(PGRAPH_TRAPPED_ADDR, 0x0250);
        gpu.set(PGRAPH_TRAPPED_DATA_LO, 1);
        gpu.set(PGRAPH_SW_0238_0250_REG, 0);

        let mut svc = StormGuardedServicer::new(PMC_BIT_PGRAPH);
        assert!(svc.top_half(&mut gpu).unwrap());
        let out = svc.thread_service(&mut gpu).unwrap();
        assert_eq!(out.sw_methods_serviced, 1);
        assert_eq!(out.stuck_mask, 0);
        assert_eq!(out.rearmed_mask, PMC_BIT_PGRAPH);
        assert!(!out.should_note_irq_serviced(true));
        assert!(out.should_note_irq_serviced(false));
        assert_eq!(gpu.get(PGRAPH_SW_0238_0250_REG), 0x1000_0000);
        assert_eq!(gpu.get(PMC_INTR_EN_0), PMC_BIT_PGRAPH);
    }

    #[test]
    fn irq_notes_keep_faults_and_mixed_service() {
        let mut out = ServiceOutcome::default();
        assert!(!out.should_note_irq_serviced(false));
        out.pgraph_serviced = PGRAPH_INTR_SW_METHOD;
        assert!(out.should_note_irq_serviced(true)); // No completed method yet.
        out.sw_methods_serviced = 1;
        for abnormal in [
            ServiceOutcome {
                stuck_mask: PMC_BIT_PGRAPH,
                ..out
            },
            ServiceOutcome {
                fatal_xid: XID_PBDMA_ERROR,
                ..out
            },
            ServiceOutcome {
                pfifo_serviced: PFIFO_INTR_0_PBDMA_INTR,
                ..out
            },
            ServiceOutcome {
                pfifo_bind_error: 0x1234,
                ..out
            },
            ServiceOutcome {
                pbdma_id_mask: 1,
                pbdma_intr0: PPBDMA_INTR_0_DEVICE,
                ..out
            },
            ServiceOutcome {
                pgraph_serviced: PGRAPH_INTR_SW_METHOD | PGRAPH_INTR_EXCEPTION,
                ..out
            },
        ] {
            assert!(abnormal.should_note_irq_serviced(true));
        }
    }

    #[test]
    fn unhandled_method_keeps_note_even_when_followed_by_a_handled_method() {
        // Unknown address, then a known address with an unmatched selector.
        for addr in [0x03fc, 0x023c] {
            let mut gpu = FakeGpu::new();
            gpu.set(PGRAPH_INTR, PGRAPH_INTR_SW_METHOD);
            gpu.set(PGRAPH_TRAPPED_ADDR, addr);
            gpu.after_sw.push_back((PGRAPH_INTR_SW_METHOD, 0x0250));
            let mut svc = StormGuardedServicer::new(PMC_BIT_PGRAPH);
            let out = svc.thread_service(&mut gpu).unwrap();
            assert_eq!(out.sw_methods_serviced, 2);
            assert_eq!(gpu.get(PGRAPH_INTR), 0);
            assert!(out.should_note_irq_serviced(true));
        }
    }

    #[test]
    fn capped_pgraph_drain_keeps_note_and_rearms_pending_method() {
        let mut gpu = FakeGpu::new();
        gpu.set(PGRAPH_INTR, PGRAPH_INTR_SW_METHOD);
        gpu.set(PGRAPH_TRAPPED_ADDR, 0x0250);
        gpu.after_sw.extend([(PGRAPH_INTR_SW_METHOD, 0x0250); 64]);
        let mut svc = StormGuardedServicer::new(PMC_BIT_PGRAPH);
        let mut out = svc.thread_service(&mut gpu).unwrap();
        assert_eq!(out.sw_methods_serviced, 64);
        assert_eq!(gpu.get(PGRAPH_INTR), PGRAPH_INTR_SW_METHOD);
        assert_eq!(out.rearmed_mask, PMC_BIT_PGRAPH);
        assert!(out.should_note_irq_serviced(true));
        svc.thread_service_into(&mut gpu, &mut out).unwrap();
        assert_eq!(out.sw_methods_serviced, 65);
        assert!(out.should_note_irq_serviced(true));
    }

    #[test]
    fn storm_breaker_quarantines_stuck_pfifo_bit_without_rearming() {
        let mut gpu = FakeGpu::new();
        // Simulate an unacknowledgeable PFIFO interrupt keeping PMC bit 8 stuck high!
        gpu.stuck_pmc = PMC_BIT_PFIFO;
        let mut svc = StormGuardedServicer::new(PMC_BIT_PFIFO | PMC_BIT_PGRAPH);
        assert!(svc.top_half(&mut gpu).unwrap());
        let out = svc.thread_service(&mut gpu).unwrap();
        assert_eq!(out.stuck_mask, PMC_BIT_PFIFO);
        assert_eq!(out.rearmed_mask, PMC_BIT_PGRAPH);
        assert_eq!(gpu.get(PMC_INTR_EN_0), PMC_BIT_PGRAPH);
        // Next top_half ignores the quarantined PFIFO bit completely -> zero storm!
        assert!(!svc.top_half(&mut gpu).unwrap());
    }

    #[test]
    fn fresh_sw_method_at_recheck_does_not_quarantine_pgraph() {
        struct RacingSwMethodGpu {
            base: FakeGpu,
            pgraph_reads: u32,
        }
        impl RegisterIo for RacingSwMethodGpu {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if offset == PGRAPH_INTR {
                    self.pgraph_reads += 1;
                    // Read 1: SW method #1 pending; Read 2: drained (0);
                    // Read 3 (during PMC_INTR_0 recheck): SW method #2 just arrived!
                    if self.pgraph_reads == 2 {
                        return Ok(0);
                    }
                    if self.pgraph_reads >= 3 {
                        self.base.set(PGRAPH_INTR, 0x10);
                    }
                } else if offset == PMC_INTR_0 && self.pgraph_reads >= 2 {
                    // SW method #2 arrived in the window between PGRAPH_INTR==0 and PMC_INTR_0!
                    self.base.set(PGRAPH_INTR, 0x10);
                }
                self.base.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                self.base.write32(offset, value)
            }
        }
        let mut gpu = RacingSwMethodGpu {
            base: FakeGpu::new(),
            pgraph_reads: 0,
        };
        gpu.base.set(PGRAPH_INTR, 0x10);
        gpu.base.set(PGRAPH_TRAPPED_ADDR, 0x0250);
        gpu.base.set(PGRAPH_TRAPPED_DATA_LO, 1);

        let mut svc = StormGuardedServicer::new(PMC_BIT_PGRAPH);
        let out = svc.thread_service(&mut gpu).unwrap();
        assert_eq!(out.sw_methods_serviced, 1);
        assert_eq!(out.stuck_mask, 0);
        assert_eq!(out.rearmed_mask, PMC_BIT_PGRAPH);
    }

    #[test]
    fn truly_stuck_pgraph_pmc_bit_still_quarantines() {
        let mut gpu = FakeGpu::new();
        gpu.stuck_pmc = PMC_BIT_PGRAPH;
        let mut svc = StormGuardedServicer::new(PMC_BIT_PGRAPH);
        assert!(svc.top_half(&mut gpu).unwrap());
        let out = svc.thread_service(&mut gpu).unwrap();
        assert_eq!(out.stuck_mask, PMC_BIT_PGRAPH);
        assert_eq!(out.rearmed_mask, 0);
        assert!(!svc.top_half(&mut gpu).unwrap());
    }

    #[test]
    fn first_sw_method_arriving_during_pfifo_irq_does_not_quarantine_pgraph() {
        struct FirstTrapRaceGpu {
            base: FakeGpu,
            pgraph_reads: u32,
        }
        impl RegisterIo for FirstTrapRaceGpu {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if offset == PGRAPH_INTR {
                    self.pgraph_reads += 1;
                    if self.pgraph_reads == 1 {
                        return Ok(0);
                    }
                    self.base.set(PGRAPH_INTR, 0x10);
                } else if offset == PMC_INTR_0 && self.pgraph_reads >= 1 {
                    self.base.set(PGRAPH_INTR, 0x10);
                }
                self.base.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                self.base.write32(offset, value)
            }
        }
        let mut gpu = FirstTrapRaceGpu {
            base: FakeGpu::new(),
            pgraph_reads: 0,
        };
        gpu.base.set(PFIFO_INTR_0, 1);

        let mut svc = StormGuardedServicer::new(PMC_BIT_PFIFO | PMC_BIT_PGRAPH);
        let out = svc.thread_service(&mut gpu).unwrap();
        assert_eq!(out.sw_methods_serviced, 0);
        assert_eq!(out.stuck_mask, 0);
        assert_eq!(out.rearmed_mask, PMC_BIT_PFIFO | PMC_BIT_PGRAPH);
    }

    #[test]
    fn services_gpc_sm_lrf_ecc_exception_without_quarantining_pgraph() {
        struct LevelTriggeredEccGpu {
            base: FakeGpu,
            lrf_ecc_pending: bool,
            g_esr_pending: bool,
        }
        impl RegisterIo for LevelTriggeredEccGpu {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    PGRAPH_INTR => {
                        let mut v = self.base.get(PGRAPH_INTR);
                        if self.lrf_ecc_pending || self.g_esr_pending {
                            v |= PGRAPH_INTR_EXCEPTION;
                        }
                        Ok(v)
                    }
                    PGRAPH_EXCEPTION => {
                        if self.lrf_ecc_pending || self.g_esr_pending {
                            Ok(PGRAPH_EX_GPC)
                        } else {
                            Ok(0)
                        }
                    }
                    PMC_INTR_0 => {
                        let mut pmc = self.base.stuck_pmc;
                        if self.read32(PGRAPH_INTR)? != 0 {
                            pmc |= PMC_BIT_PGRAPH;
                        }
                        Ok(pmc)
                    }
                    _ => self.base.read32(offset),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == 0x0041_9b58 && (value & PGRAPH_HWW_RESET_BIT30) != 0 {
                    self.lrf_ecc_pending = false;
                }
                if offset == 0x0041_9e14 && (value & 0x20) != 0 {
                    self.g_esr_pending = false;
                }
                self.base.write32(offset, value)
            }
        }

        let mut gpu = LevelTriggeredEccGpu {
            base: FakeGpu::new(),
            lrf_ecc_pending: true,
            g_esr_pending: true,
        };
        // Simulate a benign corrected SM LRF ECC SBE on GPC3 TPC0
        // (`+0x358=0x0020` = `CORRECTED_ERR_QRFDP5`, `+0x614=0x10` = corrected bit 4).
        let gpc3_tpc0 = 0x0050_4000 + 3 * 0x8000;
        gpu.base.set(PGRAPH_EXCEPTION1, 1 << 3);
        gpu.base.set(gpc3_tpc0 + 0x508, 0x2);
        gpu.base.set(gpc3_tpc0 + 0x358, 0x0020);
        gpu.base.set(gpc3_tpc0 + 0x614, 0x10);
        gpu.base.set(PGRAPH_FIFO, 0x0001_0000);

        let mut svc = StormGuardedServicer::new(PMC_BIT_PGRAPH);
        assert!(svc.top_half(&mut gpu).unwrap());
        let out = svc.thread_service(&mut gpu).unwrap();

        assert_eq!(out.pgraph_serviced, PGRAPH_INTR_EXCEPTION);
        assert_eq!(out.pgraph_exception, PGRAPH_EX_GPC);
        assert_eq!(out.pgraph_exception_detail, 0x3010_0020);
        assert_eq!(out.pgraph_warp_esr, 0);
        assert_eq!(out.fatal_xid, 0);
        assert_eq!(out.fatal_inst_ptr, 0);
        assert_eq!(out.stuck_mask, 0);
        assert_eq!(out.rearmed_mask, PMC_BIT_PGRAPH);
        assert_eq!(gpu.base.get(PMC_INTR_EN_0), PMC_BIT_PGRAPH);
        assert_eq!(gpu.base.get(PGRAPH_FIFO) & 1, 1);
        for reg in ECC_BROADCAST {
            assert_eq!(gpu.base.get(reg), PGRAPH_HWW_RESET_BIT30);
        }
        assert_eq!(gpu.base.get(BCAST_GPCCS_ECC_STATUS), PGRAPH_ECC_RESET_BIT31);
    }

    #[test]
    fn clear_pgraph_exceptions_resets_unit_and_fecs_ecc_esrs() {
        let mut gpu = FakeGpu::new();
        gpu.set(PGRAPH_EXCEPTION, PGRAPH_EX_FE | PGRAPH_EX_SKED);
        gpu.set(0x0040_4000, 0x0000_0004);
        gpu.set(0x0040_7020, 0x0000_0001);
        gpu.set(FECS_ECC_STATUS, 0x0000_0001);

        let summary = clear_pgraph_exceptions(&mut gpu, false).unwrap();
        assert_eq!(summary.exception, PGRAPH_EX_FE | PGRAPH_EX_SKED);
        assert_eq!(gpu.get(0x0040_4000), 0x4000_0004);
        assert_eq!(gpu.get(0x0040_7020), 0x4000_0001);
        assert_eq!(gpu.get(FECS_ECC_STATUS), PGRAPH_ECC_RESET_BIT31);
        // Unrelated unit ESR not touched when force_all=false.
        assert_eq!(gpu.get(0x0040_4600), 0);
    }

    /// A forced sweep resets each unit. What it finds in a unit that a readable `PGRAPH_EXCEPTION` does
    /// not name is no error; behind an unread one it is.
    #[test]
    fn a_forced_sweep_reports_only_units_that_a_readable_word_names() {
        for (word, exception) in [
            (0, 0),
            (PGRAPH_EX_FE, PGRAPH_EX_FE),
            (0xbadf_1300, PGRAPH_EX_MEMFMT),
        ] {
            let mut gpu = FakeGpu::new();
            gpu.set(PGRAPH_EXCEPTION, word);
            gpu.set(0x0040_4600, 0x8000_0003);
            let summary = clear_pgraph_exceptions(&mut gpu, true).unwrap();
            assert_eq!(summary.exception, exception, "{word:#x}");
            assert_eq!(gpu.get(0x0040_4600), 0xc000_0003, "{word:#x}");
        }
    }

    /// A shader `trap` on GP10x: only `BPT_PAUSE` in the global ESR, no warp ESR. It must end the
    /// channel (Xid 13); left alone, the kernel hangs.
    #[test]
    fn gp10x_trap_is_fatal() {
        let mut gpu = FakeGpu::new();
        gpu.set(PMC_BOOT_0, 0x1370_00a1);
        gpu.set(PGRAPH_EXCEPTION, PGRAPH_EX_GPC);
        gpu.set(PGRAPH_EXCEPTION1, 1);
        gpu.set(0x0050_4508, 2);
        gpu.set(0x0050_464c, 0x17f);
        gpu.set(0x0050_4650, 0x20);
        let summary = clear_pgraph_exceptions(&mut gpu, false).unwrap();
        assert_eq!(summary.warp_esr, 0);
        assert_eq!(
            summary.fatal_xid_code(),
            Some(crate::gpu::rc_recovery::xid::GR_EXCEPTION)
        );
    }

    /// An SM error on Maxwell, with the report mask of stock's start-up of a GM107 (`0x7f`). `+0x614`,
    /// `+0x624` and `+0x638` are warp masks there (nvgpu's GM20B header), and stock's trace never writes
    /// them: they are no ECC errors, and the cleanup leaves them alone, like the report mask.
    #[test]
    fn a_maxwell_sm_error_is_read_at_the_offsets_of_maxwell() {
        for (boot0, warp, global) in [
            (0x1170_00a2, 0xe, 0),
            (0x1170_00a2, 0, 0x20),
            (0x1200_00a1, 0xe, 0),
        ] {
            let mut gpu = FakeGpu::new();
            gpu.set(PMC_BOOT_0, boot0);
            gpu.set(PGRAPH_EXCEPTION, PGRAPH_EX_GPC);
            gpu.set(PGRAPH_EXCEPTION1, 1);
            gpu.set(FECS_CURRENT_CTX, 0x8000_0100);
            gpu.set(0x0050_4508, 2);
            gpu.set(0x0050_4648, warp);
            gpu.set(0x0050_4650, global);
            gpu.set(0x0050_464c, 0x7f);
            for mask in [0x614, 0x624, 0x638] {
                gpu.set(0x0050_4000 + mask, u32::MAX >> 1);
            }
            let before = gpu.regs.clone();
            let summary = clear_pgraph_exceptions(&mut gpu, false).unwrap();
            assert_eq!(summary.fatal_xid_code(), Some(13), "{boot0:x} {warp:x}");
            assert_eq!((summary.warp_esr, summary.sm_global_esr), (warp, global));
            assert_eq!(summary.faulting_inst_ptr(), Some(0x100 << 12));
            // Of the registers of the SM only the two error registers are written.
            let written = gpu
                .regs
                .iter()
                .filter(|&(reg, value)| before.get(reg) != Some(value));
            let written: std::vec::Vec<_> = written
                .map(|(&reg, &value)| (reg, value))
                .filter(|write| (0x41_9b00..0x41_a000).contains(&write.0) && write.0 != 0x41_9c30)
                .collect();
            assert_eq!(written, [(0x41_9e48, 0), (0x41_9e50, u32::MAX)]);
        }
    }

    /// A misaligned store on a GP107, with the values stock 580.196.07 logs for it: Xid 13 with
    /// the warp ESR, not an uncorrectable ECC error read out of the warp ESR report mask.
    #[test]
    fn gp10x_warp_exception_is_not_an_ecc_error() {
        let mut gpu = FakeGpu::new();
        gpu.set(PMC_BOOT_0, 0x1370_00a1);
        gpu.set(PGRAPH_EXCEPTION, PGRAPH_EX_GPC);
        gpu.set(PGRAPH_EXCEPTION1, 1);
        gpu.set(0x0050_4508, 2);
        gpu.set(0x0050_4648, 0x0100_000f);
        gpu.set(0x0050_464c, 0x17f);
        gpu.set(0x0041_9e4c, 0x17f);
        let summary = clear_pgraph_exceptions(&mut gpu, false).unwrap();
        assert_eq!(summary.warp_esr, 0x0100_000f);
        assert_eq!(summary.sm_ecc_uncorrected, 0);
        assert_eq!(
            summary.fatal_xid_code(),
            Some(crate::gpu::rc_recovery::xid::GR_EXCEPTION)
        );
        // The warp ESR report mask survives the clear.
        assert_eq!(gpu.get(0x0041_9e4c), 0x17f);
        assert_eq!(gpu.get(0x0041_9e50), u32::MAX);

        // An SM that answers with a PRI error reports no exception of its own.
        let mut gpu = FakeGpu::new();
        gpu.set(PMC_BOOT_0, 0x1370_00a1);
        gpu.set(PGRAPH_EXCEPTION, PGRAPH_EX_GPC);
        gpu.set(PGRAPH_EXCEPTION1, 1);
        gpu.set(0x0050_4508, 2);
        gpu.set(0x0050_4648, 0xbadf_1300);
        gpu.set(0x0050_4650, 0xbadf_1300);
        let summary = clear_pgraph_exceptions(&mut gpu, false).unwrap();
        assert_eq!(summary.fatal_xid_code(), None);

        // A benign exception on TPC 1, then a fatal global ESR on TPC 2 whose warp ESR is a PRI
        // error: the detail names TPC 2, as on Volta.
        let mut gpu = FakeGpu::new();
        gpu.set(PMC_BOOT_0, 0x1370_00a1);
        gpu.set(PGRAPH_EXCEPTION, PGRAPH_EX_GPC);
        gpu.set(PGRAPH_EXCEPTION1, 1);
        gpu.set(0x0050_4d08, 2);
        gpu.set(0x0050_5508, 2);
        gpu.set(0x0050_5648, 0xbadf_1300);
        gpu.set(0x0050_5650, SM_HWW_GLOBAL_ESR_FATAL_MASK & (1 << 2));
        let summary = clear_pgraph_exceptions(&mut gpu, false).unwrap();
        assert_eq!(summary.gpc_detail, 2 << 24);
        assert_ne!(summary.sm_global_esr_fatal, 0);

        // A fatal global ESR on TPC 1 (warp ESR a PRI error), then a warp ESR on TPC 2: the
        // detail stays on TPC 1, the warp ESR is TPC 2's.
        let mut gpu = FakeGpu::new();
        gpu.set(PMC_BOOT_0, 0x1370_00a1);
        gpu.set(PGRAPH_EXCEPTION, PGRAPH_EX_GPC);
        gpu.set(PGRAPH_EXCEPTION1, 1);
        gpu.set(0x0050_4d08, 2);
        gpu.set(0x0050_4e48, 0xbadf_1300);
        gpu.set(0x0050_4e50, 1 << 2);
        gpu.set(0x0050_5508, 2);
        gpu.set(0x0050_5648, 0x0100_000f);
        let summary = clear_pgraph_exceptions(&mut gpu, false).unwrap();
        assert_eq!(
            (summary.gpc_detail, summary.warp_esr),
            (1 << 24, 0x0100_000f)
        );

        // A fatal TPC 0 (detail 0), then a benign TPC 1: the detail stays on TPC 0.
        let mut gpu = FakeGpu::new();
        gpu.set(PMC_BOOT_0, 0x1370_00a1);
        gpu.set(PGRAPH_EXCEPTION, PGRAPH_EX_GPC);
        gpu.set(PGRAPH_EXCEPTION1, 1);
        gpu.set(0x0050_4508, 2);
        gpu.set(0x0050_4648, 0xbadf_1300);
        gpu.set(0x0050_4650, 1 << 2);
        gpu.set(0x0050_4d08, 2);
        let summary = clear_pgraph_exceptions(&mut gpu, false).unwrap();
        assert_eq!(summary.gpc_detail, 0);
        assert_ne!(summary.sm_global_esr_fatal, 0);

        // Two benign TPCs: the first (TPC 0, detail 0) is named, not the later one.
        let mut gpu = FakeGpu::new();
        gpu.set(PMC_BOOT_0, 0x1370_00a1);
        gpu.set(PGRAPH_EXCEPTION, PGRAPH_EX_GPC);
        gpu.set(PGRAPH_EXCEPTION1, 1);
        gpu.set(0x0050_4508, 2);
        gpu.set(0x0050_4d08, 2);
        let summary = clear_pgraph_exceptions(&mut gpu, false).unwrap();
        assert_eq!(summary.gpc_detail, 0);
    }

    /// An exception of a unit other than an SM, in a GPC that has only its TPC 3. Stock ends the
    /// channel for PROP, ZCULL, SETUP and PES of the GPC and for PE and MPC of a TPC. For the GCC,
    /// the GPCCS, the GPC MMU and bit 5 it reports nothing on these GPUs.
    #[test]
    fn errors_of_gpc_and_tpc_units_stop_the_channel() {
        use crate::gpu::rc_recovery::xid::{DOUBLE_BIT_ECC, GR_EXCEPTION};
        const GPC2: u32 = 0x0051_0000;
        const TPC3: u32 = GPC2 + 0x4000 + 3 * 0x800;
        for boot0 in [0x1400_00a1, 0x1370_00a1, 0x1300_00a1, 0x1170_00a1] {
            let sweep = |regs: &[(u32, u32)], force_all: bool| {
                let mut gpu = FakeGpu::new();
                gpu.set(PMC_BOOT_0, boot0);
                gpu.set(PGRAPH_EXCEPTION, PGRAPH_EX_GPC);
                gpu.set(PGRAPH_EXCEPTION1, 1 << 2);
                gpu.set(FECS_CURRENT_CTX, 0x8000_0200);
                for &(reg, value) in regs {
                    gpu.set(reg, value);
                }
                let mut first = PgraphExceptionSummary::default();
                let mut first_gpu = FakeGpu::new();
                first_gpu.regs = gpu.regs.clone();
                let once = clear_pgraph_exceptions_capturing(
                    &mut first_gpu,
                    force_all,
                    &|_| true,
                    &mut first,
                );
                // The last attempt goes on. It finds the same, except that the first one does not start
                // without a context, and holds an SM of a GV100 with "multiple warp errors" (bit 2) next
                // to an unread warp ESR.
                let mut summary = PgraphExceptionSummary::default();
                let last = clear_pgraph_exceptions_capturing(
                    &mut gpu,
                    force_all,
                    &|_| false,
                    &mut summary,
                );
                assert_eq!(last, Ok(()));
                // Held: the first attempt has nothing of the pair in its report.
                let held = [(0x730, 0x734), (0x7b0, 0x7b4)]
                    .iter()
                    .any(|&(warp, global)| {
                        summary.unread == TPC3 + warp && gpu.regs.get(&(TPC3 + global)) == Some(&4)
                    });
                let expected = PgraphExceptionSummary {
                    sm_global_esr: 0,
                    sm_global_esr_fatal: 0,
                    gpc_detail_fatal: false,
                    ..summary
                };
                if summary.unread != FECS_CURRENT_CTX {
                    assert_eq!(first, if held { expected } else { summary });
                }
                (once, summary, first_gpu)
            };
            let xid = |regs: &[(u32, u32)]| {
                let (_, summary, _) = sweep(regs, false);
                (summary.fatal_xid_code(), summary.gpc_detail)
            };

            for (bit, reported) in [
                (0, true),
                (1, true),
                (2, false),
                (3, true),
                (4, true),
                (5, false),
                (14, false),
                (15, false),
            ] {
                let expected = if reported {
                    (Some(GR_EXCEPTION), 0x2f00_0000 | (1 << bit))
                } else {
                    (None, 0)
                };
                assert_eq!(xid(&[(GPC2 + 0x2c90, 1 << bit)]), expected, "bit {bit}");
            }
            for (bit, reported) in [(0, false), (1, false), (2, true), (3, false), (4, true)] {
                // `+0x64c` before Volta: the report mask of the global ESR, not an ECC status.
                let mask = if bit == 1 { 0 } else { 0x17f };
                let regs = [(TPC3 + 0x508, 1 << bit), (TPC3 + 0x64c, mask)];
                let expected = (reported.then_some(GR_EXCEPTION), 0x2300_0000);
                assert_eq!(xid(&regs), expected, "TPC bit {bit}");
            }

            // A TPC that the GPC does not name does not count.
            let regs = [(GPC2 + 0x2c90, 1 << 18), (TPC3 + 0x508, 1 << 2)];
            assert_eq!(xid(&regs), (None, 0));

            // A fault word is no error, but it can hide one: it is read again.
            assert_eq!(xid(&[(GPC2 + 0x2c90, 0xbadf_101b)]), (None, 0));
            assert_eq!(xid(&[(TPC3 + 0x508, 0xbadf_1014)]), (None, 0));
            assert_eq!(xid(&[(PGRAPH_EXCEPTION1, 0xbadf_1014)]), (None, 0));
            for (reg, clears_tpcs) in [
                (GPC2 + 0x2c90, false),
                (TPC3 + 0x508, false),
                (PGRAPH_EXCEPTION1, true),
            ] {
                for word in [u32::MAX, 0xbadf_1014] {
                    let (once, summary, gpu) = sweep(&[(reg, word)], false);
                    assert!(once.is_err());
                    assert_eq!(summary.fatal_xid_code(), None);
                    // The first attempt leaves the TPC units as they are if a TPC did not say which one
                    // has an error.
                    assert_eq!(gpu.get(0x0041_9c30) != 0, clears_tpcs, "{reg:x}");
                    assert_eq!(summary.unread, reg);
                }
            }

            // None of them hides another error: one of an SM of that GPC, or an earlier one, next to
            // which the TPCs of the GPC are still read.
            let gp10x = boot0 != 0x1400_00a1;
            let sm_error = if gp10x {
                (TPC3 + GP10X_SM_HWW_WARP_ESR, 0xe)
            } else {
                (TPC3 + 0x730, 0xe)
            };
            // The lost word can be the one of another GPC, and a TPC before it can be lost too.
            let lost: [&[(u32, u32)]; 5] = [
                &[(GPC2 + 0x4508, u32::MAX)],
                &[(GPC2 + 0x2c90, u32::MAX)],
                &[
                    (GPC2 + 0x2c90, u32::MAX),
                    (PGRAPH_EXCEPTION, PGRAPH_EX_GPC | PGRAPH_EX_FE),
                ],
                &[(GPC2 + 0x2c90, u32::MAX), (GPC2 + 0x4508, u32::MAX)],
                &[(GPC2 - 0x8000 + 0x2c90, u32::MAX), (PGRAPH_EXCEPTION1, 6)],
            ];
            for lost in lost {
                let regs = [lost, &[(TPC3 + 0x508, 2), sm_error]].concat();
                let (_, summary, _) = sweep(&regs, false);
                assert_eq!(summary.warp_esr, 0xe, "{lost:x?}");
            }
            // A fault word in the mask of the GPCs or in the word of the TPC hides no SM error, which
            // the clears would take away.
            let word = 0xbadf_1014;
            let regs = [(PGRAPH_EXCEPTION1, word), (TPC3 + 0x508, 2), sm_error];
            assert_eq!(xid(&regs), (Some(GR_EXCEPTION), 0x2300_0000));
            for mask in [1 << 2, word] {
                let regs = [(PGRAPH_EXCEPTION1, mask), (TPC3 + 0x508, word), sm_error];
                assert_eq!(xid(&regs).0, Some(GR_EXCEPTION), "{mask:x}");
            }
            // Each lost word is reported for the log.
            let unread = |reg, word| sweep(&[(reg, word)], false).1.unread;
            for reg in [GPC2 + 0x2c90, TPC3 + 0x508, PGRAPH_EXCEPTION1] {
                assert_eq!(unread(reg, word), reg);
                assert_eq!(unread(reg, u32::MAX), reg);
            }
            assert_eq!(unread(TPC3 + 0x508, 4), 0);
            // Nor does an SM that can't be read, next to another error of the same TPC: of the PE, of
            // the same SM, or of the other SM.
            let pairs: [&[(u32, u32)]; 4] = if gp10x {
                [
                    &[(TPC3 + 0x508, 6), (sm_error.0, u32::MAX)],
                    &[(sm_error.0, u32::MAX), (TPC3 + 0x650, 1 << 2)],
                    &[(sm_error.0, 0xe), (TPC3 + 0x650, u32::MAX)],
                    &[(sm_error.0, 0xe), (GPC2 + 0x7648, u32::MAX)],
                ]
            } else {
                [
                    &[(TPC3 + 0x508, 6), (sm_error.0, u32::MAX)],
                    &[(TPC3 + 0x730, 0xd), (TPC3 + 0x7b0, u32::MAX)],
                    &[(TPC3 + 0x730, u32::MAX), (TPC3 + 0x7b0, 0xd)],
                    &[(TPC3 + 0x730, u32::MAX), (TPC3 + 0x734, 1 << 2)],
                ]
            };
            for pair in pairs {
                let regs = [&[(TPC3 + 0x508, 2)], pair].concat();
                assert_eq!(xid(&regs).0, Some(GR_EXCEPTION), "{pair:x?}");
            }
            // A fault word in a register of the SM is no error of it, also next to one that can't be
            // read. Both are read again. A real error still counts.
            let sm_regs: &[u32] = if boot0 == 0x1300_00a1 {
                &[0x648, 0x650, 0x6b8, 0x4a0]
            } else if gp10x {
                &[GP10X_SM_HWW_WARP_ESR, GP10X_SM_HWW_GLOBAL_ESR]
            } else {
                &[
                    0x730, 0x7b0, 0x734, 0x7b4, 0x358, 0x36c, 0x614, 0x624, 0x638,
                ]
            };
            for word in [0xbadf_1300, 0xbadf_5040, 0xbad0_ffff] {
                for &reg in sm_regs {
                    let regs = [(TPC3 + 0x508, 2), (TPC3 + reg, word)];
                    assert_eq!(xid(&regs), (None, 0x2300_0000), "{reg:x} {word:x}");
                    let other = if reg == sm_regs[0] { 1 } else { 0 };
                    let error = if gp10x && other == 1 { 1 << 2 } else { 0xd };
                    let at = TPC3 + sm_regs[other];
                    let found = xid(&[regs[0], regs[1], (at, error)]).0;
                    assert_eq!(found, Some(GR_EXCEPTION), "{reg:x} {word:x}");
                    if !gp10x || other == 0 {
                        let (once, ..) = sweep(&[regs[0], regs[1], (at, u32::MAX)], false);
                        assert!(once.is_err(), "{reg:x} {word:x}");
                    }
                }
            }
            // The mask of the GPCs can be the lost one, next to an error of the front end.
            let front_end = (PGRAPH_EXCEPTION, PGRAPH_EX_GPC | PGRAPH_EX_FE);
            let no_mask = (PGRAPH_EXCEPTION1, u32::MAX);
            assert_eq!(xid(&[front_end, no_mask]).0, Some(GR_EXCEPTION));
            // An SM error is found all the same, also with the word of its TPC lost, and before the
            // registers are cleared.
            assert_eq!(
                sweep(&[front_end, no_mask, (TPC3 + 0x508, 2), sm_error], false)
                    .1
                    .warp_esr,
                0xe
            );
            let no_word = (TPC3 + 0x508, u32::MAX);
            for force_all in [false, true] {
                for mask in [no_mask, (PGRAPH_EXCEPTION1, 1 << 2)] {
                    let (_, summary, _) = sweep(&[front_end, mask, no_word, sm_error], force_all);
                    assert_eq!(summary.warp_esr, 0xe, "{mask:x?}");
                }
            }
            if boot0 == 0x1400_00a1 {
                // The ECC error decides the Xid, so the detail names its TPC and not the unit.
                let ecc = (TPC3 + 0x358, SM_LRF_ECC_UNCORRECTED_MASK);
                let place = 0x2300_0000 | (ecc.1 & 0xffff);
                assert_eq!(
                    xid(&[front_end, no_mask, no_word, ecc]).0,
                    Some(DOUBLE_BIT_ECC)
                );
                for unit in [(GPC2 + 0x2c90, 1 << 19 | 1), (TPC3 + 0x508, 6)] {
                    let regs = [(TPC3 + 0x508, 2), ecc, unit];
                    assert_eq!(xid(&regs), (Some(DOUBLE_BIT_ECC), place), "{unit:x?}");
                }
            }

            // A fault word in place of the context names no channel.
            let regs = [(GPC2 + 0x2c90, 1), (FECS_CURRENT_CTX, 0xbadf_5040)];
            let (_, summary, _) = sweep(&regs, false);
            assert_eq!(summary.fatal_xid_code(), Some(GR_EXCEPTION));
            assert_eq!(summary.faulting_inst_ptr(), None);

            // Only the ESRs of the PES and PE that raised the error are reset, and an absent PPC
            // gets no write.
            let pes = [
                (GPC2 + 0x2c90, 1 << 4),
                (GPC2 + 0x3038, 0x8000_0001),
                (GPC2 + 0x3238, 0x8000_0000),
                (GPC2 + 0x3438, 0xbadf_1300),
                (TPC3 + 0x84, 0x8000_0002),
            ];
            let (_, _, gpu) = sweep(&pes, false);
            assert_eq!(gpu.get(GPC2 + 0x3038), 0xc000_0001);
            assert_eq!(gpu.get(GPC2 + 0x3238), 0xc000_0000);
            assert_eq!(gpu.get(GPC2 + 0x3438), 0xbadf_1300);
            assert_eq!(gpu.get(TPC3 + 0x84), 0x8000_0002);
            let (_, _, gpu) = sweep(&[(TPC3 + 0x508, 1 << 2), (TPC3 + 0x84, 0x8000_0002)], false);
            assert_eq!(gpu.get(TPC3 + 0x84), 0xc000_0002);
            assert_eq!(gpu.get(TPC3 - 0x800 + 0x84), 0);
            // MPC keeps the value of the start-up, with its enable bit before Volta.
            let mpc = if boot0 == 0x1400_00a1 {
                0x403f_0000
            } else {
                0xc000_0000
            };
            assert_eq!(gpu.get(0x0041_9c30), mpc);
        }

        // On a V100, an SM ECC error next to a unit error is still an Xid 48.
        let mut gpu = FakeGpu::new();
        gpu.set(PMC_BOOT_0, 0x1400_00a1);
        gpu.set(PGRAPH_EXCEPTION, PGRAPH_EX_GPC);
        gpu.set(PGRAPH_EXCEPTION1, 1 << 2);
        gpu.set(GPC2 + 0x2c90, (1 << 19) | 1);
        gpu.set(TPC3 + 0x508, 2);
        gpu.set(TPC3 + 0x358, 0x2020);
        let summary = clear_pgraph_exceptions(&mut gpu, false).unwrap();
        assert_eq!(summary.fatal_xid_code(), Some(DOUBLE_BIT_ECC));
    }

    /// A GPU with the GPCs 0 to 2 and the TPCs 0 to 3 in each. The interrupt stays on as long as one
    /// of `errors` is there, and any write to its register, also a broadcast one, clears it.
    #[derive(Clone, Default)]
    struct ErrorGpu {
        boot0: u32,
        errors: BTreeMap<u32, u32>,
        /// The registers that can't be read, what each answers, and how often.
        unread: std::vec::Vec<(u32, Result<u32, NvStatus>, u32)>,
        reads: u32,
        writes: std::vec::Vec<u32>,
        armed: u32,
        /// Each attempt reads another context.
        moving: bool,
        /// The context that each attempt has read, and if it has also read a fatal error.
        attempts: std::vec::Vec<(u32, bool)>,
    }

    impl ErrorGpu {
        const CONTEXT: u32 = 0x8000_0200;

        /// `true` if the word of `reg` says that there is a fatal error.
        fn shows_error(&self, reg: u32, word: u32) -> bool {
            let gpc = (0x50_0000..0x53_0000).contains(&reg);
            match reg {
                PGRAPH_EXCEPTION => word & PGRAPH_EX_NON_GPC_HWW_MASK != 0,
                _ if gpc && reg & 0x7fff == GPC_EXCEPTION => word & GPC_EX_UNITS != 0,
                _ if gpc && reg & 0x47ff == 0x4508 => word & TPC_EX_UNITS != 0,
                _ => self.errors.contains_key(&reg),
            }
        }

        /// The word of a register that can be read.
        fn word(&self, reg: u32) -> u32 {
            let any = |from: u32, to: u32| self.errors.range(from..to).next().is_some();
            match reg {
                PMC_BOOT_0 => return self.boot0,
                PMC_BOOT_42 => return self.boot0 & 0x1ff0_0000,
                PGRAPH_INTR => {
                    return if self.errors.is_empty() {
                        0
                    } else {
                        PGRAPH_INTR_EXCEPTION
                    }
                }
                PMC_INTR_0 => {
                    return if self.errors.is_empty() {
                        0
                    } else {
                        PMC_BIT_PGRAPH
                    };
                }
                PGRAPH_EXCEPTION => {
                    let gpc = if any(0x50_0000, 0x53_0000) {
                        PGRAPH_EX_GPC
                    } else {
                        0
                    };
                    let sked = u32::from(any(0x40_7020, 0x40_7024)) << 8;
                    return gpc | sked | u32::from(any(0x40_4000, 0x40_4004));
                }
                PGRAPH_EXCEPTION1 => {
                    return (0..6)
                        .filter(|gpc| any(0x50_0000 + gpc * 0x8000, 0x50_8000 + gpc * 0x8000))
                        .fold(0, |mask, gpc| mask | 1 << gpc);
                }
                FECS_CURRENT_CTX => return Self::CONTEXT,
                _ => {}
            }
            if !(0x50_0000..0x53_0000).contains(&reg) {
                return self.errors.get(&reg).copied().unwrap_or(0x8000_0000);
            }
            let (gpc, at) = (reg & !0x7fff, reg & 0x7fff);
            let tpc = |n: u32| gpc + 0x4000 + n * 0x800;
            if gpc > 0x51_0000 || (0x6000..0x8000).contains(&at) || (0x3400..0x3800).contains(&at) {
                return 0xbadf_1300;
            }
            // Two PPCs: the masks of their TPCs.
            if let Some(mask) = [0x3, 0xc, 0].get((at.wrapping_sub(0xc30) / 4) as usize) {
                return *mask;
            }
            if at == 0x2c90 {
                let units = u32::from(any(gpc + 0x420, gpc + 0x424))
                    | u32::from(any(gpc + 0x900, gpc + 0x904)) << 1
                    | u32::from(any(gpc + 0x824, gpc + 0x828)) << 3
                    | u32::from(any(gpc + 0x3038, gpc + 0x323c)) << 4;
                let tpcs = (0..4).filter(|&n| any(tpc(n), tpc(n + 1)));
                return tpcs.fold(units, |word, n| word | 1 << (16 + n));
            }
            if at >= 0x4000 && at & 0x7ff == 0x508 {
                let base = reg - 0x508;
                let pe = u32::from(any(base + 0x84, base + 0x88)) << 2;
                let mpc = u32::from(any(base + 0x430, base + 0x434)) << 4;
                let sm = any(base + 0x100, base + 0x430) || any(base + 0x434, base + 0x800);
                return pe | mpc | u32::from(sm) << 1;
            }
            if self.boot0 == 0x1400_00a1 && at >= 0x4000 && at & 0x7ff == 0x64c {
                return NO_REGISTER;
            }
            // The bits that the start-up sets are no errors.
            let idle = match at {
                0x420 | 0x900 | 0x824 | 0x3038 | 0x3238 => 0x8000_0000,
                _ if at >= 0x4000 && at & 0x7ff == 0x430 => match self.boot0 {
                    0x1400_00a1 => 0x003f_0000,
                    _ => 0x8000_0000,
                },
                _ => 0,
            };
            self.errors.get(&reg).copied().unwrap_or(0) | idle
        }
    }

    impl RegisterIo for ErrorGpu {
        fn read32(&mut self, reg: u32) -> Result<u32, NvStatus> {
            self.reads += 1;
            if reg == PGRAPH_EXCEPTION {
                self.attempts.push((0, false));
            }
            for (at, answer, times) in &mut self.unread {
                if (*at == reg || *at == ALL) && *times > 0 {
                    *times -= 1;
                    return *answer;
                }
            }
            let mut word = self.word(reg);
            let shown = self.shows_error(reg, word);
            let count = self.attempts.len() as u32;
            if let Some((context, error)) = self.attempts.last_mut() {
                *error |= shown;
                if reg == FECS_CURRENT_CTX {
                    word += if self.moving { count } else { 0 };
                    *context = word;
                }
            }
            Ok(word)
        }

        fn write32(&mut self, reg: u32, value: u32) -> Result<(), NvStatus> {
            self.writes.push(reg);
            match reg {
                PMC_INTR_EN_SET_0 => self.armed |= value,
                PMC_INTR_EN_CLEAR_0 => self.armed &= !value,
                _ => {}
            }
            self.errors.retain(|&at, _| {
                let gpc = at >= 0x50_0000 && reg == 0x41_8000 + (at & 0x7fff);
                let tpc =
                    at >= 0x50_0000 && at & 0x7fff >= 0x4000 && reg == 0x41_9800 + (at & 0x7ff);
                !(at == reg || gpc || tpc)
            });
            Ok(())
        }
    }

    /// The faults of one interrupt: Xid and context. As in the queue of the driver, an Xid 48 takes the
    /// place of an Xid 13 of the same context.
    type Faults = std::vec::Vec<(u32, u32)>;
    impl FatalFaultSink for Faults {
        fn can_accept(&mut self) -> bool {
            true
        }
        fn record(&mut self, summary: PgraphExceptionSummary, xid: u32) {
            let fault = (xid, summary.current_ctx);
            match self.iter_mut().find(|old| old.1 == fault.1) {
                Some(old) if old.0 == xid || (old.0, xid) == (13, 48) => *old = fault,
                _ => self.push(fault),
            }
        }
    }

    /// The attempts of the interrupt thread. Returns the faults, and whether the interrupt is on
    /// afterwards.
    fn serve(gpu: &mut ErrorGpu) -> (std::vec::Vec<(u32, u32)>, bool, ServiceOutcome) {
        let mut outcome = ServiceOutcome::default();
        let mut faults = Faults::new();
        let mut front_end_off = false;
        for attempt in 1..=SWEEP_ATTEMPTS {
            outcome.last_attempt = attempt == SWEEP_ATTEMPTS;
            let mut servicer = StormGuardedServicer::new(PMC_BIT_PGRAPH);
            servicer.pgraph_fifo_restore_pending = front_end_off;
            if servicer
                .thread_service_into_with_sink(gpu, &mut outcome, &mut faults)
                .is_ok()
            {
                return (faults, servicer.active_mask == PMC_BIT_PGRAPH, outcome);
            }
            front_end_off = servicer.pgraph_fifo_restore_pending;
        }
        (faults, false, outcome)
    }

    /// The attempts of a recovery. Returns whether it got through, and the faults.
    fn sweep(
        gpu: &mut impl RegisterIo,
        force_all: bool,
        served_later: bool,
    ) -> (bool, std::vec::Vec<(u32, u32)>) {
        let mut faults = Faults::new();
        let result = sweep_pgraph_exceptions(
            gpu,
            force_all,
            &|_| served_later,
            &mut faults,
            &mut 0,
            || {},
        );
        (result.is_ok(), faults)
    }

    /// In [`ErrorGpu::unread`]: every register.
    const ALL: u32 = u32::MAX;
    const GPC1: u32 = 0x50_8000;
    /// TPC 2 of GPC 1, with the register that can't be read, and TPC 3 of GPC 2 with another error.
    const HERE: u32 = GPC1 + 0x4000 + 2 * 0x800;
    const THERE: u32 = 0x51_0000 + 0x4000 + 3 * 0x800;

    /// Calls `check` with each case: the name, the GPU, whether the read fails for ever, and the
    /// errors as (register, Xid).
    fn unread_cases(check: &mut dyn FnMut(&str, ErrorGpu, bool, &[(u32, u32)])) {
        for boot0 in [0x1400_00a1u32, 0x1370_00a1, 0x1300_00a1, 0x1170_00a1] {
            // The registers of an SM: the offset, an error in it, and its Xid.
            let sm: &[(u32, u32, u32)] = if boot0 == 0x1300_00a1 {
                &[
                    (0x648, 0xe, 13),
                    (0x650, 4, 13),
                    (0x650, 1 << 30, 48),
                    (0x6b8, 0x100, 48),
                    (0x4a0, 0x100, 48),
                ]
            } else if boot0 != 0x1400_00a1 {
                &[(0x648, 0xe, 13), (0x650, 4, 13)]
            } else {
                &[
                    (0x730, 0xe, 13),
                    (0x7b0, 0xe, 13),
                    (0x734, 4, 13),
                    (0x7b4, 4, 13),
                    (0x358, 0x2000, 48),
                    (0x36c, 4, 48),
                    (0x624, 4, 48),
                    (0x638, 0x10, 48),
                    (0x614, 0x20, 48),
                ]
            };
            // The other errors at the same time.
            let front_end = (0x40_4000, 1, 13);
            let warp = (THERE + sm[0].0, 0xe, 13);
            let ecc = match boot0 {
                0x1300_00a1 => (THERE + 0x6b8, 0x800, 48),
                _ => (THERE + 0x358, 0x2000, 48),
            };
            let mut others: std::vec::Vec<std::vec::Vec<(u32, u32, u32)>> =
                std::vec![std::vec![], std::vec![front_end], std::vec![warp]];
            if matches!(boot0, 0x1400_00a1 | 0x1300_00a1) {
                others.push(std::vec![ecc]);
                others.push(std::vec![front_end, ecc]);
            }
            // The register that can't be read, and the errors in it or behind it.
            let mut lost: std::vec::Vec<(u32, std::vec::Vec<(u32, u32, u32)>)> = std::vec![];
            for &(offset, bits, xid) in sm {
                lost.push((HERE + offset, std::vec![]));
                lost.push((HERE + offset, std::vec![(HERE + offset, bits, xid)]));
                // Another error of the same SM next to it.
                for &(next, bits, xid) in sm.iter().filter(|next| next.0 != offset) {
                    lost.push((HERE + offset, std::vec![(HERE + next, bits, xid)]));
                }
            }
            let behind = [
                std::vec![],
                std::vec![(HERE + sm[0].0, 0xe, 13)],
                std::vec![(HERE + 0x84, 1, 13)],
                std::vec![(GPC1 + 0x3038, 1, 13)],
                std::vec![(GPC1 + 0x3238, 1, 13)],
                std::vec![(GPC1 + 0x420, 1, 13)],
                std::vec![(GPC1 + 0x900, 1, 13)],
                std::vec![(GPC1 + 0x824, 1, 13)],
                std::vec![(HERE + 0x430, 1, 13)],
                std::vec![(0x40_7020, 1, 13)],
                std::vec![(
                    HERE + sm[sm.len() - 1].0,
                    sm[sm.len() - 1].1,
                    sm[sm.len() - 1].2
                )],
            ];
            for reg in [
                PGRAPH_EXCEPTION,
                PGRAPH_EXCEPTION1,
                FECS_CURRENT_CTX,
                PMC_BOOT_0,
                FECS_ECC_STATUS,
                GPC1 + 0x2c90,
                HERE + 0x508,
                0x40_4000,
                0x41_8900,
                HERE + 0x84,
                GPC1 + 0x3038,
                GPC1 + 0x3238,
                GPC1 + 0x420,
                HERE + 0x430,
                0x40_7020,
            ] {
                for errors in &behind {
                    lost.push((reg, errors.clone()));
                }
            }
            // A word that names units can be unread at the same time.
            let words = [
                None,
                Some(PGRAPH_EXCEPTION),
                Some(GPC1 + 0x2c90),
                Some(HERE + 0x508),
            ];
            let answers = [
                ("failed", Err(NvStatus(0x28))),
                ("ones", Ok(u32::MAX)),
                ("fault", Ok(0xbadf_1300)),
            ];
            for other in &others {
                for (reg, here) in &lost {
                    // The other TPC has the unread register in a second round.
                    let errors = [&here[..], &other[..]].concat();
                    if errors.is_empty() {
                        continue;
                    }
                    for word in words.iter().filter(|&&word| word != Some(*reg)) {
                        for (kind, answer) in answers {
                            for times in [2, u32::MAX] {
                                // Some registers are read only after the word: both outages fit
                                // in the attempts.
                                let once = if times == 2 { 1 } else { times };
                                let word = word.map(|word| (word, answer, once));
                                let unread: std::vec::Vec<_> =
                                    std::iter::once((*reg, answer, times)).chain(word).collect();
                                let name = std::format!(
                                    "{boot0:x} {kind} {reg:x} {word:x?} {} errors {errors:x?}",
                                    if times == 2 { "twice" } else { "always" }
                                );
                                let gpu = ErrorGpu {
                                    boot0,
                                    errors: errors
                                        .iter()
                                        .map(|&(at, bits, _)| (at, bits))
                                        .collect(),
                                    unread,
                                    ..ErrorGpu::default()
                                };
                                let xids: std::vec::Vec<_> =
                                    errors.iter().map(|&(at, _, xid)| (at, xid)).collect();
                                check(&name, gpu, times != 2, &xids);
                            }
                        }
                    }
                }
            }
        }
    }

    /// A context is reported only if the attempt that read it has also read a fatal error.
    fn check_contexts(name: &str, gpu: &ErrorGpu, faults: &[(u32, u32)]) {
        for &(_, context) in faults.iter().filter(|fault| fault.1 != 0) {
            let shown = gpu.attempts.contains(&(context, true));
            assert!(shown, "{name}: {faults:x?} {:x?}", gpu.attempts);
        }
    }

    /// No register of the scan may hide an error that another one shows, or turn the interrupt off,
    /// except for the ECC status words of a GP100. One that can be read again within the attempts hides nothing.
    #[test]
    fn an_unread_register_hides_no_other_error_and_never_turns_the_interrupt_off() {
        let mut count = 0;
        unread_cases(&mut |name, mut gpu, always, errors| {
            count += 1;
            let unread: std::vec::Vec<u32> = gpu.unread.iter().map(|lost| lost.0).collect();
            let lost = |reg: u32| always && unread.contains(&reg);
            // The same while each attempt reads another context. An error is cleared by the attempt that
            // reports it, so no second context gets it.
            let mut moving = gpu.clone();
            moving.moving = true;
            let (moved, ..) = serve(&mut moving);
            check_contexts(name, &moving, &moved);
            assert!(moved.len() <= errors.len(), "{name}: {moved:x?}");
            let (faults, on, outcome) = serve(&mut gpu);
            check_contexts(name, &gpu, &faults);
            // An ECC status word of a GP100 is cleared with its own bits only. An error in one that
            // is unread for ever stays, and the storm breaker turns the PGRAPH interrupt off.
            let stays: std::vec::Vec<u32> = errors
                .iter()
                .map(|&(at, _)| at)
                .filter(|&at| lost(at) && [HERE + 0x6b8, HERE + 0x4a0].contains(&at))
                .collect();
            assert_eq!(on, stays.is_empty(), "{name}: the interrupt");
            let not_cleared: std::vec::Vec<u32> = gpu.errors.keys().copied().collect();
            assert_eq!(not_cleared, stays, "{name}: not cleared");
            // The errors that the registers still show: in the register of the unit, or in the words
            // that name it, except for an SM, where the word does not say what the error is.
            let seen = errors.iter().filter(|&&(at, _)| {
                let place = at & 0x7ff;
                let in_tpc = at >= 0x50_0000 && at & 0x7fff >= 0x4000;
                let sm = in_tpc && place != 0x84 && place != 0x430;
                let named = !lost(PGRAPH_EXCEPTION) || at >= 0x50_0000;
                let named = named && !(lost(GPC1 + 0x2c90) && at & !0x7fff == GPC1 && !in_tpc);
                let named = named && !(lost(HERE + 0x508) && at & !0x7ff == HERE);
                if sm {
                    !lost(at)
                } else {
                    !lost(at) || named
                }
            });
            let expected = seen.map(|&(_, xid)| xid).max();
            // The recovery acts on the first one.
            assert_eq!(
                faults.first().map(|fault| fault.0),
                expected,
                "{name}: {faults:?}"
            );
            assert_eq!(
                moved.iter().map(|fault| fault.0).max(),
                expected,
                "{name}: {moved:x?}"
            );
            let no_context = lost(FECS_CURRENT_CTX);
            assert!(
                faults.iter().all(|fault| (fault.1 == 0) == no_context),
                "{name}: {faults:x?}"
            );
            // An error that nobody reported leaves a trace in the log.
            if expected.is_none() {
                assert!(unread.contains(&outcome.pgraph_unread), "{name}");
            }
        });
        assert!(count > 3000, "{count}");
    }

    const ANSWERS: [Result<u32, NvStatus>; 3] =
        [Err(NvStatus(0x28)), Ok(u32::MAX), Ok(0xbadf_1300)];

    /// One V100 with these errors and with these registers unread, so many times.
    fn error_gpu(
        errors: &[(u32, u32)],
        unread: &[(u32, u32)],
        answer: Result<u32, NvStatus>,
    ) -> ErrorGpu {
        ErrorGpu {
            boot0: 0x1400_00a1,
            errors: errors.iter().copied().collect(),
            unread: unread
                .iter()
                .map(|&(reg, times)| (reg, answer, times))
                .collect(),
            ..ErrorGpu::default()
        }
    }

    /// The requests of one interrupt: Xid, context and the warp ESR of the request.
    #[derive(Default)]
    struct Requests(std::vec::Vec<(u32, u32, u32)>);

    impl FatalFaultSink for Requests {
        fn can_accept(&mut self) -> bool {
            true
        }
        fn record(&mut self, summary: PgraphExceptionSummary, xid: u32) {
            self.0
                .push((xid, summary.current_ctx, summary.requested_warp_esr()));
        }
    }

    /// The attempts `from..=SWEEP_ATTEMPTS` of the interrupt thread, up to `to`.
    fn attempts(gpu: &mut ErrorGpu, from: u32, to: u32, requests: &mut Requests) -> bool {
        let mut outcome = ServiceOutcome::default();
        for attempt in from..=to {
            outcome.last_attempt = attempt == SWEEP_ATTEMPTS;
            let mut servicer = StormGuardedServicer::new(PMC_BIT_PGRAPH);
            if servicer
                .thread_service_into_with_sink(gpu, &mut outcome, requests)
                .is_ok()
            {
                return servicer.active_mask == PMC_BIT_PGRAPH;
            }
        }
        false
    }

    /// The warp ESR and the global ESR of SM0 and of SM1 of the TPC [`HERE`].
    const PAIRS: [(u32, u32); 2] = [(HERE + 0x730, HERE + 0x734), (HERE + 0x7b0, HERE + 0x7b4)];

    /// The warp ESR of an SM with an MMU_NACK can't be read at first. "Multiple warp errors" next to it
    /// is not known to be an error of its own: each request to stop the channel says MMU_NACK.
    #[test]
    fn multiple_warp_errors_next_to_an_unread_warp_esr_is_no_other_error() {
        for (warp, global) in PAIRS {
            for answer in ANSWERS {
                for times in 1..SWEEP_ATTEMPTS {
                    let errors = [(warp, MMU_NACK), (global, 4)];
                    let mut gpu = error_gpu(&errors, &[(warp, times)], answer);
                    let mut requests = Requests::default();
                    let on = attempts(&mut gpu, 1, SWEEP_ATTEMPTS, &mut requests);
                    let case = std::format!("{warp:x} {answer:x?} {times}");
                    assert_eq!(requests.0, [(13, ErrorGpu::CONTEXT, MMU_NACK)], "{case}");
                    assert!(on && gpu.errors.is_empty(), "{case}");
                }
            }
        }
    }

    /// The global ESR of an SM with an MMU_NACK can't be read. The warp ESR waits for it, and is
    /// not reported twice. The last attempt reports and clears what it has.
    #[test]
    fn an_mmu_nack_with_an_unread_global_esr_waits() {
        for (warp, global) in PAIRS {
            for answer in ANSWERS {
                for times in 1..=SWEEP_ATTEMPTS {
                    let errors = [(warp, MMU_NACK), (global, 4)];
                    let mut gpu = error_gpu(&errors, &[(global, times)], answer);
                    let mut requests = Requests::default();
                    let on = attempts(&mut gpu, 1, SWEEP_ATTEMPTS, &mut requests);
                    let case = std::format!("{global:x} {answer:x?} {times}");
                    assert_eq!(requests.0, [(13, ErrorGpu::CONTEXT, MMU_NACK)], "{case}");
                    assert!(on && gpu.errors.is_empty(), "{case}");
                }
            }
        }
    }

    /// Bits 5 (`trap`) and 8 (error in a trap handler) are reported and cleared by the attempt that
    /// reads them, also next to an unread warp ESR. So is another warp error next to an unread
    /// global ESR. A later attempt, with another context, gets none of it.
    #[test]
    fn a_real_error_of_a_half_read_pair_is_reported_once() {
        for (warp, global) in PAIRS {
            for answer in ANSWERS {
                let trap = [0x20, 0x100, 0x24, 0x104].map(|bits| ((global, bits), warp, 0));
                let other = ((warp, 0xd), global, 0xd);
                for (error, unread, warp_esr) in trap.into_iter().chain([other]) {
                    let mut gpu = error_gpu(&[error], &[(unread, 1)], answer);
                    gpu.moving = true;
                    let mut requests = Requests::default();
                    let on = attempts(&mut gpu, 1, SWEEP_ATTEMPTS, &mut requests);
                    let case = std::format!("{error:x?} {answer:x?}");
                    let request = (13, ErrorGpu::CONTEXT + 1, warp_esr);
                    assert_eq!(requests.0, [request], "{case}");
                    assert!(on && gpu.errors.is_empty(), "{case}");
                }
            }
        }
    }

    /// A held pair makes the attempt fail and stays, also if the context changes. The attempt that
    /// reads both words makes one request. The other SM and an ECC error of the TPC are not held.
    #[test]
    fn a_held_sm_pair_makes_one_request() {
        for (pair, (warp, global)) in PAIRS.into_iter().enumerate() {
            let other = PAIRS[1 - pair];
            for answer in ANSWERS {
                for unread in [warp, global] {
                    let errors = [(warp, MMU_NACK), (global, 4)];
                    let mut gpu = error_gpu(&errors, &[(unread, 1)], answer);
                    gpu.moving = true;
                    let mut requests = Requests::default();
                    let case = std::format!("{unread:x} {answer:x?}");
                    assert!(!attempts(&mut gpu, 1, 1, &mut requests), "{case}");
                    assert_eq!(requests.0, [], "{case}");
                    assert_eq!(gpu.errors.len(), 2, "{case}");
                    attempts(&mut gpu, 2, SWEEP_ATTEMPTS, &mut requests);
                    // The mock counts the contexts from the first attempt.
                    let request = (13, ErrorGpu::CONTEXT + 2, MMU_NACK);
                    assert_eq!(requests.0, [request], "{case}");

                    let near = [(other.0, 0xe), (HERE + 0x358, 0x2000)];
                    let all = [&errors[..], &near[..]].concat();
                    let mut gpu = error_gpu(&all, &[(unread, 1)], answer);
                    let mut requests = Requests::default();
                    attempts(&mut gpu, 1, 1, &mut requests);
                    assert_eq!(requests.0, [(48, ErrorGpu::CONTEXT, 0xe)], "{case}");
                    let left: std::vec::Vec<u32> = gpu.errors.keys().copied().collect();
                    assert_eq!(left, [warp, global], "{case}");
                }
            }
        }
    }

    /// The sweep of a recovery, which resets every unit. A held pair stays while the interrupt can
    /// still serve it. Else the last attempt reports it with its context and clears it.
    #[test]
    fn a_forced_sweep_keeps_a_held_sm_pair_or_reports_it() {
        for (warp, global) in PAIRS {
            for answer in ANSWERS {
                for (unread, warp_esr) in [(warp, 0), (global, MMU_NACK)] {
                    let errors = [(warp, MMU_NACK), (global, 4)];
                    for served_later in [true, false] {
                        let mut gpu = error_gpu(&errors, &[(unread, u32::MAX)], answer);
                        let mut requests = Requests::default();
                        let result = sweep_pgraph_exceptions(
                            &mut gpu,
                            true,
                            &|_| served_later,
                            &mut requests,
                            &mut 0,
                            || {},
                        );
                        let case = std::format!("{unread:x} {answer:x?} {served_later}");
                        assert_eq!(result.is_ok(), !served_later, "{case}");
                        if served_later {
                            assert_eq!(requests.0, [], "{case}");
                            assert_eq!(gpu.errors.len(), 2, "{case}");
                        } else {
                            let request = (13, ErrorGpu::CONTEXT, warp_esr);
                            assert_eq!(requests.0, [request], "{case}");
                            assert!(gpu.errors.is_empty(), "{case}");
                        }
                    }
                }
            }
        }
    }

    /// The warp ESR stays unread. Only the last attempt takes "multiple warp errors" for an error of
    /// its own: it clears the pair, so without the request the fault would be lost.
    #[test]
    fn multiple_warp_errors_next_to_a_warp_esr_that_stays_unread_stops_the_channel() {
        for (warp, global) in PAIRS {
            for answer in ANSWERS {
                let errors = [(warp, MMU_NACK), (global, 4)];
                let mut gpu = error_gpu(&errors, &[(warp, u32::MAX)], answer);
                let case = std::format!("{warp:x} {answer:x?}");
                let mut requests = Requests::default();
                attempts(&mut gpu, 1, SWEEP_ATTEMPTS - 1, &mut requests);
                assert_eq!(requests.0, [], "{case}");
                assert_eq!(gpu.errors.len(), 2, "{case}");
                let on = attempts(&mut gpu, SWEEP_ATTEMPTS, SWEEP_ATTEMPTS, &mut requests);
                assert_eq!(requests.0, [(13, ErrorGpu::CONTEXT, 0)], "{case}");
                assert!(on && gpu.errors.is_empty(), "{case}");
            }
        }
    }

    /// Without the chip id no SM register and no MPC ESR is written, also by the last attempt and by
    /// the forced sweep: each chip has others. The unit and GPC registers are written as before.
    #[test]
    fn an_sm_register_is_written_only_on_a_known_chip() {
        let sm: std::vec::Vec<u32> = GV100_SM_REGS
            .iter()
            .chain(&GP10X_SM_REGS)
            .map(|reg| reg.0)
            .chain([0x430])
            .collect();
        // The offset in a TPC of a write to the SM range, broadcast or of one TPC.
        let sm_write = |reg: u32| {
            let broadcast = (0x41_9800..0x41_a000).contains(&reg);
            let tpc = (0x50_0000..0x53_0000).contains(&reg) && reg & 0x7fff >= 0x4000;
            (broadcast || tpc) && sm.contains(&(reg & 0x7ff))
        };
        for boot0 in [0x1400_00a1, 0x1370_00a1, 0x1170_00a1] {
            for force_all in [false, true] {
                // The chip id: right, unread, and `PMC_BOOT_42` with 0, a GV11B or a TU102.
                for id in [
                    Some(boot0),
                    None,
                    Some(0),
                    Some(0x1500_00a1),
                    Some(0x1620_00a1),
                ] {
                    let known = id == Some(boot0);
                    // An SM error, an MPC error and a TPC with an unread word.
                    let warp = HERE + if boot0 == 0x1400_00a1 { 0x730 } else { 0x648 };
                    let errors = [(warp, 0xe), (HERE + 0x430, 1)];
                    let mut unread = std::vec![(THERE + 0x508, u32::MAX)];
                    if !known {
                        unread.push((PMC_BOOT_0, u32::MAX));
                    }
                    if id.is_none() {
                        unread.push((PMC_BOOT_42, u32::MAX));
                    }
                    let mut gpu = error_gpu(&errors, &unread, Ok(u32::MAX));
                    gpu.boot0 = id.unwrap_or(boot0);
                    let mut summary = PgraphExceptionSummary::default();
                    let result = clear_pgraph_exceptions_capturing(
                        &mut gpu,
                        force_all,
                        &|_| false,
                        &mut summary,
                    );
                    assert_eq!(result, Ok(()));
                    let written = gpu.writes.iter().filter(|&&reg| sm_write(reg)).count();
                    let case = (boot0, force_all, id);
                    assert_eq!(written != 0, known, "{case:x?}: {:x?}", gpu.writes);
                    assert_eq!(gpu.writes.contains(&0x41_9c30), known, "{case:x?}");
                    assert!(gpu.writes.contains(&0x41_8900), "{case:x?}");
                    assert_eq!(summary.unread == PMC_BOOT_42, !known, "{case:x?}");
                    // What is left is still there for the next read.
                    assert_eq!(gpu.errors.contains_key(&warp), !known, "{case:x?}");
                }
            }
        }
    }

    /// An MPC error with a chip id that never answers: no write clears it, so it is not reported and
    /// stops no channel. It stays, and the storm breaker turns PGRAPH off. A PE error next to it is
    /// reported once. If the id is right at the next interrupt, that one reports the MPC error once.
    #[test]
    fn an_mpc_error_of_an_unknown_chip_is_reported_only_when_it_is_cleared() {
        let (mpc, pe) = (HERE + 0x430, HERE + 0x84);
        for answer in ANSWERS {
            for (errors, first) in [
                (&[(mpc, 1)][..], &[][..]),
                (&[(mpc, 1), (pe, 1)], &[(13, ErrorGpu::CONTEXT)]),
            ] {
                let unread = [(PMC_BOOT_0, u32::MAX), (PMC_BOOT_42, u32::MAX)];
                let mut gpu = error_gpu(errors, &unread, answer);
                let (faults, on, outcome) = serve(&mut gpu);
                assert_eq!(faults, first, "{answer:x?}");
                assert_eq!((on, outcome.pgraph_unread), (false, PMC_BOOT_42));
                assert!(gpu.errors.keys().eq([&mpc]), "{answer:x?}");
                gpu.unread.clear();
                assert_eq!(serve(&mut gpu).0, [(13, ErrorGpu::CONTEXT)], "{answer:x?}");
                assert!(gpu.errors.is_empty(), "{answer:x?}");
            }
        }
    }

    /// The interrupt with a chip id that never answers, or that names no chip with these registers: it
    /// reports no SM error and keeps it, and the storm breaker turns PGRAPH off. If the id is right at
    /// the next interrupt, that one reports it.
    #[test]
    fn an_sm_error_of_an_unknown_chip_stays_for_the_next_interrupt() {
        let warp = HERE + 0x730;
        for answer in ANSWERS {
            // How often `PMC_BOOT_0` and `PMC_BOOT_42` are unread, and what they answer else.
            for (boot, boot42, id) in [
                (u32::MAX, u32::MAX, 0x1400_00a1),
                (u32::MAX, 0, 0),
                (u32::MAX, 0, 0x1500_00a1),
                (0, 0, 0),
                (0, 0, 0x1620_00a1),
            ] {
                let unread = [(PMC_BOOT_0, boot), (PMC_BOOT_42, boot42)];
                let mut gpu = error_gpu(&[(warp, 0xe)], &unread, answer);
                gpu.boot0 = id;
                let (faults, on, outcome) = serve(&mut gpu);
                assert_eq!(
                    (faults, on, outcome.pgraph_unread),
                    (std::vec![], false, PMC_BOOT_42)
                );
                assert!(gpu.errors.contains_key(&warp), "{id:x} {answer:x?}");
                gpu.unread.clear();
                gpu.boot0 = 0x1400_00a1;
                assert_eq!(serve(&mut gpu).0, [(13, ErrorGpu::CONTEXT)], "{answer:x?}");
                assert!(gpu.errors.is_empty(), "{id:x} {answer:x?}");
            }
        }
    }

    /// The errors of a Tesla V100, where `TPC+0x64c` answers `0xbadf5040`: a bad pointer (warp error
    /// `0x10`) and a shader `trap` (only `BPT_PAUSE`, bit 5 of the global ESR), on each SM. One attempt
    /// reports one Xid 13 for the current channel and clears the error. No register is unread.
    #[test]
    fn a_v100_shader_error_needs_one_attempt() {
        for error in [(0x730, 0x10), (0x7b0, 0x10), (0x734, 0x20), (0x7b4, 0x20)] {
            let mut gpu = error_gpu(&[(HERE + error.0, error.1)], &[], Ok(0));
            let (faults, on, outcome) = serve(&mut gpu);
            assert_eq!(faults, [(13, ErrorGpu::CONTEXT)], "{error:x?}");
            assert_eq!(gpu.attempts.len(), 1, "{error:x?}");
            assert!(on && gpu.errors.is_empty());
            assert_eq!(outcome.pgraph_unread, 0);
            assert!(!gpu.writes.contains(&0x41_9e4c));
        }
    }

    /// The PE error behind an unread TPC word is reported before the cleanup of all resets it. The
    /// reset and enable bits are no error.
    #[test]
    fn a_pe_error_behind_an_unread_tpc_word_is_reported() {
        for answer in ANSWERS {
            for (esr, xid) in [(0xc000_0100, true), (0xc000_0000, false)] {
                let regs = [(HERE + 0x84, esr)];
                let mut gpu = error_gpu(&regs, &[(HERE + 0x508, u32::MAX)], answer);
                let expected: &[_] = if xid { &[(13, ErrorGpu::CONTEXT)] } else { &[] };
                let result = sweep(&mut gpu, true, false);
                assert_eq!(result, (true, expected.to_vec()), "{esr:x} {answer:x?}");
            }
        }
    }

    /// Without the chip id the sweep names `PMC_BOOT_42`: the address of `PMC_BOOT_0` is 0.
    #[test]
    fn an_unread_chip_id_is_in_the_log() {
        for answer in ANSWERS {
            let unread = [(PMC_BOOT_0, u32::MAX), (PMC_BOOT_42, u32::MAX)];
            let mut gpu = error_gpu(&[(GPC1 + 0x420, 1)], &unread, answer);
            let (.., outcome) = serve(&mut gpu);
            assert_eq!(outcome.pgraph_unread, PMC_BOOT_42, "{answer:x?}");
        }
    }

    /// The SM registers are not read or cleared while the chip is unknown: each chip has others. An
    /// attempt without the chip leaves them to the next one. If it is never known, the breakpoint mask of
    /// a GP107 at Volta's CBU ECC offset is no Xid 48.
    #[test]
    fn an_sm_register_is_read_only_on_a_known_chip() {
        for answer in ANSWERS {
            for (boot0, reads, reg, value, expected) in [
                (0x1400_00a1, 1, 0x730, 0xe, &[(13, ErrorGpu::CONTEXT)][..]),
                (0x1370_00a1, u32::MAX, 0x638, 0x17f, &[]),
            ] {
                let unread = [(PMC_BOOT_0, reads), (PMC_BOOT_42, reads)];
                let mut gpu = error_gpu(&[(HERE + reg, value)], &unread, answer);
                gpu.boot0 = boot0;
                assert_eq!(serve(&mut gpu).0, expected, "{answer:x?}");
            }
        }
    }

    /// GP100: the cleanup finds a PE error in TPC 0, then an ECC error in TPC 1. The detail names
    /// TPC 1, also if TPC 2 had a warp error before.
    #[test]
    fn an_ecc_error_that_the_cleanup_found_takes_the_detail() {
        let (tpc0, tpc1) = (GPC1 + 0x4000, GPC1 + 0x4800);
        for answer in ANSWERS {
            for warp in [0, 0xe] {
                let errors = [
                    (tpc0 + 0x84, 0x100),
                    (tpc1 + 0x6b8, 0x100),
                    (HERE + 0x648, warp),
                ];
                let unread = [(tpc0 + 0x508, u32::MAX), (tpc1 + 0x6b8, 1)];
                let mut gpu = error_gpu(&errors[..2 + usize::from(warp != 0)], &unread, answer);
                gpu.boot0 = 0x1300_00a1;
                let mut summary = PgraphExceptionSummary::default();
                // One attempt: a second one would read the status word in its capture.
                let cleared =
                    clear_pgraph_exceptions_capturing(&mut gpu, true, &|_| false, &mut summary);
                assert_eq!(cleared, Ok(()));
                assert_eq!(summary.sm_ecc_uncorrected, SM_ECC_UNIT_LRF);
                assert_eq!(summary.gpc_detail, 0x1100_0000, "{warp:x} {answer:x?}");
            }
        }
    }

    /// An attempt finds a fatal error and fails, and the interrupt is gone at the next one. The
    /// error is reported once. The log names the register that the attempt could not read, also if
    /// that hid the error.
    #[test]
    fn an_error_of_a_failed_attempt_is_reported_when_the_interrupt_is_gone() {
        for answer in ANSWERS {
            let unread = [(HERE + 0x358, 1)];
            let mut gpu = error_gpu(&[(0x40_4000, 1), (HERE + 0x730, 0xe)], &unread, answer);
            let mut outcome = ServiceOutcome::default();
            let mut faults = Faults::new();
            let mut servicer = StormGuardedServicer::new(PMC_BIT_PGRAPH);
            let first = servicer.thread_service_into_with_sink(&mut gpu, &mut outcome, &mut faults);
            assert!(first.is_err(), "{answer:x?}");
            assert_eq!(faults, [(13, ErrorGpu::CONTEXT)], "{answer:x?}");
            gpu.errors.clear();
            for _ in 0..2 {
                let next =
                    servicer.thread_service_into_with_sink(&mut gpu, &mut outcome, &mut faults);
                assert_eq!(next, Ok(()));
                assert_eq!(faults, [(13, ErrorGpu::CONTEXT)], "{answer:x?}");
            }
            assert_eq!(outcome.pgraph_unread, HERE + 0x358);

            let mut gpu = error_gpu(&[(HERE + 0x730, 0xe)], &[(HERE + 0x730, 1)], answer);
            let mut outcome = ServiceOutcome::default();
            let first = servicer.thread_service_into_with_sink(&mut gpu, &mut outcome, &mut ());
            assert!(first.is_err());
            gpu.errors.clear();
            let next = servicer.thread_service_into_with_sink(&mut gpu, &mut outcome, &mut ());
            assert_eq!((next, outcome.fatal_xid), (Ok(()), 0));
            assert_eq!(outcome.pgraph_unread, HERE + 0x730, "{answer:x?}");
        }
    }

    /// The log names a register that the last attempt could not read, and not one that a later attempt
    /// reads.
    #[test]
    fn a_register_that_a_later_attempt_reads_is_not_named() {
        for answer in ANSWERS {
            for times in 0..=SWEEP_ATTEMPTS {
                let unread = [(HERE + 0x358, times)];
                let mut gpu = error_gpu(&[(HERE + 0x730, 0xe)], &unread, answer);
                gpu.errors.insert(HERE + 0x358, 1);
                let (faults, on, outcome) = serve(&mut gpu);
                assert_eq!(faults, [(13, ErrorGpu::CONTEXT)], "{times} {answer:x?}");
                assert!(on, "{times} {answer:x?}");
                let named = if times == SWEEP_ATTEMPTS {
                    HERE + 0x358
                } else {
                    0
                };
                assert_eq!(outcome.pgraph_unread, named, "{times} {answer:x?}");
            }
        }
    }

    /// A unit whose mask of TPCs and error register are unread is left. One that its mask names gets
    /// its start-up value. Nothing is written to a unit that is not there.
    #[test]
    fn an_unread_unit_of_unknown_existence_is_left() {
        const ALWAYS: u32 = u32::MAX;
        let (mask, ppc1, pe) = (GPC1 + 0xc34, GPC1 + 0x3238, HERE + 0x84);
        let words = [(HERE + 0x508, ALWAYS), (pe, ALWAYS)];
        for answer in ANSWERS {
            // The sweep of all, with this error and these unread registers.
            let left = |error: u32, unread: &[(u32, u32)]| {
                let mut gpu = error_gpu(&[(error, 1)], unread, answer);
                assert!(sweep(&mut gpu, true, false).0);
                let absent = GPC1 + 0x4000 + 4 * 0x800..GPC1 + 0x8000;
                assert!(!gpu.writes.iter().any(|reg| absent.contains(reg)));
                !gpu.errors.is_empty()
            };
            assert!(left(ppc1, &[(mask, ALWAYS), (ppc1, ALWAYS)]));
            assert!(!left(ppc1, &[(mask, ALWAYS)]));
            assert!(!left(pe, &words));
            assert!(left(pe, &[words[0], words[1], (mask, ALWAYS)]));
            // Without the word of the GPC all seven TPCs are read. The last three are not there.
            assert!(!left(HERE + 0x730, &[(GPC1 + 0x2c90, ALWAYS)]));
        }
    }

    /// The register can be read only at the last attempt, which still reports the error.
    #[test]
    fn an_error_that_only_the_last_attempt_reads_is_reported() {
        for answer in ANSWERS {
            for (reg, error, xid) in [
                (THERE + 0x730, (THERE + 0x730, 0xe), 13),
                (FECS_CURRENT_CTX, (THERE + 0x730, 0xe), 13),
                (THERE + 0x358, (THERE + 0x358, 0x2000), 48),
            ] {
                let mut gpu = error_gpu(&[error], &[(reg, 3)], answer);
                let (faults, on, _) = serve(&mut gpu);
                assert_eq!(faults, [(xid, ErrorGpu::CONTEXT)], "{reg:x} {answer:x?}");
                assert!(on && gpu.errors.is_empty());
            }
        }
    }

    /// The word that names the units and the error register of the unit are unread for ever.
    #[test]
    fn a_unit_that_no_register_shows_does_not_turn_the_interrupt_off() {
        for answer in ANSWERS {
            let unread = [(PGRAPH_EXCEPTION, u32::MAX), (0x40_4000, u32::MAX)];
            let mut gpu = error_gpu(&[(0x40_4000, 1)], &unread, answer);
            let (faults, on, outcome) = serve(&mut gpu);
            assert!(
                faults.is_empty() && on && gpu.errors.is_empty(),
                "{answer:x?}"
            );
            assert_eq!(outcome.pgraph_unread, PGRAPH_EXCEPTION);
        }
    }

    /// The recovery of a channel leaves what it can't read to the interrupt, which reports it. An error
    /// that it can read without the word that names it is reported by the recovery itself.
    #[test]
    fn a_recovery_does_not_clear_what_it_could_not_read() {
        for answer in ANSWERS {
            for reg in [PGRAPH_EXCEPTION, FECS_CURRENT_CTX, THERE + 0x730] {
                let error = (THERE + 0x730, 0xe);
                let mut gpu = error_gpu(&[error], &[(reg, SWEEP_ATTEMPTS)], answer);
                let (through, mut faults) = sweep(&mut gpu, false, true);
                assert!(!through);
                let found = reg == PGRAPH_EXCEPTION;
                assert_eq!((faults.len(), gpu.errors.is_empty()), (found.into(), found));
                let (later, on, _) = serve(&mut gpu);
                faults.extend(later);
                assert_eq!(faults, [(13, ErrorGpu::CONTEXT)], "{reg:x} {answer:x?}");
                assert!(on && gpu.errors.is_empty());
            }
        }
    }

    /// What a failed attempt found is reported with its context, also if no later attempt can read it.
    #[test]
    fn an_error_of_a_failed_attempt_is_not_lost() {
        const LRF: u32 = THERE + 0x358;
        let front_end = (0x40_4000, 1);
        let gone = [PGRAPH_EXCEPTION, 0x40_4000, FECS_CURRENT_CTX];
        for answer in ANSWERS {
            // The errors, what the first attempt can't read, what the later ones can't, and the fault.
            // The last one is behind an unread context, and can't be read itself after that: only the log
            // has its register.
            let owner = ErrorGpu::CONTEXT;
            for (errors, first, later, fault) in [
                (
                    &[front_end][..],
                    PGRAPH_EXCEPTION1,
                    &gone[..],
                    Some((13, owner)),
                ),
                (&[front_end, (LRF, 0)], LRF, &gone, Some((13, owner))),
                (&[front_end, (LRF, 0)], LRF, &[ALL], Some((13, owner))),
                (&[(LRF, 0x2000)], FECS_CURRENT_CTX, &[LRF], None),
            ] {
                let mut gpu = error_gpu(errors, &[(first, u32::MAX)], answer);
                let mut outcome = ServiceOutcome::default();
                let mut faults = Faults::new();
                for attempt in 1..=SWEEP_ATTEMPTS {
                    outcome.last_attempt = attempt == SWEEP_ATTEMPTS;
                    let mut servicer = StormGuardedServicer::new(PMC_BIT_PGRAPH);
                    let result =
                        servicer.thread_service_into_with_sink(&mut gpu, &mut outcome, &mut faults);
                    if result.is_ok() {
                        break;
                    }
                    gpu.unread = later.iter().map(|&reg| (reg, answer, u32::MAX)).collect();
                }
                assert_eq!(faults.first().copied(), fault, "{later:x?} {answer:x?}");
                assert!(faults.len() <= 1);
                if fault.is_none() {
                    assert_eq!(outcome.pgraph_unread, LRF);
                }
            }
        }
    }

    /// The first attempt clears an SM error and fails on an unread register, before it turns the
    /// front end on. The next one finds `PGRAPH_INTR` at 0 and does it. A scan without an
    /// interrupt leaves the front end alone.
    #[test]
    fn a_failed_attempt_does_not_leave_the_front_end_off() {
        for answer in ANSWERS {
            for errors in [&[(HERE + 0x730, 0xe)][..], &[]] {
                let mut gpu = error_gpu(errors, &[(HERE + 0x358, u32::MAX)], answer);
                let (_, armed, _) = serve(&mut gpu);
                assert!(armed);
                assert_eq!(
                    gpu.writes.contains(&PGRAPH_FIFO),
                    !errors.is_empty(),
                    "{answer:x?}"
                );
            }
        }
    }

    /// The word that turns the front end on is not written while it is unread. A later attempt that
    /// reads it does the write. If no attempt reads it, the interrupt stays on and the log gets the
    /// register.
    #[test]
    fn an_unread_front_end_word_is_not_written_back() {
        for answer in ANSWERS {
            for times in [0, 1, SWEEP_ATTEMPTS - 1, u32::MAX] {
                let mut gpu = error_gpu(&[(HERE + 0x730, 0xe)], &[(PGRAPH_FIFO, times)], answer);
                let (faults, armed, outcome) = serve(&mut gpu);
                assert_eq!(faults, [(13, ErrorGpu::CONTEXT)], "{times} {answer:x?}");
                assert!(armed && gpu.errors.is_empty(), "{times} {answer:x?}");
                let writes = gpu.writes.iter().filter(|&&reg| reg == PGRAPH_FIFO).count();
                let read = times < SWEEP_ATTEMPTS;
                assert_eq!(writes, usize::from(read), "{times} {answer:x?}");
                let unread = if read { 0 } else { PGRAPH_FIFO };
                assert_eq!(outcome.pgraph_unread, unread, "{times} {answer:x?}");
            }
        }
    }

    /// `PGRAPH_INTR` can't be read, as during a reset of GR0. It is no error and no word to write back.
    /// If the attempts end with it, only PGRAPH is turned off, and PFIFO stays on. All ones is a GPU
    /// that is gone.
    #[test]
    fn an_unread_pgraph_intr_does_not_turn_pfifo_off() {
        for (word, times) in [
            (0xbadf_1201, 1),
            (0xbadf_1201, SWEEP_ATTEMPTS),
            (0xbadf_1201, u32::MAX),
            (u32::MAX, u32::MAX),
        ] {
            let mut gpu = error_gpu(&[(0x40_4000, 1)], &[(PGRAPH_INTR, times)], Ok(word));
            let mut outcome = ServiceOutcome::default();
            let mut faults = Faults::new();
            let mut result = Ok(());
            let mut servicer = StormGuardedServicer::new(0);
            for attempt in 1..=SWEEP_ATTEMPTS {
                outcome.last_attempt = attempt == SWEEP_ATTEMPTS;
                servicer = StormGuardedServicer::new(PMC_BIT_PFIFO | PMC_BIT_PGRAPH);
                result =
                    servicer.thread_service_into_with_sink(&mut gpu, &mut outcome, &mut faults);
                if result.is_ok() {
                    break;
                }
            }
            assert!(!gpu.writes.contains(&PGRAPH_INTR) || times < SWEEP_ATTEMPTS);
            if word == u32::MAX {
                assert!(result.is_err());
                continue;
            }
            assert_eq!(result, Ok(()), "{times}");
            let found = times < SWEEP_ATTEMPTS;
            assert_eq!(faults.len(), usize::from(found), "{times}");
            let on = if found {
                PMC_BIT_PFIFO | PMC_BIT_PGRAPH
            } else {
                PMC_BIT_PFIFO
            };
            assert_eq!(servicer.active_mask, on, "{times}");
            assert_eq!(gpu.armed, on, "{times}");
            assert_eq!(
                outcome.pgraph_unread,
                if found { 0 } else { PGRAPH_INTR },
                "{times}"
            );
        }
    }

    /// The first attempt finds an error of one channel, and can't read an ECC status. At the next one
    /// another channel is current and has an ECC error. Each channel gets its own report.
    #[test]
    fn errors_of_two_attempts_go_to_two_channels() {
        const OTHER: u32 = 0x8000_0999;
        for answer in ANSWERS {
            let mut gpu = error_gpu(&[(0x40_4000, 1)], &[(THERE + 0x358, 1)], answer);
            gpu.errors.insert(THERE + 0x358, 1);
            let mut outcome = ServiceOutcome::default();
            let mut faults = Faults::new();
            let mut attempt = |gpu: &mut ErrorGpu| {
                let mut servicer = StormGuardedServicer::new(PMC_BIT_PGRAPH);
                servicer.thread_service_into_with_sink(gpu, &mut outcome, &mut faults)
            };
            assert!(attempt(&mut gpu).is_err());
            gpu.errors.insert(HERE + 0x358, 0x2000);
            gpu.unread.push((FECS_CURRENT_CTX, Ok(OTHER), u32::MAX));
            assert_eq!(attempt(&mut gpu), Ok(()));
            assert_eq!(
                faults,
                [(13, ErrorGpu::CONTEXT), (48, OTHER)],
                "{answer:x?}"
            );
        }
    }

    /// An error comes while the context can't be read. That attempt clears nothing, also if an earlier
    /// one had a context, and the next one gives the error to the context that it reads.
    #[test]
    fn an_attempt_without_a_context_clears_nothing() {
        const OTHER: u32 = 0x8000_0999;
        const LRF: u32 = THERE + 0x358;
        for answer in ANSWERS {
            let mut gpu = error_gpu(&[(0x40_4000, 1), (LRF, 1)], &[(LRF, 1)], answer);
            let mut outcome = ServiceOutcome::default();
            let mut faults = Faults::new();
            let mut attempt = |gpu: &mut ErrorGpu| {
                let mut servicer = StormGuardedServicer::new(PMC_BIT_PGRAPH);
                servicer.thread_service_into_with_sink(gpu, &mut outcome, &mut faults)
            };
            assert!(attempt(&mut gpu).is_err());
            gpu.errors.insert(HERE + 0x730, 0xe);
            gpu.unread = std::vec![
                (FECS_CURRENT_CTX, answer, 1),
                (FECS_CURRENT_CTX, Ok(OTHER), 1)
            ];
            assert!(attempt(&mut gpu).is_err());
            assert!(gpu.errors.contains_key(&(HERE + 0x730)), "{answer:x?}");
            assert_eq!(attempt(&mut gpu), Ok(()));
            assert_eq!(
                faults,
                [(13, ErrorGpu::CONTEXT), (13, OTHER)],
                "{answer:x?}"
            );
        }
    }

    /// The first attempt can't read the context of a fatal error. The next one reads the context of
    /// another channel, and shows no fatal error: that channel gets none. No register is unread at the
    /// end.
    #[test]
    fn a_context_that_shows_no_fatal_error_does_not_get_the_one_of_an_attempt_without_a_context() {
        // An ECC error that the hardware corrected.
        let harmless = (THERE + 0x358, 1);
        for answer in ANSWERS {
            for error in [(0x40_4000, 1), (HERE + 0x358, 0x2000)] {
                let mut outcome = ServiceOutcome::default();
                let mut faults = Faults::new();
                let mut attempt = |errors: &[(u32, u32)], context| {
                    let mut gpu = error_gpu(errors, &[(FECS_CURRENT_CTX, u32::MAX)], context);
                    let mut servicer = StormGuardedServicer::new(PMC_BIT_PGRAPH);
                    servicer.thread_service_into_with_sink(&mut gpu, &mut outcome, &mut faults)
                };
                assert!(attempt(&[error], answer).is_err());
                assert_eq!(attempt(&[harmless], Ok(0x8000_0999)), Ok(()));
                assert_eq!(faults, [], "{answer:x?}");
                assert_eq!(outcome.pgraph_unread, 0);
            }
        }
    }

    /// The last attempt can't read the word that names a unit. An error that only its cleanup finds, in
    /// the register of that unit, gets the context of this attempt, and nothing of the one before it,
    /// which could not read the context of its front end error.
    #[test]
    fn an_error_that_only_the_cleanup_finds_keeps_the_context_of_its_attempt() {
        const OTHER: u32 = 0x8000_0999;
        const V100: u32 = 0x1400_00a1;
        const P100: u32 = 0x1300_00a1;
        const TPC: u32 = HERE + 0x508;
        const GPC: u32 = GPC1 + 0x2c90;
        const LRF: u32 = HERE + 0x6b8;
        const ALWAYS: u32 = u32::MAX;
        let check =
            |boot0, new: (u32, u32), unread: &[(u32, u32)], context, faults: &[(u32, u32)]| {
                for answer in ANSWERS {
                    let mut outcome = ServiceOutcome::default();
                    let mut found = Faults::new();
                    let mut attempt = |gpu: &mut ErrorGpu, last_attempt| {
                        gpu.boot0 = boot0;
                        outcome.last_attempt = last_attempt;
                        StormGuardedServicer::new(PMC_BIT_PGRAPH).thread_service_into_with_sink(
                            gpu,
                            &mut outcome,
                            &mut found,
                        )
                    };
                    let mut gpu =
                        error_gpu(&[(0x40_4000, 1)], &[(FECS_CURRENT_CTX, ALWAYS)], answer);
                    assert!(attempt(&mut gpu, false).is_err());
                    let mut gpu = error_gpu(&[new], unread, answer);
                    gpu.unread.push((FECS_CURRENT_CTX, context, ALWAYS));
                    assert_eq!(attempt(&mut gpu, true), Ok(()));
                    assert_eq!(found, faults, "{new:x?} {unread:x?} {answer:x?}");
                    assert!(gpu.errors.is_empty());
                }
            };

        let other = Ok(OTHER);
        for (reg, word) in [
            (HERE + 0x84, TPC),
            (HERE + 0x430, TPC),
            (GPC1 + 0x420, GPC),
            (GPC1 + 0x900, GPC),
            (GPC1 + 0x824, GPC),
            (GPC1 + 0x3038, GPC),
            (0x40_7020, PGRAPH_EXCEPTION),
        ] {
            let unread = [(word, ALWAYS)];
            check(V100, (reg, 0x100), &unread, other, &[(13, OTHER)]);
            // The reset and enable bits are no error, and an unread register does not say that there
            // is one.
            check(V100, (reg, 0xc000_0000), &unread, other, &[]);
            let both = [(word, ALWAYS), (reg, ALWAYS)];
            check(V100, (reg, 0x100), &both, other, &[]);
            // An unread context is none.
            for context in ANSWERS {
                check(V100, (reg, 0x100), &unread, context, &[(13, 0)]);
            }
        }

        // A GP100 has ECC errors that can be read only in the cleanup.
        let once = [(LRF, 1)];
        check(P100, (LRF, 0x100), &once, other, &[(48, OTHER)]);
        check(P100, (LRF, 0x010), &once, other, &[]);
        // The error of a unit that is not fatal.
        let unread = [(PGRAPH_EXCEPTION, ALWAYS)];
        check(V100, (0x40_a790, 0x100), &unread, other, &[]);

        // A later write fails.
        let mut gpu = Gp100Ecc::new(&[(1, 2, 0x100, 0x010)]);
        gpu.base.set(FECS_CURRENT_CTX, OTHER);
        gpu.answers.insert(LRF, [Ok(0x010)].into());
        gpu.fail_write = Some(HERE + 0x4a0);
        let mut summary = PgraphExceptionSummary::default();
        let result = clear_pgraph_exceptions_capturing(&mut gpu, false, &|_| false, &mut summary);
        assert!(matches!(
            result,
            Err(PgraphClearPhaseError::CleanupFailed(_))
        ));
        assert_eq!(
            (summary.fatal_xid_code(), summary.current_ctx),
            (Some(48), OTHER)
        );
    }

    /// Without an answer from the GPU the interrupt thread must not try all the registers.
    #[test]
    fn a_dead_bus_ends_the_interrupt_after_few_reads() {
        for answer in [Err(NvStatus(0x28)), Ok(u32::MAX)] {
            let mut gpu = error_gpu(&[(0x40_4000, 1)], &[(ALL, u32::MAX)], answer);
            let (faults, on, _) = serve(&mut gpu);
            assert!(faults.is_empty() && !on);
            assert!(gpu.reads <= 16, "{}", gpu.reads);
        }
    }

    /// An attempt leaves an unread register as it is, and clears the same register of the TPCs that
    /// could be read. The last attempt clears it too.
    #[test]
    fn an_attempt_clears_only_what_it_read_and_the_last_one_the_rest() {
        const TPC1: u32 = 0x0050_4000 + 0x800;
        const TPC2: u32 = TPC1 + 0x800;
        for (boot0, warp) in [(0x1400_00a1, 0x730), (0x1370_00a1, 0x648)] {
            let new = |regs: &[(u32, u32)]| {
                let mut gpu = FakeGpu::new();
                gpu.set(PMC_BOOT_0, boot0);
                gpu.set(PGRAPH_EXCEPTION, PGRAPH_EX_GPC);
                gpu.set(PGRAPH_EXCEPTION1, 1);
                gpu.set(FECS_CURRENT_CTX, 0x8000_0200);
                gpu.set(TPC1 + 0x508, 2);
                gpu.set(TPC2 + 0x508, 2);
                for &(reg, value) in regs {
                    gpu.set(reg, value);
                }
                gpu
            };
            // Returns whether something is left, the first unread register and the warp ESR.
            let attempt = |gpu: &mut FakeGpu, last: bool| {
                let mut summary = PgraphExceptionSummary::default();
                let result =
                    clear_pgraph_exceptions_capturing(gpu, false, &|_| !last, &mut summary);
                (result.is_err(), summary.unread, summary.warp_esr)
            };

            // The warp ESR of TPC 1 can't be read, TPC 2 has an error.
            let unread = [(TPC1 + warp, 0xbadf_1300), (TPC2 + warp, 0xe)];
            let mut gpu = new(&unread);
            assert_eq!(attempt(&mut gpu, false), (true, TPC1 + warp, 0xe));
            assert_eq!(gpu.get(TPC1 + warp), 0xbadf_1300);
            assert_eq!(gpu.get(TPC2 + warp), 0);
            assert!(!gpu.regs.contains_key(&(BCAST_TPC_BASE + warp)));
            // The units outside the SMs were read, and are cleared.
            assert_ne!(gpu.get(0x0041_9c30), 0);
            assert_eq!(gpu.get(0x0041_8900), HWW_ENABLE);
            assert!(!attempt(&mut gpu, true).0);
            assert!(gpu.regs.contains_key(&(BCAST_TPC_BASE + warp)));

            // The word of the GPC can't be read: its units stay as they are.
            let mut gpu = new(&[(0x0050_2c90, u32::MAX)]);
            assert_eq!(attempt(&mut gpu, false), (true, 0x0050_2c90, 0));
            assert_eq!(gpu.get(0x0041_8900), 0);
            attempt(&mut gpu, true);
            assert_eq!(gpu.get(0x0041_8900), HWW_ENABLE);

            // A PPC that the GPC does not have is not left over.
            let absent = [0x3238, 0x3438].map(|ppc| (0x0050_0000 + ppc, 0xbadf_1300));
            let mut gpu = new(&[absent[0], absent[1], (0x0050_2c90, GPC_EX_PES)]);
            assert_eq!(attempt(&mut gpu, false), (false, 0, 0));

            // An unread ECC status of the FECS is reset too: its errors are not reported.
            let mut gpu = new(&[(FECS_ECC_STATUS, 0xbadf_1300)]);
            attempt(&mut gpu, false);
            assert_eq!(gpu.get(FECS_ECC_STATUS), PGRAPH_ECC_RESET_BIT31);
        }
    }

    /// SM errors of a Tesla P100 with the words that NVIDIA's driver 580.178.04 logs for them: Xid
    /// 13, not an uncorrectable ECC error read out of the global ESR report mask, which the clear
    /// leaves alone. When every SM fails, the 28 TPCs report again after the clear, with a warp ESR
    /// of 0: the same Xid for the same channel.
    #[test]
    fn gp100_reads_and_clears_the_sm_registers_of_gp10x() {
        const ALL: &[u32] = &[5, 4, 4, 5, 5, 5];
        for (tpcs_of_gpc, warp, global) in [
            // One thread: a misaligned store, a shared and a local address out of range.
            (&[1][..], 0xf, 0),
            (&[1], 0xe, 1 << 5),
            (&[1], 0x0100_000e, 0),
            // A misaligned store on every SM, and the second report.
            (ALL, 0x012a_000f, 0x24),
            (ALL, 0, 0x24),
        ] {
            let mut gpu = FakeGpu::new();
            gpu.set(PMC_BOOT_0, 0x1300_00a1);
            gpu.set(PGRAPH_EXCEPTION, PGRAPH_EX_GPC);
            gpu.set(PGRAPH_EXCEPTION1, (1 << tpcs_of_gpc.len()) - 1);
            gpu.set(FECS_CURRENT_CTX, 0x8000_1234);
            for (gpc, &tpcs) in (0..).zip(tpcs_of_gpc) {
                for tpc in 0..tpcs {
                    let base = 0x0050_4000 + gpc * 0x8000 + tpc * 0x800;
                    gpu.set(base + 0x508, 2);
                    gpu.set(base + 0x644, 0x00d3_eff2);
                    gpu.set(base + 0x648, warp);
                    gpu.set(base + 0x64c, 0x17f);
                    gpu.set(base + 0x650, global);
                }
            }
            gpu.set(0x0041_9e44, 0x00d3_eff2);
            gpu.set(0x0041_9e48, warp);
            gpu.set(0x0041_9e4c, 0x17f);
            let summary = clear_pgraph_exceptions(&mut gpu, false).unwrap();
            assert_eq!(
                summary.fatal_xid_code(),
                Some(crate::gpu::rc_recovery::xid::GR_EXCEPTION)
            );
            assert_eq!(summary.faulting_inst_ptr(), Some(0x0123_4000));
            assert_eq!(
                (summary.warp_esr, summary.sm_global_esr, summary.gpc_detail),
                (warp, global, 0)
            );
            // Both registers are cleared, both report masks stay.
            assert_eq!((gpu.get(0x0041_9e48), gpu.get(0x0041_9e50)), (0, u32::MAX));
            assert_eq!(
                (gpu.get(0x0041_9e44), gpu.get(0x0041_9e4c)),
                (0x00d3_eff2, 0x17f)
            );
            // Nothing is written where Volta has its SM ECC and SM error registers.
            for off in [
                0x358, 0x36c, 0x624, 0x638, 0x614, 0x730, 0x734, 0x7b0, 0x7b4,
            ] {
                assert!(!gpu.regs.contains_key(&(0x0041_9800 + off)), "{off:#x}");
            }
        }

        // The last TPC alone, and an SM that does not answer after an MMU fault.
        for (warp, global, xid) in [(0, 0x24, Some(13)), (0xbadf_1300, 0xbadf_1300, None)] {
            let mut gpu = FakeGpu::new();
            gpu.set(PMC_BOOT_0, 0x1300_00a1);
            gpu.set(PGRAPH_EXCEPTION, PGRAPH_EX_GPC);
            gpu.set(PGRAPH_EXCEPTION1, 1 << 5);
            gpu.set(0x0052_e508, 2);
            gpu.set(0x0052_e648, warp);
            gpu.set(0x0052_e64c, 0x17f);
            gpu.set(0x0052_e650, global);
            let summary = clear_pgraph_exceptions(&mut gpu, false).unwrap();
            assert_eq!(
                (summary.fatal_xid_code(), summary.gpc_detail),
                (xid, 0x5400_0000)
            );
        }
    }

    /// A GP100 whose PGRAPH exception stays up until every ECC status word is cleared by writing its
    /// bits back together with bit 30.
    struct Gp100Ecc {
        base: FakeGpu,
        /// What the next reads of a status word answer. After them the word itself answers.
        answers: BTreeMap<u32, std::collections::VecDeque<Result<u32, NvStatus>>>,
        /// A status word that never reads, with its answer.
        dead: Option<(u32, Result<u32, NvStatus>)>,
        fail_write: Option<u32>,
        writes: std::vec::Vec<u32>,
    }

    /// What a status word answers when it cannot be read.
    const UNREADABLE: [Result<u32, NvStatus>; 3] =
        [Err(NvStatus(0x28)), Ok(u32::MAX), Ok(0xbadf_1300)];

    impl Gp100Ecc {
        /// With an exception in each of `tpcs`: `(gpc, tpc, lrf, shm)`.
        fn new(tpcs: &[(u32, u32, u32, u32)]) -> Self {
            let mut base = FakeGpu::new();
            base.set(PMC_BOOT_0, 0x1300_00a1);
            base.set(FECS_CURRENT_CTX, 0x8000_1234);
            let mut gpcs = 0;
            for &(gpc, tpc, lrf, shm) in tpcs {
                gpcs |= 1 << gpc;
                base.set(Self::tpc(gpc, tpc) + 0x508, 2);
                base.set(Self::tpc(gpc, tpc) + 0x6b8, lrf);
                base.set(Self::tpc(gpc, tpc) + 0x4a0, shm);
            }
            base.set(PGRAPH_EXCEPTION1, gpcs);
            Self {
                base,
                answers: BTreeMap::new(),
                dead: None,
                fail_write: None,
                writes: std::vec::Vec::new(),
            }
        }
        fn tpc(gpc: u32, tpc: u32) -> u32 {
            0x0050_4000 + gpc * 0x8000 + tpc * 0x800
        }
        fn status(reg: u32) -> bool {
            (0x0050_4000..0x0053_4000).contains(&reg) && [0x6b8, 0x4a0].contains(&(reg & 0x7ff))
        }
        fn pending(&self) -> bool {
            let mut regs = self.base.regs.iter();
            regs.any(|(&reg, &value)| Self::status(reg) && value != 0)
        }
        fn global_esr_cleared(&self) -> Option<usize> {
            self.writes.iter().position(|&reg| reg == 0x0041_9e50)
        }
    }

    impl RegisterIo for Gp100Ecc {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            if let Some((reg, answer)) = self.dead
                && reg == offset
            {
                return answer;
            }
            if let Some(answers) = self.answers.get_mut(&offset)
                && let Some(answer) = answers.pop_front()
            {
                return answer;
            }
            match offset {
                PMC_INTR_0 if self.pending() => Ok(PMC_BIT_PGRAPH),
                PGRAPH_INTR if self.pending() => Ok(PGRAPH_INTR_EXCEPTION),
                PGRAPH_EXCEPTION if self.pending() => Ok(PGRAPH_EX_GPC),
                _ => self.base.read32(offset),
            }
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            if self.fail_write == Some(offset) {
                return Err(NvStatus(0x28));
            }
            self.writes.push(offset);
            if Self::status(offset) {
                let clear = self.base.get(offset) | 0x4000_0000;
                assert_eq!(value, clear, "not the pending bits and bit 30");
                self.base.set(offset, 0);
                return Ok(());
            }
            self.base.write32(offset, value)
        }
    }

    /// ECC errors in the register file and the shared memory of a GP100: a double-bit error is Xid 48
    /// for the running context, a single-bit error is no Xid. Every status word is cleared in the
    /// first round, so the storm breaker leaves the PGRAPH interrupts on. No card has shown such an
    /// error yet: the words are made up from nvgpu's headers for GP10B and GP106.
    #[test]
    fn gp100_shader_ecc_errors_are_reported_and_cleared() {
        const LRF: u32 = SM_ECC_UNIT_LRF;
        const SHM: u32 = SM_ECC_UNIT_SHM;
        const ESR: u32 = SM_ECC_UNIT_TPC_SUMMARY;
        for (gpc, tpc, lrf, shm, global, units) in [
            (0u32, 0u32, 0x100, 0, 1 << 30, LRF | ESR),
            (5, 4, 0x880, 0, 0, LRF),
            (3, 1, 0, 0x200, 1 << 30, SHM | ESR),
            // Together with errors that alone are Xid 13.
            (2, 3, 0xff0, 0x333, 0x24, LRF | SHM),
            // Single-bit errors only.
            (1, 2, 0x0f0, 0, 1 << 29, 0),
            (4, 0, 0, 0x033, 0, 0),
        ] {
            let gpu = || {
                let mut gpu = Gp100Ecc::new(&[(gpc, tpc, lrf, shm)]);
                gpu.base.set(Gp100Ecc::tpc(gpc, tpc) + 0x650, global);
                gpu
            };
            let summary = clear_pgraph_exceptions(&mut gpu(), false).unwrap();
            assert_eq!(summary.sm_ecc_uncorrected, units);
            assert_eq!(
                (summary.gpc_detail, summary.gpc_detail_fatal),
                (gpc << 28 | tpc << 24, units != 0)
            );

            let mut gpu = gpu();
            let out = StormGuardedServicer::new(PMC_BIT_PGRAPH)
                .thread_service(&mut gpu)
                .unwrap();
            let expected = if units == 0 {
                (0, 0)
            } else {
                (48, 0x0123_4000)
            };
            assert_eq!((out.fatal_xid, out.fatal_inst_ptr), expected);
            assert!(!gpu.pending());
            assert_eq!((out.stuck_mask, out.rearmed_mask), (0, PMC_BIT_PGRAPH));
            // The status words come before the global ESR.
            let last = gpu.writes.iter().rposition(|&reg| Gp100Ecc::status(reg));
            assert!(last.is_some() && last < gpu.global_esr_cleared());
        }
    }

    /// An ECC status word that had an error, and then cannot be read when it is to be cleared: the
    /// service fails and the global ESR stays, so the exception is not acknowledged. The next try
    /// clears both.
    #[test]
    fn a_shader_ecc_word_that_was_seen_is_cleared_or_the_service_fails() {
        for (off, unit) in [(0x6b8, SM_ECC_UNIT_LRF), (0x4a0, SM_ECC_UNIT_SHM)] {
            for unreadable in UNREADABLE {
                let gpu = || {
                    let mut gpu = Gp100Ecc::new(&[(2, 3, 0, 0)]);
                    let reg = Gp100Ecc::tpc(2, 3) + off;
                    gpu.base.set(reg, 0x100);
                    gpu.answers.insert(reg, [Ok(0x100), unreadable].into());
                    gpu
                };
                let (mut first, mut summary) = (gpu(), PgraphExceptionSummary::default());
                assert!(matches!(
                    clear_pgraph_exceptions_capturing(&mut first, false, &|_| true, &mut summary),
                    Err(PgraphClearPhaseError::CleanupFailed(_))
                ));
                assert_eq!(summary.sm_ecc_uncorrected, unit);
                assert_eq!((first.pending(), first.global_esr_cleared()), (true, None));

                let mut gpu = gpu();
                let mut svc = StormGuardedServicer::new(PMC_BIT_PGRAPH);
                let mut out = ServiceOutcome::default();
                assert!(svc.thread_service_into(&mut gpu, &mut out).is_err());
                assert!(!gpu.writes.contains(&PGRAPH_INTR));
                assert_eq!(out.fatal_xid, 48);
                svc.thread_service_into(&mut gpu, &mut out).unwrap();
                assert!(!gpu.pending() && gpu.global_esr_cleared().is_some());
                assert_eq!((out.stuck_mask, out.rearmed_mask), (0, PMC_BIT_PGRAPH));
            }
        }
    }

    /// A status word that cannot be read at first is read again when the others are cleared.
    #[test]
    fn a_shader_ecc_word_that_reads_late_is_reported_and_cleared() {
        for unreadable in UNREADABLE {
            let mut gpu = Gp100Ecc::new(&[(4, 1, 0x100, 0)]);
            let lrf = Gp100Ecc::tpc(4, 1) + 0x6b8;
            gpu.answers.insert(lrf, [unreadable].into());
            let summary = clear_pgraph_exceptions(&mut gpu, false).unwrap();
            assert_eq!(summary.sm_ecc_uncorrected, SM_ECC_UNIT_LRF);
            assert_eq!(
                (summary.gpc_detail, summary.gpc_detail_fatal),
                (0x4100_0000, true)
            );
            assert!(!gpu.pending());
        }
    }

    /// A status word that never reads is no failure, or the interrupt thread would turn all stall
    /// interrupts off. When the exception stays up, the storm breaker turns only those of PGRAPH off.
    /// The other word is reported and cleared.
    #[test]
    fn a_shader_ecc_word_that_never_reads_costs_only_the_pgraph_interrupts() {
        for (off, other) in [(0x6b8, SM_ECC_UNIT_SHM), (0x4a0, SM_ECC_UNIT_LRF)] {
            for unreadable in UNREADABLE {
                let mut gpu = Gp100Ecc::new(&[(0, 5, 0x100, 0x100)]);
                let reg = Gp100Ecc::tpc(0, 5) + off;
                gpu.dead = Some((reg, unreadable));
                let mut summary = PgraphExceptionSummary::default();
                let cleared =
                    clear_pgraph_exceptions_capturing(&mut gpu, false, &|_| true, &mut summary);
                assert!(matches!(
                    cleared,
                    Err(PgraphClearPhaseError::CaptureFailed(_))
                ));
                assert_eq!(summary.sm_ecc_uncorrected, other);

                let mut svc = StormGuardedServicer::new(PMC_BIT_PFIFO | PMC_BIT_PGRAPH);
                let mut out = ServiceOutcome {
                    last_attempt: true,
                    ..ServiceOutcome::default()
                };
                svc.thread_service_into(&mut gpu, &mut out).unwrap();
                assert_eq!(
                    (out.stuck_mask, out.rearmed_mask),
                    (PMC_BIT_PGRAPH, PMC_BIT_PFIFO)
                );
                assert!(!gpu.writes.contains(&reg));
            }
        }
    }

    /// The register file of TPC 1 has a single-bit error when it is captured and a double-bit error
    /// when it is cleared. The report has it, also when the write to the next word fails, and names
    /// TPC 1 instead of the harmless exception or the warp error of TPC 0.
    #[test]
    fn a_double_bit_error_first_seen_in_the_cleanup_is_kept() {
        let (tpc0, tpc1) = (Gp100Ecc::tpc(3, 0), Gp100Ecc::tpc(3, 1));
        for warp in [0, 0x10] {
            for fail_write in [None, Some(tpc1 + 0x4a0)] {
                let mut gpu = Gp100Ecc::new(&[(3, 0, 0, 0), (3, 1, 0x110, 0x20)]);
                gpu.base.set(tpc0 + 0x648, warp);
                gpu.answers.insert(tpc1 + 0x6b8, [Ok(0x10)].into());
                gpu.fail_write = fail_write;
                let mut out = ServiceOutcome::default();
                let res = StormGuardedServicer::new(PMC_BIT_PGRAPH)
                    .thread_service_into(&mut gpu, &mut out);
                assert_eq!(res.is_err(), fail_write.is_some());
                assert_eq!(gpu.base.get(tpc1 + 0x6b8), 0);
                assert_eq!((out.fatal_xid, out.fatal_inst_ptr), (48, 0x0123_4000));
                assert_eq!(
                    (
                        out.pgraph_exception_detail,
                        out.pgraph_exception_detail_fatal
                    ),
                    (0x3100_0000, true)
                );
            }
        }
    }

    /// What an attempt saw is reported once with its context, also if the next one does not see it: the
    /// register file was cleared before the write to the shared memory failed, or its word can't be
    /// read any more. The same for an error that only the cleanup saw, when its own clear fails. An
    /// attempt that could not read the context reads no error.
    #[test]
    fn a_shader_ecc_error_of_a_failed_attempt_is_kept() {
        let (lrf, shm) = (Gp100Ecc::tpc(1, 2) + 0x6b8, Gp100Ecc::tpc(1, 2) + 0x4a0);
        let gone = Some((lrf, Ok(u32::MAX)));
        for (first_ctx, first_lrf, fail_write, dead, found) in [
            (0x8000_1234, 0x100, Some(shm), None, true),
            (0x8000_1234, 0x010, Some(lrf), gone, true),
            (0xbadf_1300, 0x100, None, gone, false),
        ] {
            let mut gpu = Gp100Ecc::new(&[(1, 2, 0x100, 0x010)]);
            gpu.base.set(FECS_CURRENT_CTX, first_ctx);
            gpu.answers.insert(lrf, [Ok(first_lrf)].into());
            gpu.fail_write = fail_write;
            let mut out = ServiceOutcome::default();
            let mut faults = Faults::new();
            let mut attempt = |gpu: &mut Gp100Ecc, last_attempt| {
                out.last_attempt = last_attempt;
                StormGuardedServicer::new(PMC_BIT_PGRAPH).thread_service_into_with_sink(
                    gpu,
                    &mut out,
                    &mut faults,
                )
            };
            assert!(attempt(&mut gpu, false).is_err());
            assert_eq!(gpu.base.get(lrf), if dead.is_some() { 0x100 } else { 0 });
            gpu.base.set(FECS_CURRENT_CTX, 0x8000_1234);
            (gpu.fail_write, gpu.dead) = (None, dead);
            assert_eq!(attempt(&mut gpu, true), Ok(()));
            let expected: &[_] = if found { &[(48, 0x8000_1234)] } else { &[] };
            assert_eq!(faults, expected);
            assert!(found || out.pgraph_unread == lrf);
            assert_eq!(gpu.base.get(shm), 0);
        }
    }

    /// Other GPUs have no ECC there: nothing is read as an error, nothing is written. The same
    /// for a GP100 whose TPC does not answer. Bit 30 of the global ESR of a GP100 is enough.
    #[test]
    fn shader_ecc_errors_need_a_gp100_that_answers() {
        for (boot0, word, global, units) in [
            (0x1370_00a1, 0xfff, 1 << 30, 0),
            (0x1400_00a1, 0xfff, 1 << 30, 0),
            (0x1300_00a1, 0xbadf_1300, 0, 0),
            (0x1300_00a1, 0, 1 << 30, SM_ECC_UNIT_TPC_SUMMARY),
        ] {
            let mut gpu = FakeGpu::new();
            gpu.set(PMC_BOOT_0, boot0);
            gpu.set(PGRAPH_EXCEPTION, PGRAPH_EX_GPC);
            gpu.set(PGRAPH_EXCEPTION1, 1);
            gpu.set(0x0050_4508, 2);
            gpu.set(0x0050_4650, global);
            gpu.set(0x0050_46b8, word);
            gpu.set(0x0050_44a0, word);
            let summary = clear_pgraph_exceptions(&mut gpu, false).unwrap();
            assert_eq!(summary.sm_ecc_uncorrected, units);
            assert_eq!((gpu.get(0x0050_46b8), gpu.get(0x0050_44a0)), (word, word));
        }
    }

    #[test]
    fn clear_pgraph_exceptions_ignores_unreadable_word_without_force_all() {
        let mut gpu = FakeGpu::new();
        gpu.set(PGRAPH_EXCEPTION, u32::MAX);
        let summary = clear_pgraph_exceptions(&mut gpu, false).unwrap();
        assert_eq!((summary.exception, summary.unread), (0, PGRAPH_EXCEPTION));
        assert_eq!(summary.gpc_detail, 0);
        // Before the last attempt no unit outside the GPCs may be reset: which one has an error is not
        // known.
        let mut gpu = FakeGpu::new();
        gpu.set(PGRAPH_EXCEPTION, u32::MAX);
        let mut summary = PgraphExceptionSummary::default();
        let first = clear_pgraph_exceptions_capturing(&mut gpu, false, &|_| true, &mut summary);
        assert!(first.is_err());
        for reg in [0x0040_4000, 0x0040_7020, 0x0040_8944] {
            assert_eq!(gpu.get(reg), 0);
        }
    }

    #[test]
    fn clear_pgraph_exceptions_force_all_survives_summary_read_error() {
        struct FailingSummaryGpu {
            base: FakeGpu,
            fail_be_write: bool,
        }
        impl RegisterIo for FailingSummaryGpu {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if offset == PGRAPH_EXCEPTION || offset == FECS_ECC_STATUS {
                    return Err(NvStatus(0x28));
                }
                self.base.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if self.fail_be_write && offset == 0x0040_8944 {
                    return Err(NvStatus(0x28));
                }
                self.base.write32(offset, value)
            }
        }

        let mut gpu = FailingSummaryGpu {
            base: FakeGpu::new(),
            fail_be_write: false,
        };
        let summary = clear_pgraph_exceptions(&mut gpu, true).unwrap();
        assert_eq!(summary.exception, 0);
        assert_eq!(gpu.base.get(FECS_ECC_STATUS), PGRAPH_ECC_RESET_BIT31);
        for reg in ECC_BROADCAST {
            assert_eq!(gpu.base.get(reg), PGRAPH_HWW_RESET_BIT30);
        }
        assert_eq!(gpu.base.get(0x0040_8944), PGRAPH_HWW_RESET_BIT30);

        // Actual source-register write failures must still propagate in force_all mode.
        let mut failing_write_gpu = FailingSummaryGpu {
            base: FakeGpu::new(),
            fail_be_write: true,
        };
        assert_eq!(
            clear_pgraph_exceptions(&mut failing_write_gpu, true),
            Err(NvStatus(0x28))
        );
    }

    #[test]
    fn thread_service_into_preserves_exception_telemetry_across_eoi_retry() {
        struct FlakyEoiGpu {
            base: FakeGpu,
            lrf_ecc_pending: bool,
            fail_first_eoi: bool,
        }
        impl RegisterIo for FlakyEoiGpu {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    PGRAPH_INTR => {
                        let mut v = self.base.get(PGRAPH_INTR);
                        if self.lrf_ecc_pending {
                            v |= PGRAPH_INTR_EXCEPTION;
                        }
                        Ok(v)
                    }
                    PGRAPH_EXCEPTION => {
                        if self.lrf_ecc_pending {
                            Ok(PGRAPH_EX_GPC)
                        } else {
                            Ok(0)
                        }
                    }
                    PMC_INTR_0 => {
                        let mut pmc = self.base.stuck_pmc;
                        if self.read32(PGRAPH_INTR)? != 0 {
                            pmc |= PMC_BIT_PGRAPH;
                        }
                        Ok(pmc)
                    }
                    _ => self.base.read32(offset),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == 0x0041_9b58 && (value & PGRAPH_HWW_RESET_BIT30) != 0 {
                    self.lrf_ecc_pending = false;
                }
                if offset == XVE_EOI && self.fail_first_eoi {
                    self.fail_first_eoi = false;
                    return Err(NvStatus(0x65));
                }
                self.base.write32(offset, value)
            }
        }

        let mut gpu = FlakyEoiGpu {
            base: FakeGpu::new(),
            lrf_ecc_pending: true,
            fail_first_eoi: true,
        };
        let gpc2_tpc1 = 0x0050_4000 + 2 * 0x8000 + 0x800;
        gpu.base.set(PGRAPH_EXCEPTION1, 1 << 2);
        gpu.base.set(gpc2_tpc1 + 0x508, 0x2);
        gpu.base.set(gpc2_tpc1 + 0x358, 0x1234);
        gpu.base.set(gpc2_tpc1 + 0x614, 0x56);

        let mut svc = StormGuardedServicer::new(PMC_BIT_PGRAPH);
        let mut outcome = ServiceOutcome::default();
        // Attempt 1 clears the exception, then fails at XVE_EOI.
        let mut attempt1 = svc;
        assert_eq!(
            attempt1.thread_service_into(&mut gpu, &mut outcome),
            Err(NvStatus(0x65))
        );
        // Attempt 2 finds hardware cleared, rearms cleanly, and retains captured exception telemetry.
        let mut attempt2 = svc;
        assert!(attempt2.thread_service_into(&mut gpu, &mut outcome).is_ok());
        svc = attempt2;
        assert_eq!(svc.active_mask, PMC_BIT_PGRAPH);
        assert_eq!(outcome.pgraph_serviced, PGRAPH_INTR_EXCEPTION);
        assert_eq!(outcome.pgraph_exception, PGRAPH_EX_GPC);
        assert_eq!(outcome.pgraph_exception_detail, 0x2156_1234);
        assert_eq!(outcome.rearmed_mask, PMC_BIT_PGRAPH);
    }

    #[test]
    fn racing_pgraph_exception_at_recheck_services_without_quarantining() {
        struct RacingExceptionGpu {
            base: FakeGpu,
            injected: bool,
            lrf_ecc_pending: bool,
        }
        impl RegisterIo for RacingExceptionGpu {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    PMC_INTR_0 => {
                        // Simulate a PGRAPH_INTR_EXCEPTION arriving right after the first
                        // drain observed PGRAPH_INTR == 0, before PMC_INTR_0 recheck.
                        if !self.injected && self.base.get(PGRAPH_INTR) == 0 {
                            self.injected = true;
                            self.lrf_ecc_pending = true;
                        }
                        let mut pmc = self.base.stuck_pmc;
                        if self.read32(PGRAPH_INTR)? != 0 {
                            pmc |= PMC_BIT_PGRAPH;
                        }
                        Ok(pmc)
                    }
                    PGRAPH_INTR => {
                        let mut v = self.base.get(PGRAPH_INTR);
                        if self.lrf_ecc_pending {
                            v |= PGRAPH_INTR_EXCEPTION;
                        }
                        Ok(v)
                    }
                    PGRAPH_EXCEPTION => Ok(if self.lrf_ecc_pending {
                        PGRAPH_EX_GPC
                    } else {
                        0
                    }),
                    _ => self.base.read32(offset),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == 0x0041_9b58 && (value & PGRAPH_HWW_RESET_BIT30) != 0 {
                    self.lrf_ecc_pending = false;
                }
                self.base.write32(offset, value)
            }
        }

        let mut gpu = RacingExceptionGpu {
            base: FakeGpu::new(),
            injected: false,
            lrf_ecc_pending: false,
        };
        gpu.base.set(PGRAPH_INTR, PGRAPH_INTR_SW_METHOD);
        gpu.base.set(PGRAPH_TRAPPED_ADDR, 0x0250);
        gpu.base.set(PGRAPH_TRAPPED_DATA_LO, 1);

        let mut svc = StormGuardedServicer::new(PMC_BIT_PGRAPH);
        let out = svc.thread_service(&mut gpu).unwrap();
        assert_eq!(out.sw_methods_serviced, 1);
        assert_eq!(out.pgraph_exception, PGRAPH_EX_GPC);
        assert_eq!(out.stuck_mask, 0);
        assert_eq!(out.rearmed_mask, PMC_BIT_PGRAPH);
        assert_eq!(PMC_BIT_HUB, crate::uvm::replayable_faults::PMC_BIT_HUB);
    }

    #[test]
    fn unacknowledgeable_pgraph_exception_still_quarantines() {
        struct StuckExceptionGpu {
            base: FakeGpu,
        }
        impl RegisterIo for StuckExceptionGpu {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    PGRAPH_INTR => Ok(PGRAPH_INTR_EXCEPTION),
                    PMC_INTR_0 => Ok(PMC_BIT_PGRAPH),
                    _ => self.base.read32(offset),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                self.base.write32(offset, value)
            }
        }
        let mut gpu = StuckExceptionGpu {
            base: FakeGpu::new(),
        };
        let mut svc = StormGuardedServicer::new(PMC_BIT_PGRAPH);
        let out = svc.thread_service(&mut gpu).unwrap();
        assert_eq!(out.stuck_mask, PMC_BIT_PGRAPH);
        assert_eq!(out.rearmed_mask, 0);
    }

    #[test]
    fn sm_warp_exception_reports_xid13_and_faulting_inst_ptr() {
        let mut gpu = FakeGpu::new();
        // GPC 1 TPC 2 has a benign ECC SBE while GPC 4 TPC 3 has a fatal SM1 warp exception
        // (0x0010 = MISALIGNED_ADDR); FECS_CURRENT_CTX points to instance block 0x0007_fdf0_1000.
        let gpc1_tpc2 = 0x0050_4000 + 0x8000 + 2 * 0x800;
        let gpc4_tpc3 = 0x0050_4000 + 4 * 0x8000 + 3 * 0x800;
        gpu.set(PGRAPH_INTR, PGRAPH_INTR_EXCEPTION);
        gpu.set(PGRAPH_EXCEPTION, PGRAPH_EX_GPC);
        gpu.set(PGRAPH_EXCEPTION1, (1 << 1) | (1 << 4));
        gpu.set(FECS_CURRENT_CTX, 0x8000_0000 | 0x007f_df01);
        gpu.set(gpc1_tpc2 + 0x508, 0x2);
        gpu.set(gpc1_tpc2 + 0x358, 0x0020);
        gpu.set(gpc1_tpc2 + 0x614, 0x10);
        gpu.set(gpc4_tpc3 + 0x508, 0x2);
        gpu.set(gpc4_tpc3 + 0x614, 0x02);
        gpu.set(gpc4_tpc3 + 0x7b0, 0x0100_0010);

        let mut svc = StormGuardedServicer::new(PMC_BIT_PGRAPH);
        let out = svc.thread_service(&mut gpu).unwrap();
        assert_eq!(out.fatal_xid, crate::gpu::rc_recovery::xid::GR_EXCEPTION);
        assert_eq!(out.fatal_inst_ptr, 0x0000_0007_fdf0_1000);
        assert_eq!(out.pgraph_warp_esr, 0x0010);
        assert_eq!(out.pgraph_exception_detail, 0x4302_0000);
        assert_eq!(out.stuck_mask, 0);
        assert_eq!(out.rearmed_mask, PMC_BIT_PGRAPH);
    }

    #[test]
    fn non_gpc_hww_exception_reports_xid13_and_rejects_invalid_ctx() {
        let mut gpu = FakeGpu::new();
        gpu.set(PGRAPH_INTR, PGRAPH_INTR_EXCEPTION);
        gpu.set(PGRAPH_EXCEPTION, PGRAPH_EX_FE | PGRAPH_EX_SKED);
        gpu.set(0x0040_4000, 0x4);
        gpu.set(0x0040_7020, 0x1);
        // VALID bit (bit 31) clear -> faulting_inst_ptr() must return None (0).
        gpu.set(FECS_CURRENT_CTX, 0x007f_df01);

        let mut svc = StormGuardedServicer::new(PMC_BIT_PGRAPH);
        let out = svc.thread_service(&mut gpu).unwrap();
        assert_eq!(out.fatal_xid, crate::gpu::rc_recovery::xid::GR_EXCEPTION);
        assert_eq!(out.fatal_inst_ptr, 0);
        assert_eq!(out.pgraph_warp_esr, 0);

        // Bus-error FECS_CURRENT_CTX (0xffffffff) and zero pointer (0x8000_0000) must also yield None.
        let bad_ff = PgraphExceptionSummary {
            exception: PGRAPH_EX_FE,
            current_ctx: u32::MAX,
            ..PgraphExceptionSummary::default()
        };
        assert_eq!(bad_ff.faulting_inst_ptr(), None);
        let zero_ptr = PgraphExceptionSummary {
            exception: PGRAPH_EX_FE,
            current_ctx: 0x8000_0000,
            ..PgraphExceptionSummary::default()
        };
        assert_eq!(zero_ptr.faulting_inst_ptr(), None);
        // Unreadable PGRAPH_EXCEPTION (0xffffffff) must not classify as fatal.
        let unreadable = PgraphExceptionSummary {
            exception: u32::MAX,
            warp_esr: 0x10,
            current_ctx: 0x8000_1234,
            sm_ecc_uncorrected: SM_ECC_UNIT_LRF,
            ..PgraphExceptionSummary::default()
        };
        assert_eq!(unreadable.fatal_xid_code(), None);
    }

    #[test]
    fn uncorrectable_sm_ecc_reports_xid48_and_faulting_inst_ptr() {
        struct CaptureSink {
            seen: std::vec::Vec<(PgraphExceptionSummary, u32)>,
        }
        impl FatalFaultSink for CaptureSink {
            fn can_accept(&mut self) -> bool {
                true
            }
            fn record(&mut self, summary: PgraphExceptionSummary, xid_code: u32) {
                self.seen.push((summary, xid_code));
            }
        }

        // 1. Live V100 SM LRF SBE+DBE capture on GPC0 TPC0 (`+0x358=0x2020`, `+0x614=0x30`).
        let mut gpu = FakeGpu::new();
        let gpc0_tpc0 = 0x0050_4000;
        gpu.set(PGRAPH_INTR, PGRAPH_INTR_EXCEPTION);
        gpu.set(PGRAPH_EXCEPTION, PGRAPH_EX_GPC);
        gpu.set(PGRAPH_EXCEPTION1, 1 << 0);
        gpu.set(FECS_CURRENT_CTX, 0x8000_0000 | 0x0044_2100);
        gpu.set(gpc0_tpc0 + 0x508, 0x2);
        gpu.set(gpc0_tpc0 + 0x358, 0x2020);
        gpu.set(gpc0_tpc0 + 0x614, 0x30);

        let mut svc = StormGuardedServicer::new(PMC_BIT_PGRAPH);
        let mut out = ServiceOutcome::default();
        let mut sink = CaptureSink {
            seen: std::vec::Vec::new(),
        };
        svc.thread_service_into_with_sink(&mut gpu, &mut out, &mut sink)
            .unwrap();
        assert_eq!(out.fatal_xid, crate::gpu::rc_recovery::xid::DOUBLE_BIT_ECC);
        assert_eq!(out.fatal_inst_ptr, 0x0000_0004_4210_0000);
        assert_eq!(out.pgraph_exception_detail, 0x0030_2020);
        assert_eq!(sink.seen.len(), 1);
        assert_eq!(sink.seen[0].1, crate::gpu::rc_recovery::xid::DOUBLE_BIT_ECC);
        assert_eq!(
            sink.seen[0].0.sm_ecc_uncorrected,
            SM_ECC_UNIT_LRF | SM_ECC_UNIT_TPC_SUMMARY
        );

        // 2. Live V100 SM LRF DBE capture on GPC3 TPC0 (`+0x358=0x8000`, `+0x614=0x20`).
        let mut gpu2 = FakeGpu::new();
        let gpc3_tpc0 = 0x0050_4000 + 3 * 0x8000;
        gpu2.set(PGRAPH_INTR, PGRAPH_INTR_EXCEPTION);
        gpu2.set(PGRAPH_EXCEPTION, PGRAPH_EX_GPC);
        gpu2.set(PGRAPH_EXCEPTION1, 1 << 3);
        gpu2.set(FECS_CURRENT_CTX, 0x8000_0000 | 0x0012_3400);
        gpu2.set(gpc3_tpc0 + 0x508, 0x2);
        gpu2.set(gpc3_tpc0 + 0x358, 0x8000);
        gpu2.set(gpc3_tpc0 + 0x614, 0x20);
        let out2 = StormGuardedServicer::new(PMC_BIT_PGRAPH)
            .thread_service(&mut gpu2)
            .unwrap();
        assert_eq!(out2.fatal_xid, crate::gpu::rc_recovery::xid::DOUBLE_BIT_ECC);
        assert_eq!(out2.fatal_inst_ptr, 0x0000_0001_2340_0000);
        assert_eq!(out2.pgraph_exception_detail, 0x3020_8000);

        // 3. Uncorrectable L1_DATA / L1_TAG / CBU / LRF-overflow behind a benign
        //    SBE on GPC0 TPC0 must still be detected and overwrite `gpc_detail` with the
        //    faulting TPC.
        let cases = [
            (0x36c, 0x0000_0004, SM_ECC_UNIT_L1_DATA),
            (0x624, 0x0000_0040, SM_ECC_UNIT_L1_TAG),
            (0x638, 0x0000_0010, SM_ECC_UNIT_CBU),
            (0x358, 1 << 26, SM_ECC_UNIT_LRF),
        ];
        for (reg_off, val, expected_unit) in cases {
            let mut g = FakeGpu::new();
            let gpc2_tpc1 = 0x0050_4000 + 2 * 0x8000 + 0x800;
            g.set(PGRAPH_EXCEPTION, PGRAPH_EX_GPC);
            g.set(PGRAPH_EXCEPTION1, (1 << 0) | (1 << 2));
            g.set(FECS_CURRENT_CTX, 0x8000_0000 | 0x000a_bc00);
            // Benign SBE on GPC0 TPC0.
            g.set(gpc0_tpc0 + 0x508, 0x2);
            g.set(gpc0_tpc0 + 0x358, 0x0020);
            g.set(gpc0_tpc0 + 0x614, 0x10);
            // Uncorrectable ECC on GPC2 TPC1.
            g.set(gpc2_tpc1 + 0x508, 0x2);
            g.set(gpc2_tpc1 + reg_off, val);

            let summary = clear_pgraph_exceptions(&mut g, false).unwrap();
            assert_eq!(
                summary.fatal_xid_code(),
                Some(crate::gpu::rc_recovery::xid::DOUBLE_BIT_ECC),
                "reg +0x{reg_off:x}=0x{val:x}"
            );
            assert_eq!(summary.sm_ecc_uncorrected, expected_unit);
            assert_eq!(summary.gpc_detail >> 24, 0x21);
        }
    }

    #[test]
    fn sm_hww_global_esr_fatal_bits_report_xid13_while_debugger_traps_stay_non_fatal() {
        let gpc1_tpc0 = 0x0050_4000 + 0x8000;

        // Debugger traps (BPT_INT | SINGLE_STEP_COMPLETE) must stay non-fatal.
        let mut dbg_gpu = FakeGpu::new();
        dbg_gpu.set(PGRAPH_EXCEPTION, PGRAPH_EX_GPC);
        dbg_gpu.set(PGRAPH_EXCEPTION1, 1 << 1);
        dbg_gpu.set(FECS_CURRENT_CTX, 0x8000_0100);
        dbg_gpu.set(gpc1_tpc0 + 0x508, 0x2);
        dbg_gpu.set(gpc1_tpc0 + 0x734, 0x0000_0050);
        let dbg_summary = clear_pgraph_exceptions(&mut dbg_gpu, false).unwrap();
        assert_eq!(dbg_summary.fatal_xid_code(), None);
        assert_eq!(dbg_summary.sm_global_esr, 0x0000_0050);
        assert_eq!(dbg_summary.sm_global_esr_fatal, 0);

        // MULTIPLE_WARP_ERRORS and BPT_PAUSE on SM0 and ERROR_IN_TRAP on SM1 must each trigger Xid 13.
        for (off, bits) in [(0x734u32, 0x0004u32), (0x734, 0x0020), (0x7b4, 0x0100)] {
            let mut gpu = FakeGpu::new();
            gpu.set(PGRAPH_INTR, PGRAPH_INTR_EXCEPTION);
            gpu.set(PGRAPH_EXCEPTION, PGRAPH_EX_GPC);
            gpu.set(PGRAPH_EXCEPTION1, 1 << 1);
            gpu.set(FECS_CURRENT_CTX, 0x8000_0200);
            gpu.set(gpc1_tpc0 + 0x508, 0x2);
            gpu.set(gpc1_tpc0 + off, bits);

            let out = StormGuardedServicer::new(PMC_BIT_PGRAPH)
                .thread_service(&mut gpu)
                .unwrap();
            assert_eq!(out.fatal_xid, crate::gpu::rc_recovery::xid::GR_EXCEPTION);
            assert_eq!(out.fatal_inst_ptr, 0x0020_0000);
        }

        // All ones in an SM ECC or global ESR register is no Xid 48 or 13, and does not fail the
        // sweep.
        for bad_off in [0x358u32, 0x36cu32, 0x734u32] {
            let mut gpu = FakeGpu::new();
            gpu.set(PGRAPH_EXCEPTION, PGRAPH_EX_GPC);
            gpu.set(PGRAPH_EXCEPTION1, 1 << 1);
            gpu.set(FECS_CURRENT_CTX, 0x8000_0200);
            gpu.set(gpc1_tpc0 + 0x508, 0x2);
            gpu.set(gpc1_tpc0 + bad_off, u32::MAX);
            let mut summary = PgraphExceptionSummary::default();
            assert_eq!(
                clear_pgraph_exceptions_capturing(&mut gpu, true, &|_| false, &mut summary),
                Ok(())
            );
            assert_eq!(summary.fatal_xid_code(), None);
            assert_eq!(summary.sm_ecc_uncorrected, 0);
            assert_eq!(summary.sm_global_esr_fatal, 0);
        }

        // Once warp_esr, uncorrectable SM ECC, or fatal SM global ESR is captured on TPC0,
        // an all-ones read on remaining same-TPC warp regs (after ECC) or on a later TPC
        // must NOT convert the usable strict snapshot into CaptureFailed.
        let gpc1_tpc1 = gpc1_tpc0 + 0x800;
        for (label, tpc0_regs, bad_reg, expected_xid) in [
            (
                "warp_esr + later tpc_ex",
                &[(0x730u32, 0x0000_0010u32)][..],
                gpc1_tpc1 + 0x508,
                crate::gpu::rc_recovery::xid::GR_EXCEPTION,
            ),
            (
                "lrf_ecc + same-tpc warp_esr",
                &[(0x358u32, 0x2020u32), (0x614u32, 0x30u32)][..],
                gpc1_tpc0 + 0x730,
                crate::gpu::rc_recovery::xid::DOUBLE_BIT_ECC,
            ),
            (
                "lrf_ecc + later tpc_ex",
                &[(0x358u32, 0x2020u32), (0x614u32, 0x30u32)][..],
                gpc1_tpc1 + 0x508,
                crate::gpu::rc_recovery::xid::DOUBLE_BIT_ECC,
            ),
            (
                "sm_global_esr_fatal + later tpc_ex",
                &[(0x734u32, 0x0004u32)][..],
                gpc1_tpc1 + 0x508,
                crate::gpu::rc_recovery::xid::GR_EXCEPTION,
            ),
        ] {
            let mut gpu = FakeGpu::new();
            gpu.set(PGRAPH_EXCEPTION, PGRAPH_EX_GPC);
            gpu.set(PGRAPH_EXCEPTION1, 1 << 1);
            gpu.set(FECS_CURRENT_CTX, 0x8000_0300);
            gpu.set(gpc1_tpc0 + 0x508, 0x2);
            for &(off, val) in tpc0_regs {
                gpu.set(gpc1_tpc0 + off, val);
            }
            gpu.set(bad_reg, u32::MAX);
            let mut summary = PgraphExceptionSummary::default();
            assert_eq!(
                clear_pgraph_exceptions_capturing(&mut gpu, true, &|_| false, &mut summary),
                Ok(()),
                "case {label}"
            );
            assert_eq!(summary.fatal_xid_code(), Some(expected_xid), "case {label}");
            assert_eq!(
                summary.faulting_inst_ptr(),
                Some(0x0030_0000),
                "case {label}"
            );
        }
    }

    #[test]
    fn thread_service_with_sink_reports_distinct_faulting_instances() {
        struct TwoFaultGpu {
            step: usize,
            intr_reads: usize,
        }
        impl RegisterIo for TwoFaultGpu {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    PGRAPH_INTR => {
                        self.intr_reads += 1;
                        if self.step < 2 {
                            Ok(PGRAPH_INTR_EXCEPTION)
                        } else {
                            Ok(0)
                        }
                    }
                    PGRAPH_EXCEPTION => Ok(if self.step == 0 {
                        PGRAPH_EX_FE
                    } else {
                        PGRAPH_EX_SKED
                    }),
                    FECS_CURRENT_CTX => Ok(if self.step == 0 {
                        0x8000_0100
                    } else {
                        0x8000_0200
                    }),
                    PGRAPH_FIFO => Ok(1),
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, _value: u32) -> Result<(), NvStatus> {
                if offset == PGRAPH_INTR {
                    self.step += 1;
                }
                Ok(())
            }
        }

        struct TestSink {
            accept: bool,
            seen: std::vec::Vec<(Option<u64>, u32, u32)>,
        }
        impl FatalFaultSink for TestSink {
            fn can_accept(&mut self) -> bool {
                self.accept
            }
            fn record(&mut self, summary: PgraphExceptionSummary, xid: u32) {
                self.seen
                    .push((summary.faulting_inst_ptr(), summary.exception, xid));
            }
        }

        let mut gpu = TwoFaultGpu {
            step: 0,
            intr_reads: 0,
        };
        let mut svc = StormGuardedServicer::new(PMC_BIT_PGRAPH);
        let mut out = ServiceOutcome::default();
        let mut sink = TestSink {
            accept: true,
            seen: std::vec::Vec::new(),
        };
        svc.thread_service_into_with_sink(&mut gpu, &mut out, &mut sink)
            .unwrap();

        assert_eq!(sink.seen.len(), 2);
        assert_eq!(
            sink.seen[0],
            (
                Some(0x0010_0000),
                PGRAPH_EX_FE,
                crate::gpu::rc_recovery::xid::GR_EXCEPTION
            )
        );
        assert_eq!(
            sink.seen[1],
            (
                Some(0x0020_0000),
                PGRAPH_EX_SKED,
                crate::gpu::rc_recovery::xid::GR_EXCEPTION
            )
        );
    }

    #[test]
    fn thread_service_with_sink_preserves_fatal_summary_on_clear_write_error_and_defers_when_full()
    {
        struct FailLateClearGpu {
            clears: usize,
        }
        impl RegisterIo for FailLateClearGpu {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    PGRAPH_INTR => Ok(PGRAPH_INTR_EXCEPTION),
                    PGRAPH_EXCEPTION => Ok(PGRAPH_EX_FE | PGRAPH_EX_SKED),
                    FECS_CURRENT_CTX => Ok(0x8000_0300),
                    0x0040_4000 | 0x0040_7020 => Ok(0x1),
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, _value: u32) -> Result<(), NvStatus> {
                if offset == 0x0040_7020 {
                    // Fail AFTER 0x404000 already cleared.
                    return Err(NvStatus(0x55));
                }
                self.clears += 1;
                Ok(())
            }
        }

        struct TestSink {
            accept: bool,
            seen: std::vec::Vec<(Option<u64>, u32, u32)>,
        }
        impl FatalFaultSink for TestSink {
            fn can_accept(&mut self) -> bool {
                self.accept
            }
            fn record(&mut self, summary: PgraphExceptionSummary, xid: u32) {
                self.seen
                    .push((summary.faulting_inst_ptr(), summary.exception, xid));
            }
        }

        let mut gpu = FailLateClearGpu { clears: 0 };
        let mut svc = StormGuardedServicer::new(PMC_BIT_PGRAPH);
        let mut out = ServiceOutcome::default();
        let mut sink = TestSink {
            accept: true,
            seen: std::vec::Vec::new(),
        };
        let err = svc.thread_service_into_with_sink(&mut gpu, &mut out, &mut sink);
        assert!(err.is_err());
        assert_eq!(sink.seen.len(), 1);
        assert_eq!(sink.seen[0].0, Some(0x0030_0000));
        assert_eq!(out.fatal_inst_ptr, 0x0030_0000);

        // When batch is full before clearing, stop without clearing and do not quarantine PGRAPH.
        let mut full_gpu = FakeGpu::new();
        full_gpu.set(PMC_INTR_0, PMC_BIT_PGRAPH);
        full_gpu.set(PGRAPH_INTR, PGRAPH_INTR_SW_METHOD);
        full_gpu.set(PGRAPH_TRAPPED_ADDR, 0x0250);
        full_gpu.after_sw.push_back((PGRAPH_INTR_EXCEPTION, 0));
        full_gpu.set(PGRAPH_EXCEPTION, PGRAPH_EX_FE);
        full_gpu.set(FECS_CURRENT_CTX, 0x8000_0400);
        let mut svc2 = StormGuardedServicer::new(PMC_BIT_PGRAPH);
        let mut out2 = ServiceOutcome::default();
        let mut full_sink = TestSink {
            accept: false,
            seen: std::vec::Vec::new(),
        };
        svc2.thread_service_into_with_sink(&mut full_gpu, &mut out2, &mut full_sink)
            .unwrap();
        assert!(full_sink.seen.is_empty());
        assert_eq!(svc2.stuck_mask, 0);
        assert_eq!(svc2.active_mask, PMC_BIT_PGRAPH);
        assert_eq!(full_gpu.get(PGRAPH_INTR), PGRAPH_INTR_EXCEPTION);
        assert_eq!(out2.sw_methods_serviced, 1);
        assert!(out2.should_note_irq_serviced(true));
    }

    #[test]
    fn clear_pgraph_exceptions_capturing_separates_capture_and_cleanup_errors() {
        struct PhaseGpu {
            base: FakeGpu,
            fail_read_reg: Option<u32>,
            fail_write_reg: Option<u32>,
            writes: usize,
        }
        impl RegisterIo for PhaseGpu {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if self.fail_read_reg == Some(offset) {
                    return Err(NvStatus(0x28));
                }
                self.base.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                self.writes += 1;
                if self.fail_write_reg == Some(offset) {
                    return Err(NvStatus(0x28));
                }
                self.base.write32(offset, value)
            }
        }

        // 1. PGRAPH_EXCEPTION == 0 with failing BE cleanup write -> CleanupFailed, not CaptureFailed.
        let mut gpu0 = PhaseGpu {
            base: FakeGpu::new(),
            fail_read_reg: None,
            fail_write_reg: Some(0x0040_8944),
            writes: 0,
        };
        let mut s0 = PgraphExceptionSummary::default();
        assert_eq!(
            clear_pgraph_exceptions_capturing(&mut gpu0, true, &|_| true, &mut s0),
            Err(PgraphClearPhaseError::CleanupFailed(NvStatus(0x28)))
        );
        assert_eq!(s0.exception, 0);

        // 2. PGRAPH_EXCEPTION != 0 with complete snapshot and failing BE write -> CleanupFailed with summary populated.
        let mut gpu1 = PhaseGpu {
            base: FakeGpu::new(),
            fail_read_reg: None,
            fail_write_reg: Some(0x0040_8944),
            writes: 0,
        };
        gpu1.base.set(PGRAPH_EXCEPTION, PGRAPH_EX_FE);
        gpu1.base.set(FECS_CURRENT_CTX, 0x8000_0770);
        let mut s1 = PgraphExceptionSummary::default();
        assert_eq!(
            clear_pgraph_exceptions_capturing(&mut gpu1, true, &|_| true, &mut s1),
            Err(PgraphClearPhaseError::CleanupFailed(NvStatus(0x28)))
        );
        assert_eq!(s1.exception, PGRAPH_EX_FE);
        assert_eq!(s1.faulting_inst_ptr(), Some(0x0077_0000));

        // 3. Failing snapshot read -> CaptureFailed and zero destructive writes.
        let mut gpu2 = PhaseGpu {
            base: FakeGpu::new(),
            fail_read_reg: Some(FECS_CURRENT_CTX),
            fail_write_reg: None,
            writes: 0,
        };
        gpu2.base.set(PGRAPH_EXCEPTION, PGRAPH_EX_FE);
        let mut s2 = PgraphExceptionSummary::default();
        assert_eq!(
            clear_pgraph_exceptions_capturing(&mut gpu2, true, &|_| true, &mut s2),
            Err(PgraphClearPhaseError::CaptureFailed(NvStatus(0x28)))
        );
        assert_eq!(gpu2.writes, 0);

        // 4. All-ones FECS_CURRENT_CTX (PRI error word) -> CaptureFailed and zero destructive writes.
        let mut gpu3 = PhaseGpu {
            base: FakeGpu::new(),
            fail_read_reg: None,
            fail_write_reg: None,
            writes: 0,
        };
        gpu3.base.set(PGRAPH_EXCEPTION, PGRAPH_EX_FE);
        gpu3.base.set(FECS_CURRENT_CTX, u32::MAX);
        let mut s3 = PgraphExceptionSummary::default();
        assert_eq!(
            clear_pgraph_exceptions_capturing(&mut gpu3, true, &|_| true, &mut s3),
            Err(PgraphClearPhaseError::CaptureFailed(NvStatus(0x0000_0065)))
        );
        assert_eq!(gpu3.writes, 0);
    }

    /// Drives [`gr_switch_is_stuck_on`] for group 6: `passes` lists the words of each pass (an
    /// engine that a pass does not list reads as the stale-id idle word a V100 returns), `clock`
    /// the time of each `now` call in the same unit as `window`. Past the end of a list its last
    /// value repeats, and sleeping costs no time.
    fn stuck_on_6_windowed(passes: &[&[(u32, u32)]], clock: &[u64], window: u64) -> bool {
        let pass = std::cell::Cell::new(0);
        let tick = std::cell::Cell::new(0);
        gr_switch_is_stuck_on(
            6,
            |reg| {
                let engine = (reg - 0x2640) / 8;
                assert!(reg % 8 == 0 && engine < 15, "{reg:x}");
                // Engine 0 opens a pass, so its word selects the pass's entry.
                let index = if engine == 0 {
                    let index = pass.get();
                    pass.set(index + 1);
                    index
                } else {
                    pass.get() - 1
                };
                let words = passes.get(index).or(passes.last()).expect("a pass");
                let word = words.iter().find(|w| w.0 == engine);
                word.map_or(Some(0x1002_1002), |w| (w.1 != u32::MAX).then_some(w.1))
            },
            || {
                let time = *clock.get(tick.get()).or(clock.last()).expect("a clock");
                tick.set(tick.get() + 1);
                time
            },
            window,
            || {},
        )
    }

    /// [`stuck_on_6_windowed`] with a window of 100 that ends after the last listed pass.
    fn stuck_on_6(passes: &[&[(u32, u32)]]) -> bool {
        let mut clock = [0; 64];
        clock[passes.len() - 1] = 100;
        stuck_on_6_windowed(passes, &clock, 100)
    }

    /// The words are composed from the field list of the GV100 `dev_fifo.ref`.
    #[test]
    fn ctxsw_timeout_is_only_proven_by_a_graphics_switch_that_does_not_move() {
        const LOAD_6: u32 = 0x9006_b009; // NEXT_ID 6, CTX_STATUS 5, ID 9
        const SAVE_6: u32 = 0x9009_d006; // NEXT_ID 9, CTX_STATUS 6, ID 6
        const SWITCH_6: u32 = 0x9009_f006; // NEXT_ID 9, CTX_STATUS 7, ID 6
        for word in [LOAD_6, SAVE_6, SWITCH_6] {
            let held: &[(u32, u32)] = &[(0, word)];
            assert!(stuck_on_6(&[held, held, held]), "{word:x}");
            // The busy, faulted and reload bits don't belong to the switch.
            for flag in [1 << 31, 1 << 30, 1 << 29] {
                let flagged: &[(u32, u32)] = &[(0, word ^ flag)];
                assert!(stuck_on_6(&[held, flagged, held]), "{word:x} {flag:x}");
            }
            // It ends, moves on, or starts only after the first pass.
            for other in [0x1002_1002, 0x9009_3006, 0x9009_b006, word ^ 0x2000] {
                let moved: &[(u32, u32)] = &[(0, other)];
                assert!(!stuck_on_6(&[held, held, moved]), "{word:x} {other:x}");
                assert!(!stuck_on_6(&[moved, held, held]), "{word:x} {other:x}");
                assert!(!stuck_on_6(&[held, moved, held]), "{word:x} {other:x}");
            }
            // Another engine that is stuck as well can be the one that timed out, unless it waits
            // for the same group. One that only passes through a switch can't.
            for engine in [1, 14] {
                let two: &[(u32, u32)] = &[(0, word), (engine, 0x9008_f007)];
                assert!(!stuck_on_6(&[two, two]), "{word:x}");
                assert!(stuck_on_6(&[two, held, two]), "{word:x}");
                let same: &[(u32, u32)] = &[(0, word), (engine, SAVE_6)];
                assert!(stuck_on_6(&[same, same]), "{word:x}");
                // An unreadable word takes nothing from what the other passes show of the engine:
                // idle or passing through, or stuck. Never readable, it can be the stuck one.
                let lost: &[(u32, u32)] = &[(0, word), (engine, u32::MAX)];
                for passes in [[held, lost, lost], [lost, held, lost], [lost, lost, held]] {
                    assert!(stuck_on_6(&passes), "{word:x}");
                }
                assert!(!stuck_on_6(&[lost, lost, lost]), "{word:x}");
                for passes in [[two, lost, lost], [lost, two, lost], [two, lost, two]] {
                    assert!(!stuck_on_6(&passes), "{word:x}");
                }
            }
            // Graphics itself has to be readable in every pass.
            assert!(!stuck_on_6(&[held, &[(0, u32::MAX)], held]), "{word:x}");
        }
        // The switch waits for another group, or for a channel with the number of the group.
        for word in [
            0x9009_b006,
            0x9006_d009,
            0x9006_f009,
            0x9009_c006,
            0x8006_b009,
        ] {
            let held: &[(u32, u32)] = &[(0, word)];
            assert!(!stuck_on_6(&[held, held]), "{word:x}");
        }
        // Only a copy engine is stuck, on the group itself.
        let copy: &[(u32, u32)] = &[(0, 0x9009_3006), (3, SAVE_6)];
        assert!(!stuck_on_6(&[copy, copy]));
    }

    /// The caller holds a lock: when graphics is idle or waits for another group, the check must not
    /// use up the window first, nor read the words of the other engines.
    #[test]
    fn ctxsw_timeout_check_does_not_wait_when_graphics_switches_another_group() {
        const SAVE_6: u32 = 0x9009_d006;
        // (words of the graphics engine, reads of any engine, waits)
        for (graphics, reads, waits) in [
            (&[0x1002_1002u32][..], 1, 0),
            (&[0x9009_b006], 1, 0),
            (&[0x9006_d009], 1, 0),
            (&[0xffff_ffff], 1, 0),
            // One full pass, then the switch has moved on.
            (&[SAVE_6, 0x9009_3006], 15 + 1, 1),
            (&[SAVE_6, 0x9009_b006], 15 + 1, 1),
        ] {
            let (mut seen, mut pass, mut waited) = (0, 0, 0);
            let stuck = gr_switch_is_stuck_on(
                6,
                |reg| {
                    seen += 1;
                    if reg != 0x2640 {
                        return Some(0x1002_1002);
                    }
                    pass += 1;
                    Some(graphics[pass - 1]).filter(|&word| word != u32::MAX)
                },
                || 0,
                100,
                || waited += 1,
            );
            assert!(!stuck, "{graphics:x?}");
            assert_eq!((seen, waited), (reads, waits), "{graphics:x?}");
        }
    }

    /// The highest group id: nothing about a word that was never read may pass for this group.
    #[test]
    fn ctxsw_timeout_is_not_proven_for_the_last_group_with_an_unreadable_engine() {
        for (lost, expected) in [(false, true), (true, false)] {
            let time = std::cell::Cell::new(0);
            let stuck = gr_switch_is_stuck_on(
                0xfff,
                |reg| match reg {
                    0x2640 => Some(0x9009_dfff),
                    0x2668 if lost => None,
                    _ => Some(0x1002_1002),
                },
                || time.replace(time.get() + 50),
                100,
                || {},
            );
            assert_eq!(stuck, expected);
        }
    }

    /// The worker entered the check, was descheduled, and its first clock read is already a
    /// window later. The window must still start at that read: the switch moves on one pass
    /// after it, and a window measured from the entry would have confirmed the pass before.
    #[test]
    fn ctxsw_timeout_window_starts_after_the_first_pass() {
        let held: &[(u32, u32)] = &[(0, 0x9009_d006)];
        let moved: &[(u32, u32)] = &[(0, 0x9009_3006)];
        assert!(!stuck_on_6_windowed(
            &[held, held, moved],
            &[1000, 1100, 1200],
            100
        ));
    }

    /// The window ends after the second pass. The third pass sees the switch move on, so the
    /// two passes that fit the window are not enough: without the confirming pass the second
    /// one alone would answer `true`.
    #[test]
    fn ctxsw_timeout_confirms_a_pass_after_the_window() {
        let held: &[(u32, u32)] = &[(0, 0x9009_d006)];
        let moved: &[(u32, u32)] = &[(0, 0x9009_3006)];
        assert!(!stuck_on_6_windowed(
            &[held, held, held, moved],
            &[0, 99, 100],
            100
        ));
    }

    #[test]
    fn pfifo_sched_error_ctxsw_timeout_reads_status_w1c_and_records_fault() {
        struct RecSink(Option<(u32, u64)>);
        impl FatalFaultSink for RecSink {
            fn can_accept(&mut self) -> bool {
                self.0.is_none()
            }
            fn record(&mut self, summary: PgraphExceptionSummary, xid_code: u32) {
                self.0 = Some((xid_code, summary.faulting_inst_ptr().unwrap_or(0)));
            }
        }

        let mut gpu = FakeGpu::new();
        gpu.set(PFIFO_INTR_0, 0x4000_0100);
        gpu.set(PFIFO_INTR_RUNLIST, 0x0000_1fff);
        gpu.set(PFIFO_INTR_SCHED_ERROR, PFIFO_SCHED_ERROR_CTXSW_TIMEOUT);
        gpu.set(FECS_CURRENT_CTX, 0x8000_1234);

        let mut svc = StormGuardedServicer::new(PMC_BIT_PFIFO | PMC_BIT_PGRAPH);
        let mut out = ServiceOutcome::default();
        let mut sink = RecSink(None);
        svc.thread_service_into_with_sink(&mut gpu, &mut out, &mut sink)
            .expect("service succeeds");

        assert_eq!(out.pfifo_serviced, 0x4000_0100);
        assert_eq!(out.pfifo_sched_error, PFIFO_SCHED_ERROR_CTXSW_TIMEOUT);
        assert_eq!(out.fatal_xid, XID_FIFO_CTXSW_TIMEOUT);
        assert_eq!(out.fatal_inst_ptr, 0x0000_0123_4000);
        assert_eq!(sink.0, Some((XID_FIFO_CTXSW_TIMEOUT, 0x0000_0123_4000)));
    }

    #[test]
    fn pbdma_interrupt_clears_per_pbdma_status_without_quarantining_pfifo() {
        struct PbdmaGpu {
            pbdma_i0: [u32; 14],
            pbdma_i1: [u32; 14],
            pfifo_other: u32,
            en0: u32,
        }
        impl PbdmaGpu {
            fn pbdma_mask(&self) -> u32 {
                let mut m = 0u32;
                for i in 0..14 {
                    if self.pbdma_i0[i] != 0 || self.pbdma_i1[i] != 0 {
                        m |= 1u32 << i;
                    }
                }
                m
            }
            fn pfifo0(&self) -> u32 {
                let mut v = self.pfifo_other;
                if self.pbdma_mask() != 0 {
                    v |= PFIFO_INTR_0_PBDMA_INTR;
                }
                v
            }
        }
        impl RegisterIo for PbdmaGpu {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if offset == PMC_INTR_0 {
                    return Ok(if self.pfifo0() != 0 { PMC_BIT_PFIFO } else { 0 });
                }
                if offset == PMC_INTR_EN_0 {
                    return Ok(self.en0);
                }
                if offset == PFIFO_INTR_0 {
                    return Ok(self.pfifo0());
                }
                if offset == PFIFO_INTR_PBDMA_ID {
                    return Ok(self.pbdma_mask());
                }
                if offset >= PPBDMA_INTR_0_BASE {
                    let rel = offset - PPBDMA_INTR_0_BASE;
                    let idx = (rel / PPBDMA_STRIDE) as usize;
                    let sub = rel % PPBDMA_STRIDE;
                    if idx < 14 {
                        if sub == 0 {
                            return Ok(self.pbdma_i0[idx]);
                        }
                        if sub == 0x40 {
                            return Ok(self.pbdma_i1[idx]);
                        }
                    }
                }
                Ok(0)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    PFIFO_INTR_0 => self.pfifo_other &= !value,
                    PMC_INTR_EN_SET_0 => self.en0 |= value,
                    PMC_INTR_EN_CLEAR_0 => self.en0 &= !value,
                    _ if offset >= PPBDMA_INTR_0_BASE => {
                        let rel = offset - PPBDMA_INTR_0_BASE;
                        let idx = (rel / PPBDMA_STRIDE) as usize;
                        let sub = rel % PPBDMA_STRIDE;
                        if idx < 14 {
                            if sub == 0 {
                                self.pbdma_i0[idx] &= !value;
                            } else if sub == 0x40 {
                                self.pbdma_i1[idx] &= !value;
                            }
                        }
                    }
                    _ => {}
                }
                Ok(())
            }
        }

        let mut gpu = PbdmaGpu {
            pbdma_i0: [0; 14],
            pbdma_i1: [0; 14],
            pfifo_other: 0,
            en0: PMC_BIT_PFIFO | PMC_BIT_PGRAPH,
        };
        gpu.pbdma_i0[2] = 0x0040_0000; // GPENTRY / METHOD error
        gpu.pbdma_i1[13] = 0x0000_0004;

        let mut svc = StormGuardedServicer::new(PMC_BIT_PFIFO | PMC_BIT_PGRAPH);
        let out = svc
            .thread_service(&mut gpu)
            .expect("pbdma service succeeds");

        assert_eq!(out.stuck_mask, 0);
        assert_eq!(out.rearmed_mask, PMC_BIT_PFIFO | PMC_BIT_PGRAPH);
        assert_eq!(out.pbdma_id_mask, (1 << 2) | (1 << 13));
        assert_eq!(out.pbdma_intr0, 0x0040_0000);
        assert_eq!(out.pbdma_intr1, 0x0000_0004);
        assert_eq!(out.fatal_xid, XID_PBDMA_ERROR);
        assert_eq!(gpu.pbdma_mask(), 0);
    }

    #[test]
    fn pbdma_fatal_memdat_timeout_reads_status_inst_before_clear_and_records_xid32() {
        struct OrderedPbdmaGpu {
            i0: [u32; 14],
            i1: [u32; 14],
            status_inst: [u32; 14],
            en0: u32,
        }
        impl OrderedPbdmaGpu {
            fn pbdma_mask(&self) -> u32 {
                let mut m = 0u32;
                for i in 0..14 {
                    if self.i0[i] != 0 || self.i1[i] != 0 {
                        m |= 1u32 << i;
                    }
                }
                m
            }
        }
        impl RegisterIo for OrderedPbdmaGpu {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if offset == PMC_INTR_0 {
                    return Ok(if self.pbdma_mask() != 0 {
                        PMC_BIT_PFIFO
                    } else {
                        0
                    });
                }
                if offset == PMC_INTR_EN_0 {
                    return Ok(self.en0);
                }
                if offset == PFIFO_INTR_0 {
                    return Ok(if self.pbdma_mask() != 0 {
                        PFIFO_INTR_0_PBDMA_INTR
                    } else {
                        0
                    });
                }
                if offset == PFIFO_INTR_PBDMA_ID {
                    return Ok(self.pbdma_mask());
                }
                if (PFIFO_PBDMA_STATUS_INST_BASE..PFIFO_PBDMA_STATUS_INST_BASE + 14 * 4)
                    .contains(&offset)
                {
                    let idx = ((offset - PFIFO_PBDMA_STATUS_INST_BASE) / 4) as usize;
                    return Ok(self.status_inst[idx]);
                }
                if offset >= PPBDMA_INTR_0_BASE {
                    let rel = offset - PPBDMA_INTR_0_BASE;
                    let idx = (rel / PPBDMA_STRIDE) as usize;
                    let sub = rel % PPBDMA_STRIDE;
                    if idx < 14 {
                        if sub == 0 {
                            return Ok(self.i0[idx]);
                        }
                        if sub == 0x40 {
                            return Ok(self.i1[idx]);
                        }
                    }
                }
                Ok(0)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    PMC_INTR_EN_SET_0 => self.en0 |= value,
                    PMC_INTR_EN_CLEAR_0 => self.en0 &= !value,
                    _ if offset >= PPBDMA_INTR_0_BASE => {
                        let rel = offset - PPBDMA_INTR_0_BASE;
                        let idx = (rel / PPBDMA_STRIDE) as usize;
                        let sub = rel % PPBDMA_STRIDE;
                        if idx < 14 {
                            if sub == 0 {
                                self.i0[idx] &= !value;
                            } else if sub == 0x40 {
                                self.i1[idx] &= !value;
                            }
                            // Simulate hardware unfreezing and switching out the channel
                            // as soon as the stalling PBDMA interrupt is cleared.
                            if self.i0[idx] == 0 && self.i1[idx] == 0 {
                                self.status_inst[idx] = 0;
                            }
                        }
                    }
                    _ => {}
                }
                Ok(())
            }
        }

        struct VecSink {
            cap: usize,
            seen: std::vec::Vec<(u32, Option<u64>, u32, u32, u32)>,
        }
        impl FatalFaultSink for VecSink {
            fn can_accept(&mut self) -> bool {
                self.seen.len() < self.cap
            }
            fn record(&mut self, summary: PgraphExceptionSummary, xid_code: u32) {
                self.seen.push((
                    xid_code,
                    summary.faulting_inst_ptr(),
                    summary.exception,
                    summary.gpc_detail,
                    summary.warp_esr,
                ));
            }
        }

        let mut gpu = OrderedPbdmaGpu {
            i0: [0; 14],
            i1: [0; 14],
            status_inst: [0; 14],
            en0: PMC_BIT_PFIFO | PMC_BIT_PGRAPH,
        };
        gpu.i0[0] = 0x0000_0008; // NV_PPBDMA_INTR_0_MEMDAT_TIMEOUT
        gpu.status_inst[0] = 0x8003_4567;

        let mut svc = StormGuardedServicer::new(PMC_BIT_PFIFO | PMC_BIT_PGRAPH);
        let mut out = ServiceOutcome::default();
        let mut sink = VecSink {
            cap: 4,
            seen: std::vec::Vec::new(),
        };
        svc.thread_service_into_with_sink(&mut gpu, &mut out, &mut sink)
            .expect("service succeeds");

        assert_eq!(out.stuck_mask, 0);
        assert_eq!(out.fatal_xid, XID_PBDMA_ERROR);
        assert_eq!(out.fatal_inst_ptr, 0x0000_3456_7000);
        assert_eq!(out.pbdma_id_mask, 1);
        assert_eq!(out.pbdma_intr0, 0x0000_0008);
        assert_eq!(gpu.pbdma_mask(), 0);
        assert_eq!(
            sink.seen,
            std::vec![(XID_PBDMA_ERROR, Some(0x0000_3456_7000), 0x8, 0, 1)]
        );
    }

    #[test]
    fn pbdma_method_error_drops_the_failed_method_before_the_interrupt() {
        const PBDMA: u32 = 0x4000; // PBDMA 2
        const METHOD: u32 = 0x400c0 + PBDMA;
        const DATA: u32 = 0x400c4 + PBDMA;
        const INTR_0: u32 = 0x40108 + PBDMA;
        /// `INTR_0` stays pending until slot 0 holds the NOP, if `method_error`.
        struct MethodGpu {
            boot0: u32,
            intr0: u32,
            method_error: bool,
            inst: u32,
            method: u32,
            en0: u32,
            writes: std::vec::Vec<(u32, u32)>,
        }
        impl RegisterIo for MethodGpu {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                let pending = self.intr0 != 0;
                Ok(match offset {
                    PMC_BOOT_0 => self.boot0,
                    PMC_INTR_0 if pending => PMC_BIT_PFIFO,
                    PMC_INTR_EN_0 => self.en0,
                    PFIFO_INTR_0 if pending => PFIFO_INTR_0_PBDMA_INTR,
                    PFIFO_INTR_PBDMA_ID if pending => 1 << 2,
                    METHOD => self.method,
                    0x2798 => self.inst, // NV_PFIFO_PBDMA_STATUS_INST(2)
                    INTR_0 => self.intr0,
                    _ => 0,
                })
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    PMC_INTR_EN_SET_0 => self.en0 |= value,
                    PMC_INTR_EN_CLEAR_0 => self.en0 &= !value,
                    METHOD => self.method = value,
                    INTR_0 if !self.method_error || self.method == 0x8040_0008 => {
                        self.intr0 &= !value;
                    }
                    _ => {}
                }
                if (0x40000..0x60000).contains(&offset) {
                    self.writes.push((offset, value));
                }
                Ok(())
            }
        }
        struct Sink(bool, u32);
        impl FatalFaultSink for Sink {
            fn can_accept(&mut self) -> bool {
                self.0
            }
            fn record(&mut self, _summary: PgraphExceptionSummary, xid_code: u32) {
                assert_eq!(xid_code, XID_PBDMA_ERROR);
                self.1 += 1;
            }
        }
        let run = |boot0, intr0, method_error, inst, room| {
            let mut gpu = MethodGpu {
                boot0,
                intr0,
                method_error,
                inst,
                method: 0xa001_0010,
                en0: PMC_BIT_PFIFO,
                writes: std::vec::Vec::new(),
            };
            let mut sink = Sink(room, 0);
            let mut out = ServiceOutcome::default();
            StormGuardedServicer::new(PMC_BIT_PFIFO)
                .thread_service_into_with_sink(&mut gpu, &mut out, &mut sink)
                .unwrap();
            (gpu.writes, sink.1, out.stuck_mask)
        };
        const GV100: u32 = 0x1400_00a1;
        const GP104: u32 = 0x1340_00a1;
        const INST: u32 = 0x8000_0abc;
        // Stock's writes for each interrupt bit: `_nv027740rm`, then `_nv028346rm`.
        for (boot0, bit) in [
            (GV100, 0x0010_0000),
            (GV100, 0x0020_0000),
            (GV100, 0x0200_0000),
            (GP104, 0x0020_0000),
            (GP104, 0x0200_0000),
        ] {
            let (writes, xids, stuck) = run(boot0, bit, true, INST, true);
            let stock = [(METHOD, 0x8040_0008), (DATA, 0), (INTR_0, bit)];
            assert_eq!(writes, stock, "{boot0:#x} {bit:#x}");
            assert_eq!((xids, stuck), (1, 0), "{boot0:#x} {bit:#x}");
        }
        // Stock leaves slot 0 alone for unlogged/non-method bits, and bit 20 is XBARCONNECT
        // (silently cleared with 0 Xids) on Pascal (`#1611` stock 580.178.04 GM107/Pascal REA).
        for (boot0, bit, want_xids) in [(GV100, 0x8, 1), (GP104, 0x0010_0000, 0)] {
            let (writes, xids, _) = run(boot0, bit, false, INST, true);
            assert_eq!(writes, [(INTR_0, bit)], "{boot0:#x} {bit:#x}");
            assert_eq!(xids, want_xids, "{boot0:#x} {bit:#x}");
        }
        // Benign `PPBDMA_INTR_0_DEVICE` (bit 23) services slot 0 (`DATA=0`, `METHOD=NOP`) before W1C.
        let (dev_writes, dev_xids, _) = run(GV100, 0x0080_0000, false, INST, true);
        assert_eq!(
            dev_writes,
            [(DATA, 0), (METHOD, 0x8040_0008), (INTR_0, 0x0080_0000)]
        );
        assert_eq!(dev_xids, 0);
        // No channel: stock drops the method for bit 20 only.
        for bit in [0x0020_0000, 0x0200_0000] {
            assert_eq!(run(GV100, bit, false, 0, true).0, [(INTR_0, bit)]);
        }
        let dropped = [(METHOD, 0x8040_0008), (DATA, 0), (INTR_0, 0x0010_0000)];
        assert_eq!(run(GV100, 0x0010_0000, true, 0, true).0, dropped);
        // A failed register read has bits 20 and 25 set, but is not an interrupt at all.
        let (writes, xids, _) = run(GV100, 0xbad0_0100, false, INST, true);
        assert_eq!((writes.as_slice(), xids), (&[][..], 0));
        // No room to record the fault: everything stays as it is for the next pass.
        assert!(run(GV100, 0x0020_0000, true, INST, false).0.is_empty());
    }

    #[test]
    fn pbdma_fatal_resolves_channel_fallback_and_skips_stale_chsw_load_tsg() {
        // 1. ID_TYPE == CHID -> NV_PCCSR_CHANNEL_INST(chid)
        let mut gpu = FakeGpu::new();
        gpu.set(PFIFO_PBDMA_STATUS_INST_BASE + 4, 0);
        gpu.set(PFIFO_PBDMA_STATUS_BASE + 4, (1 << 13) | 42); // CHAN_STATUS=VALID, ID_TYPE=CHID, ID=42
        gpu.set(PCCSR_CHANNEL_INST_BASE + 42 * 8, 0x8000_0abc);
        assert_eq!(read_pbdma_faulting_ctx(&mut gpu, 1).unwrap(), 0x8000_0abc);

        // 2. ID_TYPE == TSGID -> NV_PPBDMA_CHANNEL(p) -> NV_PCCSR_CHANNEL_INST(chid)
        let mut gpu2 = FakeGpu::new();
        gpu2.set(PFIFO_PBDMA_STATUS_BASE + 8, (1 << 13) | (1 << 12) | 7); // VALID, TSGID=7
        gpu2.set(PPBDMA_CHANNEL_BASE + 2 * PPBDMA_STRIDE, 99);
        gpu2.set(PCCSR_CHANNEL_INST_BASE + 99 * 8, 0x8000_0def);
        assert_eq!(read_pbdma_faulting_ctx(&mut gpu2, 2).unwrap(), 0x8000_0def);

        // 3. CHAN_STATUS == CHSW_LOAD (5) with NEXT_ID_TYPE == TSGID must NOT read stale NV_PPBDMA_CHANNEL
        let mut gpu3 = FakeGpu::new();
        gpu3.set(
            PFIFO_PBDMA_STATUS_BASE + 12,
            (5 << 13) | (1 << 28) | (3 << 16),
        );
        gpu3.set(PPBDMA_CHANNEL_BASE + 3 * PPBDMA_STRIDE, 99);
        gpu3.set(PCCSR_CHANNEL_INST_BASE + 99 * 8, 0x8000_0def);
        assert_eq!(read_pbdma_faulting_ctx(&mut gpu3, 3).unwrap(), 0);

        // 4. CHAN_STATUS == CHSW_LOAD (5) with NEXT_ID_TYPE == CHID resolves NEXT_ID
        let mut gpu4 = FakeGpu::new();
        gpu4.set(PFIFO_PBDMA_STATUS_BASE + 12, (5 << 13) | (55 << 16));
        gpu4.set(PCCSR_CHANNEL_INST_BASE + 55 * 8, 0x8000_0555);
        assert_eq!(read_pbdma_faulting_ctx(&mut gpu4, 3).unwrap(), 0x8000_0555);
    }

    #[test]
    fn pbdma_fatal_respects_sink_backpressure_without_quarantining_pfifo() {
        struct CapSink {
            cap: usize,
            seen: std::vec::Vec<(u32, u32)>,
        }
        impl FatalFaultSink for CapSink {
            fn can_accept(&mut self) -> bool {
                self.seen.len() < self.cap
            }
            fn record(&mut self, summary: PgraphExceptionSummary, xid_code: u32) {
                self.seen.push((xid_code, summary.warp_esr));
            }
        }

        struct TwoPbdmaGpu {
            i0: [u32; 14],
            en0: u32,
        }
        impl TwoPbdmaGpu {
            fn mask(&self) -> u32 {
                let mut m = 0;
                for (i, &v) in self.i0.iter().enumerate() {
                    if v != 0 {
                        m |= 1u32 << i;
                    }
                }
                m
            }
        }
        impl RegisterIo for TwoPbdmaGpu {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    PMC_INTR_0 => Ok(if self.mask() != 0 { PMC_BIT_PFIFO } else { 0 }),
                    PMC_INTR_EN_0 => Ok(self.en0),
                    PFIFO_INTR_0 => Ok(if self.mask() != 0 {
                        PFIFO_INTR_0_PBDMA_INTR
                    } else {
                        0
                    }),
                    PFIFO_INTR_PBDMA_ID => Ok(self.mask()),
                    _ if offset >= PPBDMA_INTR_0_BASE => {
                        let rel = offset - PPBDMA_INTR_0_BASE;
                        let idx = (rel / PPBDMA_STRIDE) as usize;
                        let sub = rel % PPBDMA_STRIDE;
                        Ok(if idx < 14 && sub == 0 {
                            self.i0[idx]
                        } else {
                            0
                        })
                    }
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    PMC_INTR_EN_SET_0 => self.en0 |= value,
                    PMC_INTR_EN_CLEAR_0 => self.en0 &= !value,
                    _ if offset >= PPBDMA_INTR_0_BASE => {
                        let rel = offset - PPBDMA_INTR_0_BASE;
                        let idx = (rel / PPBDMA_STRIDE) as usize;
                        let sub = rel % PPBDMA_STRIDE;
                        if idx < 14 && sub == 0 {
                            self.i0[idx] &= !value;
                        }
                    }
                    _ => {}
                }
                Ok(())
            }
        }

        let mut gpu = TwoPbdmaGpu {
            i0: [0; 14],
            en0: PMC_BIT_PFIFO,
        };
        gpu.i0[0] = 0x8;
        gpu.i0[2] = 0x8;

        let mut svc = StormGuardedServicer::new(PMC_BIT_PFIFO);
        let mut out = ServiceOutcome::default();
        let mut sink = CapSink {
            cap: 1,
            seen: std::vec::Vec::new(),
        };
        svc.thread_service_into_with_sink(&mut gpu, &mut out, &mut sink)
            .expect("service succeeds");

        assert_eq!(sink.seen, std::vec![(XID_PBDMA_ERROR, 1 << 0)]);
        assert_eq!(out.pbdma_id_mask, 1 << 0);
        assert_eq!(gpu.i0[0], 0);
        assert_eq!(
            gpu.i0[2], 0x8,
            "deferred PBDMA must stay pending in hardware"
        );
        assert_eq!(svc.stuck_mask, 0, "deferred PFIFO must not be quarantined");
        assert_eq!(svc.active_mask, PMC_BIT_PFIFO);
    }

    #[test]
    fn pbdma_device_sw_method_and_bus_error_do_not_trigger_xid32() {
        struct CountSink(usize);
        impl FatalFaultSink for CountSink {
            fn can_accept(&mut self) -> bool {
                false
            }
            fn record(&mut self, _summary: PgraphExceptionSummary, _xid_code: u32) {
                self.0 += 1;
            }
        }
        struct RecordingGpu {
            base: FakeGpu,
            writes: std::vec::Vec<(u32, u32)>,
        }
        impl RegisterIo for RecordingGpu {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                self.base.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                self.writes.push((offset, value));
                if offset == PPBDMA_INTR_0_BASE || offset == PPBDMA_INTR_0_BASE + PPBDMA_STRIDE {
                    let cur = self.base.get(offset);
                    self.base.set(offset, cur & !value);
                    return Ok(());
                }
                self.base.write32(offset, value)
            }
        }

        let mut gpu = RecordingGpu {
            base: FakeGpu::new(),
            writes: std::vec::Vec::new(),
        };
        gpu.base.set(PFIFO_INTR_0, PFIFO_INTR_0_PBDMA_INTR);
        gpu.base.set(PFIFO_INTR_PBDMA_ID, (1 << 0) | (1 << 1));
        gpu.base.set(PPBDMA_INTR_0_BASE, PPBDMA_INTR_0_DEVICE); // benign SW method
        gpu.base.set(PPBDMA_INTR_0_BASE + PPBDMA_STRIDE, u32::MAX); // unreadable bus error

        let mut svc = StormGuardedServicer::new(PMC_BIT_PFIFO);
        let mut out = ServiceOutcome::default();
        let mut sink = CountSink(0);
        svc.thread_service_into_with_sink(&mut gpu, &mut out, &mut sink)
            .expect("service succeeds");

        assert_eq!(sink.0, 0);
        assert_eq!(out.fatal_xid, 0);
        assert_eq!(out.pbdma_id_mask, 1 << 0);
        assert_eq!(out.pbdma_intr0, PPBDMA_INTR_0_DEVICE);
        assert_eq!(gpu.base.get(PPBDMA_INTR_0_BASE), 0);
        assert!(gpu
            .writes
            .contains(&(PPBDMA_INTR_0_BASE, PPBDMA_INTR_0_DEVICE)));
        assert!(!gpu
            .writes
            .iter()
            .any(|&(reg, _)| reg == PPBDMA_INTR_0_BASE + PPBDMA_STRIDE));
    }

    #[test]
    fn pfifo_detail_errors_and_bad_tsg_are_captured_accurately() {
        let mut gpu = FakeGpu::new();
        gpu.set(PFIFO_INTR_0, 0x0101_0101);
        gpu.set(PFIFO_INTR_BIND_ERROR, 0x03);
        gpu.set(PFIFO_INTR_SCHED_ERROR, 0x20); // BAD_TSG (not CTXSW_TIMEOUT)
        gpu.set(PFIFO_INTR_CHSW_ERROR, 0x02);
        gpu.set(PFIFO_INTR_LB_ERROR, 0x05);

        let mut svc = StormGuardedServicer::new(PMC_BIT_PFIFO);
        let out = svc.thread_service(&mut gpu).expect("service succeeds");
        assert_eq!(out.pfifo_bind_error, 0x03);
        assert_eq!(out.pfifo_sched_error, 0x20);
        assert_eq!(out.pfifo_chsw_error, 0x02);
        assert_eq!(out.pfifo_lb_error, 0x05);
        assert_eq!(out.fatal_xid, 0);
        assert_eq!(out.stuck_mask, 0);
    }

    #[test]
    fn poll_non_replayable_mmu_fault_captures_and_clears_valid() {
        struct FaultGpu {
            regs: BTreeMap<u32, u32>,
            cleared: bool,
        }
        impl RegisterIo for FaultGpu {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                Ok(self.regs.get(&offset).copied().unwrap_or(0))
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == MMU_FAULT_STATUS && (value & MMU_FAULT_STATUS_VALID) != 0 {
                    let cur = self.regs.get(&offset).copied().unwrap_or(0);
                    self.regs.insert(offset, cur & !MMU_FAULT_STATUS_VALID);
                    self.cleared = true;
                }
                Ok(())
            }
        }

        let mut gpu = FaultGpu {
            regs: BTreeMap::new(),
            cleared: false,
        };
        assert_eq!(poll_non_replayable_mmu_fault(&mut gpu).unwrap(), None);

        gpu.regs
            .insert(MMU_FAULT_STATUS, MMU_FAULT_STATUS_VALID | 0x2);
        gpu.regs.insert(MMU_FAULT_ADDR_LO, 0x1234_5001);
        gpu.regs.insert(MMU_FAULT_ADDR_HI, 0x0000_007f);
        gpu.regs.insert(MMU_FAULT_INST_LO, 0xabcd_0000);
        gpu.regs.insert(MMU_FAULT_INST_HI, 0x0000_0003);
        gpu.regs.insert(MMU_FAULT_INFO, 0xdead_beef);

        let f = poll_non_replayable_mmu_fault(&mut gpu)
            .unwrap()
            .expect("fault decoded");
        assert!(gpu.cleared);
        assert_eq!(f.fault_va, 0x0000_007f_1234_5000);
        assert_eq!(f.inst_ptr, 0x0000_0003_abcd_0000);
        assert_eq!(f.fault_info, 0xdead_beef);
        assert_eq!(f.fault_status, MMU_FAULT_STATUS_VALID | 0x2);
        assert_eq!(poll_non_replayable_mmu_fault(&mut gpu).unwrap(), None);

        // Bus-error all-ones detail reads return Err(0x65) without clearing.
        gpu.cleared = false;
        gpu.regs.insert(MMU_FAULT_STATUS, MMU_FAULT_STATUS_VALID);
        for r in [
            MMU_FAULT_ADDR_LO,
            MMU_FAULT_ADDR_HI,
            MMU_FAULT_INST_LO,
            MMU_FAULT_INST_HI,
            MMU_FAULT_INFO,
        ] {
            gpu.regs.insert(r, u32::MAX);
        }
        assert_eq!(
            poll_non_replayable_mmu_fault(&mut gpu),
            Err(NvStatus(0x0000_0065))
        );
        assert!(!gpu.cleared);

        // A single unreadable instance half (inst_hi == u32::MAX) must also reject without clearing.
        gpu.regs.insert(MMU_FAULT_ADDR_LO, 0x1234_5000);
        gpu.regs.insert(MMU_FAULT_ADDR_HI, 0x0000_007f);
        gpu.regs.insert(MMU_FAULT_INST_LO, 0x1234_5000);
        gpu.regs.insert(MMU_FAULT_INST_HI, u32::MAX);
        gpu.regs.insert(MMU_FAULT_INFO, 0x0000_0001);
        assert_eq!(
            poll_non_replayable_mmu_fault(&mut gpu),
            Err(NvStatus(0x0000_0065))
        );
        assert!(!gpu.cleared);

        // An unreadable all-ones MMU_FAULT_STATUS must be distinguished from VALID==0 so
        // callers never mistake bus loss for an empty fault latch.
        gpu.regs.insert(MMU_FAULT_STATUS, u32::MAX);
        assert_eq!(
            poll_non_replayable_mmu_fault(&mut gpu),
            Err(NvStatus(0x0000_0065))
        );
        assert!(!gpu.cleared);
    }

    #[test]
    fn clear_pgraph_exceptions_captures_sm_global_esr() {
        let mut gpu = FakeGpu::new();
        gpu.set(PGRAPH_INTR, PGRAPH_INTR_EXCEPTION);
        gpu.set(PGRAPH_EXCEPTION, PGRAPH_EX_GPC);
        gpu.set(PGRAPH_EXCEPTION1, 1 << 0);
        let base = 0x0050_4000;
        gpu.set(base + 0x508, 2);
        gpu.set(base + 0x614, 0x0001);
        gpu.set(base + 0x734, 0x0004);
        gpu.set(base + 0x7b4, 0x1c00);

        let mut svc = StormGuardedServicer::new(PMC_BIT_PGRAPH);
        let out = svc.thread_service(&mut gpu).expect("service succeeds");
        assert_eq!(out.pgraph_sm_global_esr, 0x1c05);
        // `base + 0x734 = 0x0004` is `MULTIPLE_WARP_ERRORS`, which now triggers Xid 13 RC.
        assert_eq!(out.fatal_xid, crate::gpu::rc_recovery::xid::GR_EXCEPTION);
    }

    #[test]
    fn pgraph_detail_aggregation_preserves_zero_gpc0_tpc0_across_passes_gp10x_and_volta() {
        /// Multi-pass mock GPU that serves a sequence of `PGRAPH_INTR_EXCEPTION` snapshots,
        /// advancing to the next snapshot each time `PGRAPH_INTR` is W1C-cleared.
        struct MultiPassPgraphGpu {
            boot0: u32,
            en0: u32,
            passes: std::vec::Vec<BTreeMap<u32, u32>>,
            idx: usize,
        }
        impl MultiPassPgraphGpu {
            fn active(&self) -> bool {
                self.idx < self.passes.len()
            }
        }
        impl RegisterIo for MultiPassPgraphGpu {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    PMC_BOOT_0 => Ok(self.boot0),
                    PMC_INTR_0 => Ok(if self.active() { PMC_BIT_PGRAPH } else { 0 }),
                    PMC_INTR_EN_0 => Ok(self.en0),
                    PGRAPH_INTR => Ok(if self.active() {
                        PGRAPH_INTR_EXCEPTION
                    } else {
                        0
                    }),
                    PGRAPH_FIFO => Ok(1),
                    _ => Ok(self.passes.get(self.idx).map_or(0, |m| answer(m, offset))),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    PMC_INTR_EN_SET_0 => self.en0 |= value,
                    PMC_INTR_EN_CLEAR_0 => self.en0 &= !value,
                    PGRAPH_INTR
                        if (value & PGRAPH_INTR_EXCEPTION) != 0 && self.idx < self.passes.len() =>
                    {
                        self.idx += 1;
                    }
                    _ => {}
                }
                Ok(())
            }
        }

        let gpc0_tpc0 = 0x0050_4000u32;
        let gpc0_tpc1 = 0x0050_4800u32;

        // Helper builders for GP10x (detail = (gpc << 28) | (tpc << 24), so GPC0/TPC0 == 0).
        let gp10x_fatal_tpc0 = || {
            let mut m = BTreeMap::new();
            m.insert(PGRAPH_EXCEPTION, PGRAPH_EX_GPC);
            m.insert(PGRAPH_EXCEPTION1, 1);
            m.insert(FECS_CURRENT_CTX, 0x8000_0100);
            m.insert(gpc0_tpc0 + 0x508, 2);
            m.insert(gpc0_tpc0 + GP10X_SM_HWW_WARP_ESR, 0x0000_000f);
            m
        };
        let gp10x_benign_tpc1 = || {
            let mut m = BTreeMap::new();
            m.insert(PGRAPH_EXCEPTION, PGRAPH_EX_GPC);
            m.insert(PGRAPH_EXCEPTION1, 1);
            m.insert(gpc0_tpc1 + 0x508, 2);
            m
        };

        // 1. GP10x: fatal GPC0/TPC0 (detail=0) followed by benign GPC0/TPC1 -> keeps 0.
        let mut gpu = MultiPassPgraphGpu {
            boot0: 0x1370_00a1,
            en0: PMC_BIT_PGRAPH,
            passes: std::vec![gp10x_fatal_tpc0(), gp10x_benign_tpc1()],
            idx: 0,
        };
        let out = StormGuardedServicer::new(PMC_BIT_PGRAPH)
            .thread_service(&mut gpu)
            .expect("gp10x fatal-then-benign succeeds");
        assert_eq!(out.fatal_xid, crate::gpu::rc_recovery::xid::GR_EXCEPTION);
        assert_eq!(out.pgraph_exception_detail, 0);
        assert!(out.pgraph_exception_detail_valid);
        assert!(out.pgraph_exception_detail_fatal);

        // 2. GP10x: benign GPC0/TPC1 followed by fatal GPC0/TPC0 (detail=0) -> reports 0.
        let mut gpu = MultiPassPgraphGpu {
            boot0: 0x1370_00a1,
            en0: PMC_BIT_PGRAPH,
            passes: std::vec![gp10x_benign_tpc1(), gp10x_fatal_tpc0()],
            idx: 0,
        };
        let out = StormGuardedServicer::new(PMC_BIT_PGRAPH)
            .thread_service(&mut gpu)
            .expect("gp10x benign-then-fatal succeeds");
        assert_eq!(out.fatal_xid, crate::gpu::rc_recovery::xid::GR_EXCEPTION);
        assert_eq!(out.pgraph_exception_detail, 0);
        assert!(out.pgraph_exception_detail_valid);
        assert!(out.pgraph_exception_detail_fatal);

        // Helper builders for Volta (GPC0/TPC0 with lrf_st=0 & g_esr=0 also yields detail == 0).
        let volta_fatal_tpc0 = || {
            let mut m = BTreeMap::new();
            m.insert(PGRAPH_EXCEPTION, PGRAPH_EX_GPC);
            m.insert(PGRAPH_EXCEPTION1, 1);
            m.insert(FECS_CURRENT_CTX, 0x8000_0200);
            m.insert(gpc0_tpc0 + 0x508, 2);
            m.insert(gpc0_tpc0 + 0x730, 0x0000_000d); // SM0 warp ESR -> Xid 13, detail == 0
            m
        };
        let volta_benign_tpc1 = || {
            let mut m = BTreeMap::new();
            m.insert(PGRAPH_EXCEPTION, PGRAPH_EX_GPC);
            m.insert(PGRAPH_EXCEPTION1, 1);
            m.insert(gpc0_tpc1 + 0x508, 2);
            m.insert(gpc0_tpc1 + 0x358, 0x0020); // benign corrected LRF SBE -> detail 0x0100_0020
            m
        };

        // 3. Volta: fatal GPC0/TPC0 (detail=0) followed by benign GPC0/TPC1 -> keeps 0.
        let mut gpu = MultiPassPgraphGpu {
            boot0: 0x1400_00a1,
            en0: PMC_BIT_PGRAPH,
            passes: std::vec![volta_fatal_tpc0(), volta_benign_tpc1()],
            idx: 0,
        };
        let out = StormGuardedServicer::new(PMC_BIT_PGRAPH)
            .thread_service(&mut gpu)
            .expect("volta fatal-then-benign succeeds");
        assert_eq!(out.fatal_xid, crate::gpu::rc_recovery::xid::GR_EXCEPTION);
        assert_eq!(out.pgraph_exception_detail, 0);
        assert!(out.pgraph_exception_detail_valid);
        assert!(out.pgraph_exception_detail_fatal);

        // 4. Volta: benign GPC0/TPC1 followed by fatal GPC0/TPC0 (detail=0) -> reports 0.
        let mut gpu = MultiPassPgraphGpu {
            boot0: 0x1400_00a1,
            en0: PMC_BIT_PGRAPH,
            passes: std::vec![volta_benign_tpc1(), volta_fatal_tpc0()],
            idx: 0,
        };
        let out = StormGuardedServicer::new(PMC_BIT_PGRAPH)
            .thread_service(&mut gpu)
            .expect("volta benign-then-fatal succeeds");
        assert_eq!(out.fatal_xid, crate::gpu::rc_recovery::xid::GR_EXCEPTION);
        assert_eq!(out.pgraph_exception_detail, 0);
        assert!(out.pgraph_exception_detail_valid);
        assert!(out.pgraph_exception_detail_fatal);

        // 5. Volta single pass: fatal GPC0/TPC0 (detail=0) alongside benign GPC0/TPC1 -> keeps 0.
        let mut single = FakeGpu::new();
        single.set(PMC_BOOT_0, 0x1400_00a1);
        single.set(PGRAPH_EXCEPTION, PGRAPH_EX_GPC);
        single.set(PGRAPH_EXCEPTION1, 1);
        single.set(FECS_CURRENT_CTX, 0x8000_0300);
        single.set(gpc0_tpc0 + 0x508, 2);
        single.set(gpc0_tpc0 + 0x730, 0x0000_000d);
        single.set(gpc0_tpc1 + 0x508, 2);
        single.set(gpc0_tpc1 + 0x358, 0x0020);
        let summary = clear_pgraph_exceptions(&mut single, false).unwrap();
        assert_eq!(summary.gpc_detail, 0);
        assert!(summary.gpc_detail_valid);
        assert!(summary.gpc_detail_fatal);
        assert_eq!(
            summary.fatal_xid_code(),
            Some(crate::gpu::rc_recovery::xid::GR_EXCEPTION)
        );

        // 6. Volta single pass: fatal global ESR on GPC0/TPC0 (detail=0) followed by
        //    warp ESR + uncorrectable ECC on GPC0/TPC1 is Xid 48, with the place of the ECC error.
        let mut first_fatal = FakeGpu::new();
        first_fatal.set(PMC_BOOT_0, 0x1400_00a1);
        first_fatal.set(PGRAPH_EXCEPTION, PGRAPH_EX_GPC);
        first_fatal.set(PGRAPH_EXCEPTION1, 1);
        first_fatal.set(FECS_CURRENT_CTX, 0x8000_0400);
        first_fatal.set(gpc0_tpc0 + 0x508, 2);
        first_fatal.set(gpc0_tpc0 + 0x734, 0x0004); // MULTIPLE_WARP_ERRORS on TPC0 (detail == 0)
        first_fatal.set(gpc0_tpc1 + 0x508, 2);
        first_fatal.set(gpc0_tpc1 + 0x358, 0x8000); // uncorrectable LRF ECC on TPC1
        first_fatal.set(gpc0_tpc1 + 0x730, 0x000d); // warp ESR on TPC1
        let summary2 = clear_pgraph_exceptions(&mut first_fatal, false).unwrap();
        assert_eq!(summary2.gpc_detail, 0x0100_8000);
        assert!(summary2.gpc_detail_valid);
        assert!(summary2.gpc_detail_fatal);
        assert_eq!(summary2.warp_esr, 0x000d);
        assert_eq!(summary2.sm_ecc_uncorrected, SM_ECC_UNIT_LRF);
        assert_eq!(
            summary2.fatal_xid_code(),
            Some(crate::gpu::rc_recovery::xid::DOUBLE_BIT_ECC)
        );
    }

    #[test]
    fn pbdma_faulting_ctx_rejects_pri_fault_words() {
        // PRI fault 0xbadf_1100 on STATUS_INST has bit 31 = 1 and must not decode as a live context
        // or cause drop_failed_pbdma_method to clobber NV_PPBDMA_METHOD0 on an unbound PBDMA.
        let mut gpu = FakeGpu::new();
        gpu.set(PMC_BOOT_0, 0x1400_00a1);
        gpu.set(PMC_INTR_EN_0, PMC_BIT_PFIFO);
        gpu.set(PFIFO_INTR_0, PFIFO_INTR_0_PBDMA_INTR);
        gpu.set(PFIFO_INTR_PBDMA_ID, 1);
        gpu.set(PPBDMA_INTR_0_BASE, 0x0020_0000);
        gpu.set(PFIFO_PBDMA_STATUS_INST_BASE, 0xbadf_1100);
        gpu.set(PPBDMA_METHOD0_BASE, 0x1234_5678);
        let out = StormGuardedServicer::new(PMC_BIT_PFIFO)
            .thread_service(&mut gpu)
            .expect("PBDMA IRQ service succeeds");
        assert_eq!((out.fatal_xid, out.fatal_inst_ptr), (XID_PBDMA_ERROR, 0));
        assert_eq!(gpu.read32(PPBDMA_METHOD0_BASE).unwrap(), 0x1234_5678);

        // PRI fault 0xbadf_2005 on PBDMA_STATUS (chan_status=1, ID_TYPE=CHID, chid=5) must not
        // blame channel 5.
        let mut gpu2 = FakeGpu::new();
        gpu2.set(PFIFO_PBDMA_STATUS_INST_BASE, 0);
        gpu2.set(PFIFO_PBDMA_STATUS_BASE, 0xbadf_2005);
        gpu2.set(PCCSR_CHANNEL_INST_BASE + 5 * 8, 0x8001_2345);
        assert_eq!(read_pbdma_faulting_ctx(&mut gpu2, 0).unwrap(), 0);

        // PRI fault on PPBDMA_CHANNEL (TSGID path) must not index PCCSR_CHANNEL_INST.
        let mut gpu3 = FakeGpu::new();
        gpu3.set(PFIFO_PBDMA_STATUS_INST_BASE, 0);
        gpu3.set(PFIFO_PBDMA_STATUS_BASE, (1 << 13) | (1 << 12));
        gpu3.set(PPBDMA_CHANNEL_BASE, 0xbadf_1003);
        gpu3.set(PCCSR_CHANNEL_INST_BASE + 3 * 8, 0x8002_3456);
        assert_eq!(read_pbdma_faulting_ctx(&mut gpu3, 0).unwrap(), 0);

        // PRI fault on PCCSR_CHANNEL_INST must return 0.
        let mut gpu4 = FakeGpu::new();
        gpu4.set(PFIFO_PBDMA_STATUS_INST_BASE, 0);
        gpu4.set(PFIFO_PBDMA_STATUS_BASE, (1 << 13) | 4);
        gpu4.set(PCCSR_CHANNEL_INST_BASE + 4 * 8, 0xbadf_1100);
        assert_eq!(read_pbdma_faulting_ctx(&mut gpu4, 0).unwrap(), 0);

        // PRI fault on STATUS_INST falls back to PBDMA_STATUS + PCCSR_CHANNEL_INST.
        let mut gpu5 = FakeGpu::new();
        gpu5.set(PFIFO_PBDMA_STATUS_INST_BASE, 0xbadf_1100);
        gpu5.set(PFIFO_PBDMA_STATUS_BASE, (1 << 13) | 7);
        gpu5.set(PCCSR_CHANNEL_INST_BASE + 7 * 8, 0x8000_1234);
        assert_eq!(read_pbdma_faulting_ctx(&mut gpu5, 0).unwrap(), 0x8000_1234);
        let si = PFIFO_PBDMA_STATUS_INST_BASE;
        let (i0, sb) = (PPBDMA_INTR_0_BASE, PFIFO_PBDMA_STATUS_BASE);
        let r = [(i0, 0x20_0000), (si, 0xbadf_1100), (sb, 0xbadf_2005)];
        let e = Some((sb, Err(NvStatus(0x28)), 1));
        for (f, ok, rem) in [(None, true, 0), (e, false, 0x20_0000)] {
            let mut g = mk_pri(&r, f);
            let res = run_pri(&mut g, PMC_BIT_PFIFO);
            assert!(res.is_ok() == ok && g.0.get(i0) == rem);
            assert!(res.is_err() || res.unwrap().1 == [(XID_PBDMA_ERROR, None)]);
        }
    }

    #[test]
    fn peek_non_replayable_mmu_fault_rejects_pri_fault_words() {
        let mut gpu = FakeGpu::new();
        for reg in [
            MMU_FAULT_STATUS,
            MMU_FAULT_ADDR_LO,
            MMU_FAULT_ADDR_HI,
            MMU_FAULT_INST_LO,
            MMU_FAULT_INST_HI,
            MMU_FAULT_INFO,
        ] {
            gpu.set(reg, 0xbadf_1100);
        }
        assert_eq!(
            poll_non_replayable_mmu_fault(&mut gpu),
            Err(NvStatus(0x0000_0065))
        );
        assert_eq!(gpu.read32(MMU_FAULT_STATUS).unwrap(), 0xbadf_1100);

        // Valid aligned low addresses (including aperture/engine bits) must NOT be rejected.
        for inst_lo in [0xbad0_1000u32, 0xbadf_1100, 0xbadf_1900, 0xbadf_1d00] {
            let mut valid_inst = FakeGpu::new();
            valid_inst.set(MMU_FAULT_STATUS, MMU_FAULT_STATUS_VALID);
            valid_inst.set(MMU_FAULT_ADDR_LO, 0x1000);
            valid_inst.set(MMU_FAULT_ADDR_HI, 0x1);
            valid_inst.set(MMU_FAULT_INST_LO, inst_lo);
            valid_inst.set(MMU_FAULT_INST_HI, 0x0);
            valid_inst.set(MMU_FAULT_INFO, 0x10);
            let got = peek_non_replayable_mmu_fault(&mut valid_inst)
                .expect("valid inst_lo succeeds")
                .expect("fault present");
            assert_eq!(got.inst_ptr, u64::from(inst_lo & !0xfff));
        }

        for addr_lo in [0xbad0_1000u32, 0xbad0_1003, 0xffff_f003] {
            let mut valid_addr = FakeGpu::new();
            valid_addr.set(MMU_FAULT_STATUS, MMU_FAULT_STATUS_VALID);
            valid_addr.set(MMU_FAULT_ADDR_LO, addr_lo);
            valid_addr.set(MMU_FAULT_ADDR_HI, 0x1);
            valid_addr.set(MMU_FAULT_INST_LO, 0x2000);
            valid_addr.set(MMU_FAULT_INST_HI, 0x0);
            valid_addr.set(MMU_FAULT_INFO, 0x10);
            let got_va = peek_non_replayable_mmu_fault(&mut valid_addr)
                .expect("valid addr_lo succeeds")
                .expect("fault present");
            assert_eq!(got_va.fault_va, (1u64 << 32) | u64::from(addr_lo & !0xfff));
        }
        let mut ok = FakeGpu::new();
        ok.set(MMU_FAULT_STATUS, MMU_FAULT_STATUS_VALID);
        ok.set(MMU_FAULT_ADDR_LO, 0x1000);
        ok.set(MMU_FAULT_INST_LO, 0x2000);
        ok.set(MMU_FAULT_INFO, 0xbadf_1100);
        let g = poll_non_replayable_mmu_fault(&mut ok).unwrap().unwrap();
        assert_eq!((g.fault_info, ok.get(MMU_FAULT_STATUS)), (0xbadf_1100, 0));

        // Unreadable snapshot cases: lone ADDR_LO sentinels with undefined bits 11:2 set,
        // PRI faults on upper halves, all-ones on inst_lo/fault_info, or paired PRI faults
        // with aligned addr_lo + fault_info. None may W1C-ack MMU_FAULT_STATUS.
        for (reg_a, val_a, reg_b) in [
            (MMU_FAULT_ADDR_LO, u32::MAX, None),
            (MMU_FAULT_ADDR_LO, 0xbadf_1100, None),
            (MMU_FAULT_ADDR_LO, 0xbad0_1004, None),
            (MMU_FAULT_INST_LO, u32::MAX, None),
            (MMU_FAULT_INST_LO, 0xbadf_1300, None),
            (MMU_FAULT_INST_HI, 0xbadf_1100, None),
            (MMU_FAULT_ADDR_HI, 0xbadf_1100, None),
            (MMU_FAULT_INFO, u32::MAX, None),
            (
                MMU_FAULT_ADDR_LO,
                0xbad0_1000,
                Some((MMU_FAULT_INFO, 0xbadf_1100)),
            ),
        ] {
            let mut g = FakeGpu::new();
            let status_in = MMU_FAULT_STATUS_VALID | 1;
            g.set(MMU_FAULT_STATUS, status_in);
            g.set(MMU_FAULT_ADDR_LO, 0x1000);
            g.set(MMU_FAULT_ADDR_HI, 0x1);
            g.set(MMU_FAULT_INST_LO, 0x2000);
            g.set(MMU_FAULT_INST_HI, 0x2);
            g.set(MMU_FAULT_INFO, 0x10);
            g.set(reg_a, val_a);
            if let Some((rb, vb)) = reg_b {
                g.set(rb, vb);
            }
            assert_eq!(poll_non_replayable_mmu_fault(&mut g), Err(NvStatus(0x65)));
            assert_eq!(g.get(MMU_FAULT_STATUS), status_in);
        }
    }

    #[test]
    fn top_half_retries_clear_on_readback_failure_and_rejects_pri_fault_intr() {
        struct TopHalfIo {
            intr_word: u32,
            en_reads: std::vec::Vec<Result<u32, NvStatus>>,
            en_idx: usize,
            clears: std::vec::Vec<u32>,
        }
        impl RegisterIo for TopHalfIo {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    PMC_INTR_0 => Ok(self.intr_word),
                    PMC_INTR_EN_0 => {
                        let res = self.en_reads.get(self.en_idx).copied().unwrap_or(Ok(0));
                        self.en_idx += 1;
                        res
                    }
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == PMC_INTR_EN_CLEAR_0 {
                    self.clears.push(value);
                }
                Ok(())
            }
        }

        let servicer = StormGuardedServicer::new(PMC_BIT_PFIFO | PMC_BIT_PGRAPH);

        // 1. PRI-fault word on initial `PMC_INTR_0` fails closed with `Err(NvStatus(0x40))`
        //    and performs zero mask writes.
        for &fault in &[0xbadf_0000u32, u32::MAX] {
            let mut io = TopHalfIo {
                intr_word: fault,
                en_reads: std::vec::Vec::new(),
                en_idx: 0,
                clears: std::vec::Vec::new(),
            };
            assert_eq!(servicer.top_half(&mut io), Err(NvStatus(0x40)));
            assert!(io.clears.is_empty());
        }

        // 2. Failed first `PMC_INTR_EN_0` readback retries clear once and wakes thread (`Ok(true)`).
        let mut io_err = TopHalfIo {
            intr_word: PMC_BIT_PGRAPH,
            en_reads: std::vec![Err(NvStatus(0x40)), Ok(0)],
            en_idx: 0,
            clears: std::vec::Vec::new(),
        };
        assert_eq!(servicer.top_half(&mut io_err), Ok(true));
        assert_eq!(io_err.clears, std::vec![PMC_BIT_PFIFO | PMC_BIT_PGRAPH; 2]);

        // 3. Persistent non-zero bit after second clear still retries and wakes thread.
        let mut io_persist = TopHalfIo {
            intr_word: PMC_BIT_PGRAPH,
            en_reads: std::vec![Ok(PMC_BIT_PGRAPH), Ok(PMC_BIT_PGRAPH)],
            en_idx: 0,
            clears: std::vec::Vec::new(),
        };
        assert_eq!(servicer.top_half(&mut io_persist), Ok(true));
        assert_eq!(
            io_persist.clears,
            std::vec![PMC_BIT_PFIFO | PMC_BIT_PGRAPH; 2]
        );

        // 4. PRI-fault word on `PMC_INTR_EN_0` readback retries clear once and wakes thread.
        for &fault in &[0xbadf_0000u32, u32::MAX] {
            let mut io_pri = TopHalfIo {
                intr_word: PMC_BIT_PGRAPH,
                en_reads: std::vec![Ok(fault), Ok(fault)],
                en_idx: 0,
                clears: std::vec::Vec::new(),
            };
            assert_eq!(servicer.top_half(&mut io_pri), Ok(true));
            assert_eq!(io_pri.clears, std::vec![PMC_BIT_PFIFO | PMC_BIT_PGRAPH; 2]);
        }
    }

    /// A warp error of a TPC is reported if `PMC_BOOT_0`, or else `PMC_BOOT_42`, names a chip of
    /// Maxwell, Pascal or Volta. `PMC_BOOT_42` has a revision in bits 19:8.
    #[test]
    fn the_chip_id_decides_if_an_sm_error_is_read() {
        for (boot0, boot42, known) in [
            (0x1170_00a2, 0, true),
            (0x1240_00a1, 0, true),
            (0x1300_00a1, 0, true),
            (0x1370_00a1, 0, true),
            (0x1400_00a1, 0, true),
            (0x0e40_00a2, 0, false),
            (0x1060_00a1, 0, false),
            (0x1500_00a1, 0, false),
            (0x1720_00a1, 0, false),
            (0x1940_00a1, 0, false),
            (0, 0, false),
            (0, 0x140a_1000, true),
            (0x1620_00a1, 0x140a_1000, true),
            (u32::MAX, 0x140a_1100, true),
            (u32::MAX, 0x150a_1000, false),
        ] {
            let mut gpu = FakeGpu::new();
            for (reg, word) in [
                (PMC_BOOT_0, boot0),
                (PMC_BOOT_42, boot42),
                (PGRAPH_EXCEPTION, PGRAPH_EX_GPC),
                (PGRAPH_EXCEPTION1, 1),
                (0x50_4508, 2),
                (0x50_4730, 0xe),
                (0x50_4648, 0xe),
            ] {
                gpu.set(reg, word);
            }
            let found = clear_pgraph_exceptions(&mut gpu, false).unwrap();
            let expected = if known { (0, 0xe) } else { (PMC_BOOT_42, 0) };
            assert_eq!(
                (found.unread, found.warp_esr),
                expected,
                "{boot0:x} {boot42:x}"
            );
        }
    }

    /// TPC 0 has a warp error, TPC 1 and TPC 2 an uncorrectable ECC error of the same or of another
    /// unit: the detail names TPC 1.
    #[test]
    fn the_first_ecc_error_has_the_place() {
        for (reg, word) in [(0x358, 0x8000), (0x36c, 0x0400)] {
            let mut gpu = FakeGpu::new();
            gpu.set(PGRAPH_EXCEPTION, PGRAPH_EX_GPC);
            gpu.set(PGRAPH_EXCEPTION1, 1);
            for tpc in 0..3 {
                gpu.set(0x50_4508 + tpc * 0x800, 2);
            }
            gpu.set(0x50_4730, 0xe);
            gpu.set(0x50_4800 + 0x358, 0x8000);
            gpu.set(0x50_5000 + reg, word);
            let found = clear_pgraph_exceptions(&mut gpu, false).unwrap();
            let place = found.gpc_detail >> 24;
            assert_eq!(
                (found.fatal_xid_code(), place, found.warp_esr),
                (Some(48), 1, 0xe)
            );
        }
    }

    type RecSink = std::vec::Vec<(u32, Option<u64>)>;
    impl FatalFaultSink for RecSink {
        fn can_accept(&mut self) -> bool {
            true
        }
        fn record(&mut self, s: PgraphExceptionSummary, x: u32) {
            self.push((x, s.faulting_inst_ptr()));
        }
    }
    type PriFault = Option<(u32, Result<u32, NvStatus>, u32)>;
    struct PriGpu(FakeGpu, PriFault, std::vec::Vec<u32>, u32);
    impl RegisterIo for PriGpu {
        fn read32(&mut self, o: u32) -> Result<u32, NvStatus> {
            if let Some((r, res, n)) = self.1.filter(|&(r, _, n)| r == o && n > 0) {
                self.1 = Some((r, res, n - 1));
                return res;
            }
            let pb = (self.0.get(PPBDMA_INTR_0_BASE) | self.0.get(PPBDMA_INTR_1_BASE)) != 0;
            let live = self.0.get(PFIFO_INTR_0)
                | (PFIFO_INTR_0_RUNLIST_EVENT * u32::from(self.0.get(PFIFO_INTR_RUNLIST) != 0))
                | (PFIFO_INTR_0_PBDMA_INTR * u32::from(pb));
            match o {
                PFIFO_INTR_0 => Ok(live),
                PMC_INTR_0 => Ok(PMC_BIT_PFIFO * u32::from(live != 0)),
                _ => self.0.read32(o),
            }
        }
        fn write32(&mut self, o: u32, v: u32) -> Result<(), NvStatus> {
            self.2.push(o);
            if o >= PPBDMA_INTR_0_BASE && (o - PPBDMA_INTR_0_BASE) % PPBDMA_STRIDE <= 0x40 {
                self.0.set(o, self.0.get(o) & !v);
                return Ok(());
            }
            self.0.write32(o, v)?;
            if o == PFIFO_INTR_0 && v == 1 && self.3 != 0 {
                self.0.set(PFIFO_INTR_0, self.0.get(PFIFO_INTR_0) | 0x100);
                self.0
                    .set(PFIFO_INTR_SCHED_ERROR, core::mem::take(&mut self.3));
            }
            Ok(())
        }
    }
    fn mk_pri(regs: &[(u32, u32)], fault: PriFault) -> PriGpu {
        let mut g = FakeGpu::new();
        g.set(PMC_BOOT_0, 0x1400_00a1);
        g.set(PFIFO_INTR_PBDMA_ID, 1);
        g.set(PFIFO_PBDMA_STATUS_BASE, 1 << 13);
        g.set(PCCSR_CHANNEL_INST_BASE, 0x8000_1234);
        g.set(PPBDMA_METHOD0_BASE, 0x1234_5678);
        g.regs.extend(regs.iter().copied());
        PriGpu(g, fault, std::vec::Vec::new(), 0)
    }
    fn run_pri(g: &mut PriGpu, mask: u32) -> Result<(ServiceOutcome, RecSink), NvStatus> {
        let (mut o, mut s) = (ServiceOutcome::default(), RecSink::new());
        StormGuardedServicer::new(mask).thread_service_into_with_sink(g, &mut o, &mut s)?;
        Ok((o, s))
    }
    fn check_pri(regs: &[(u32, u32)], fault: u32, pend: u32) -> ServiceOutcome {
        let (mut last, mask) = (ServiceOutcome::default(), PMC_BIT_PFIFO | PMC_BIT_PGRAPH);
        for bad in [0xbadf_130a, u32::MAX] {
            let mut gp = mk_pri(regs, Some((fault, Ok(bad), 8)));
            let (was, (mut o1, s1)) = (gp.0.get(pend), run_pri(&mut gp, mask).unwrap());
            assert!((o1.stuck_mask, o1.rearmed_mask) == (PMC_BIT_PFIFO, PMC_BIT_PGRAPH));
            (o1.stuck_mask, o1.rearmed_mask) = (0, 0);
            assert!(o1 == Default::default() && s1.is_empty());
            assert!(!gp.2.contains(&pend) && !gp.2.contains(&fault) && gp.0.get(pend) == was);
            assert_eq!(gp.0.get(PPBDMA_METHOD0_BASE), 0x1234_5678);
            let mut gt = mk_pri(regs, Some((fault, Ok(bad), 1)));
            let mut st = StormGuardedServicer::new(mask);
            last = st.thread_service(&mut gt).unwrap();
            assert!((last.stuck_mask, last.rearmed_mask) == (0, mask) && gt.0.get(pend) == 0);
            gt.0.set(PPBDMA_INTR_0_BASE, PPBDMA_INTR_0_DEVICE);
            let f = st.thread_service(&mut gt).unwrap();
            assert!(f.pbdma_intr0 == PPBDMA_INTR_0_DEVICE && f.fatal_xid == 0 && f.stuck_mask == 0);
        }
        last
    }

    /// "Multiple warp errors" next to the warp error 0x20 is no other error only where 0x20 is
    /// MMU_NACK. A GM107 and a GP107 keep the fatal bit.
    #[test]
    fn multiple_warp_errors_next_to_0x20_are_fatal_before_volta() {
        const MULTIPLE: u32 = SM_GLOBAL_ESR_MULTIPLE_WARP_ERRORS;
        for (boot0, warp, global, fatal) in [
            (0x1400_00a1, 0x50_4730, 0x50_4734, 0),
            (0x1370_00a1, 0x50_4648, 0x50_4650, MULTIPLE),
            (0x1170_00a2, 0x50_4648, 0x50_4650, MULTIPLE),
        ] {
            let mut g = FakeGpu::new();
            g.set(PMC_BOOT_0, boot0);
            g.set(PGRAPH_EXCEPTION, PGRAPH_EX_GPC);
            g.set(PGRAPH_EXCEPTION1, 1);
            g.set(FECS_CURRENT_CTX, 0x8000_0100);
            g.set(0x50_2c90, 1 << 16);
            for (reg, value) in [(0x50_4508, 2), (warp, MMU_NACK), (global, 4)] {
                g.set(reg, value);
            }
            let summary = clear_pgraph_exceptions(&mut g, false).unwrap();
            assert_eq!(
                (summary.warp_esr, summary.sm_global_esr_fatal),
                (MMU_NACK, fatal),
                "{boot0:x}"
            );
        }
    }

    #[test]
    fn pfifo_pri_fault_words_are_ignored_and_stay_pending() {
        let (i0, i1, d) = (PPBDMA_INTR_0_BASE, PPBDMA_INTR_1_BASE, PPBDMA_INTR_0_DEVICE);
        let (f0, sc, fe) = (PFIFO_INTR_0, PFIFO_INTR_SCHED_ERROR, FECS_CURRENT_CTX);
        let (rl, bf) = (PFIFO_INTR_RUNLIST, Ok(0xbadf_130a));
        let o = check_pri(&[(i0, d)], f0, i0);
        assert!((o.pfifo_serviced, o.pbdma_intr0, o.fatal_xid) == (PFIFO_INTR_0_PBDMA_INTR, d, 0));
        let p8 = [(i0, d), (i0 + 8 * PPBDMA_STRIDE, 0x20_0000)];
        assert_eq!(check_pri(&p8, PFIFO_INTR_PBDMA_ID, i0).pbdma_id_mask, 1);
        let o = check_pri(&[(rl, 5)], rl, rl);
        assert!(o.pfifo_serviced == PFIFO_INTR_0_RUNLIST_EVENT && o.fatal_xid == 0);
        assert_eq!(check_pri(&[(i0, d)], i0, i0).pbdma_intr0, d);
        let o = check_pri(&[(i1, 1)], i1, i1);
        assert_eq!((o.pbdma_intr1, o.fatal_xid), (1, XID_PBDMA_ERROR));
        for (r, v, flt, w) in [(i1, 1, i0, (0, 1, XID_PBDMA_ERROR)), (i0, d, i1, (d, 0, 0))] {
            let mut g = mk_pri(&[(r, v)], Some((flt, bf, 8)));
            let (o, _) = run_pri(&mut g, PMC_BIT_PFIFO).unwrap();
            assert!((o.pbdma_intr0, o.pbdma_intr1, o.fatal_xid) == w && g.0.get(r) == 0);
            assert_eq!(o.pfifo_serviced & PFIFO_INTR_0_PBDMA_INTR, 0);
            assert!(!g.2.contains(&flt) && g.0.get(PPBDMA_METHOD0_BASE) == 0x1234_5678);
        }
        let mut g = mk_pri(&[(i0, 0x20_0000), (i1, 1)], Some((i1, bf, 1)));
        let (o, sk) = run_pri(&mut g, PMC_BIT_PFIFO).unwrap();
        assert!((sk.len(), o.pbdma_intr0, o.pbdma_intr1, o.stuck_mask) == (1, 0x20_0000, 1, 0));
        let det: &[(u32, u32, u32, fn(&ServiceOutcome) -> u32)] = &[
            (1, PFIFO_INTR_BIND_ERROR, 3, |o| o.pfifo_bind_error),
            (0x1_0000, PFIFO_INTR_CHSW_ERROR, 2, |o| o.pfifo_chsw_error),
            (0x100_0000, PFIFO_INTR_LB_ERROR, 5, |o| o.pfifo_lb_error),
        ];
        for &(bit, reg, val, get) in det {
            let o = check_pri(&[(f0, bit), (reg, val)], reg, f0);
            assert_eq!((o.pfifo_serviced, get(&o), o.fatal_xid), (bit, val, 0));
        }
        let s = check_pri(&[(f0, 0x100), (sc, 0xa), (fe, 0xbadf_130a)], sc, f0);
        assert_eq!((s.pfifo_serviced, s.pfifo_sched_error), (0x100, 0xa));
        assert_eq!((s.fatal_xid, s.fatal_inst_ptr), (XID_FIFO_CTXSW_TIMEOUT, 0));
        let sf = [(f0, 0x100), (sc, 0xa), (fe, 0x8000_1234)];
        let (o, _) = run_pri(&mut mk_pri(&sf, Some((fe, bf, 1))), PMC_BIT_PFIFO).unwrap();
        assert!((o.fatal_xid, o.fatal_inst_ptr) == (XID_FIFO_CTXSW_TIMEOUT, 0x1234 << 12));
        for (n, ws, st, ra) in [(1, 5, 0, PMC_BIT_PFIFO), (8, 0, PMC_BIT_PFIFO, 0)] {
            let mut g = mk_pri(&[(f0, 1), (PFIFO_INTR_BIND_ERROR, 3)], Some((sc, bf, n)));
            g.3 = 5;
            let (o, _) = run_pri(&mut g, PMC_BIT_PFIFO).unwrap();
            assert_eq!((o.pfifo_bind_error, o.pfifo_sched_error), (3, ws));
            assert_eq!((o.stuck_mask, o.rearmed_mask), (st, ra));
        }
    }

    #[test]
    fn gm107_pascal_pbdma_stock_rea_xid32_xid80_hce_and_silent_clears() {
        struct RecordSink(std::vec::Vec<(u32, PgraphExceptionSummary)>);
        impl FatalFaultSink for RecordSink {
            fn can_accept(&mut self) -> bool {
                true
            }
            fn record(&mut self, summary: PgraphExceptionSummary, xid_code: u32) {
                self.0.push((xid_code, summary));
            }
        }
        struct W1cPbdmaGpu {
            regs: BTreeMap<u32, u32>,
            ops: std::vec::Vec<(char, u32, u32)>,
        }
        impl W1cPbdmaGpu {
            fn new() -> Self {
                Self {
                    regs: BTreeMap::new(),
                    ops: std::vec::Vec::new(),
                }
            }
            fn set(&mut self, reg: u32, val: u32) {
                self.regs.insert(reg, val);
            }
            fn get(&self, reg: u32) -> u32 {
                self.regs.get(&reg).copied().unwrap_or(0)
            }
        }
        impl RegisterIo for W1cPbdmaGpu {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                let v = self.get(offset);
                self.ops.push(('r', offset, v));
                Ok(v)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                self.ops.push(('w', offset, value));
                if offset == PPBDMA_INTR_0_BASE || offset == PPBDMA_INTR_1_BASE {
                    let cur = self.get(offset);
                    self.regs.insert(offset, cur & !value);
                } else {
                    self.regs.insert(offset, value);
                }
                Ok(())
            }
        }

        const GM107: u32 = 0x1170_00a2;
        const GP106: u32 = 0x1360_00a1;

        for boot0 in [GM107, GP106] {
            // 1. INTR_0 bit 19 (PBCRC) -> Xid 80 (not Xid 32).
            let mut gpu = W1cPbdmaGpu::new();
            gpu.set(PMC_BOOT_0, boot0);
            gpu.set(PPBDMA_INTR_0_BASE, PPBDMA_INTR_0_PBCRC);
            gpu.set(PFIFO_PBDMA_STATUS_INST_BASE, 0x8000_0123);
            let mut out = ServiceOutcome::default();
            let mut sink = RecordSink(std::vec::Vec::new());
            assert_eq!(
                service_pbdma_intr_with_sink(&mut gpu, 0, &mut out, &mut sink, true).unwrap(),
                PbdmaServiceStep::Serviced
            );
            assert_eq!(out.pbdma_fatal_xid, XID_PBDMA_PUSHBUFFER_CRC_MISMATCH);
            assert!(!out.pbdma_fatal_from_intr1);
            assert_eq!(sink.0.len(), 1);
            assert_eq!(sink.0[0].0, XID_PBDMA_PUSHBUFFER_CRC_MISMATCH);
            assert_eq!(gpu.get(PPBDMA_INTR_0_BASE), 0);

            // 2. INTR_0 & 0x4e67_e000 takes precedence over bit 19 and INTR_1 -> single Xid 32.
            let mut gpu2 = W1cPbdmaGpu::new();
            gpu2.set(PMC_BOOT_0, boot0);
            gpu2.set(PPBDMA_INTR_0_BASE, 0x0000_2000 | PPBDMA_INTR_0_PBCRC);
            gpu2.set(PPBDMA_INTR_1_BASE, 0x1f);
            gpu2.set(PFIFO_PBDMA_STATUS_INST_BASE, 0x8000_0124);
            let mut out2 = ServiceOutcome::default();
            let mut sink2 = RecordSink(std::vec::Vec::new());
            assert_eq!(
                service_pbdma_intr_with_sink(&mut gpu2, 0, &mut out2, &mut sink2, true).unwrap(),
                PbdmaServiceStep::Serviced
            );
            assert_eq!(out2.pbdma_fatal_xid, XID_PBDMA_ERROR);
            assert!(!out2.pbdma_fatal_from_intr1);
            assert_eq!(sink2.0.len(), 1);
            assert_eq!(sink2.0[0].0, XID_PBDMA_ERROR);

            // 3. INTR_1 & 0x1f -> Xid 32 with HCE_DBG0/1 captured BEFORE W1C clear.
            let mut gpu3 = W1cPbdmaGpu::new();
            gpu3.set(PMC_BOOT_0, boot0);
            gpu3.set(PPBDMA_INTR_1_BASE, 0x0000_0004);
            gpu3.set(PPBDMA_HCE_DBG0_BASE, 0xdead_beef);
            gpu3.set(PPBDMA_HCE_DBG1_BASE, 0xcafe_babe);
            gpu3.set(PFIFO_PBDMA_STATUS_INST_BASE, 0x8000_0125);
            let mut out3 = ServiceOutcome::default();
            let mut sink3 = RecordSink(std::vec::Vec::new());
            assert_eq!(
                service_pbdma_intr_with_sink(&mut gpu3, 0, &mut out3, &mut sink3, true).unwrap(),
                PbdmaServiceStep::Serviced
            );
            assert_eq!(out3.pbdma_fatal_xid, XID_PBDMA_ERROR);
            assert!(out3.pbdma_fatal_from_intr1);
            assert_eq!(
                (out3.pbdma_hce_dbg0, out3.pbdma_hce_dbg1),
                (0xdead_beef, 0xcafe_babe)
            );
            assert_eq!(sink3.0.len(), 1);
            assert_eq!(
                (sink3.0[0].1.pbdma_hce_dbg0, sink3.0[0].1.pbdma_hce_dbg1),
                (0xdead_beef, 0xcafe_babe)
            );
            assert_eq!(gpu3.get(PPBDMA_INTR_1_BASE), 0);
            let hce0_pos = gpu3
                .ops
                .iter()
                .position(|&(op, r, _)| op == 'r' && r == PPBDMA_HCE_DBG0_BASE)
                .unwrap();
            let hce1_pos = gpu3
                .ops
                .iter()
                .position(|&(op, r, _)| op == 'r' && r == PPBDMA_HCE_DBG1_BASE)
                .unwrap();
            let w1c_pos = gpu3
                .ops
                .iter()
                .position(|&(op, r, _)| op == 'w' && r == PPBDMA_INTR_1_BASE)
                .unwrap();
            assert!(hce0_pos < w1c_pos && hce1_pos < w1c_pos);

            // 4. Unlogged INTR_0 (e.g. bit 3 / bit 20) & INTR_1 (bits >= 5) clear silently with 0 Xids.
            let mut gpu4 = W1cPbdmaGpu::new();
            gpu4.set(PMC_BOOT_0, boot0);
            gpu4.set(PPBDMA_INTR_0_BASE, 0x0010_0008);
            gpu4.set(PPBDMA_INTR_1_BASE, 0x0000_00e0);
            let mut out4 = ServiceOutcome::default();
            let mut sink4 = RecordSink(std::vec::Vec::new());
            assert_eq!(
                service_pbdma_intr_with_sink(&mut gpu4, 0, &mut out4, &mut sink4, true).unwrap(),
                PbdmaServiceStep::Serviced
            );
            assert_eq!(out4.pbdma_fatal_xid, 0);
            assert_eq!(out4.fatal_xid, 0);
            assert!(sink4.0.is_empty());
            assert_eq!(gpu4.get(PPBDMA_INTR_0_BASE), 0);
            assert_eq!(gpu4.get(PPBDMA_INTR_1_BASE), 0);
        }
    }

    #[test]
    fn select_pbdma_device_clear_mask_and_pgraph_pri_fault_and_fifo_restore() {
        // PRI fault in any METHOD slot refuses clearing.
        assert_eq!(
            select_pbdma_device_clear_mask(&[0x8000_0000, 0xbadf_1100, 0, 0], &[0; 4]),
            None
        );
        // Valid SET_OBJECT in slot 0 and SW subchannel 6 in slot 2 select slots 0 and 2.
        let m0 = PPBDMA_METHOD0_VALID; // method 0 = SET_OBJECT
        let m2 = PPBDMA_METHOD0_VALID | (6 << 16) | 0x0100; // subch > 4
        assert_eq!(
            select_pbdma_device_clear_mask(&[m0, 0, m2, 0], &[0; 4]),
            Some(0b0101)
        );
        // Already-cleared slot 0 (NOP + data=0) stops cleanly with mask 0.
        assert_eq!(
            select_pbdma_device_clear_mask(&[PPBDMA_METHOD_NOP, m2, 0, 0], &[0; 4]),
            Some(0)
        );

        // Cold GR-off PRI fault word on PGRAPH_INTR returns Err(0x40) tagged PMC_BIT_PGRAPH
        // without corrupting pgraph_serviced or acknowledging PGRAPH_INTR.
        let mut cold = FakeGpu::new();
        cold.set(PMC_INTR_EN_0, 0);
        cold.set(PGRAPH_INTR, 0xbadf_1200);
        let mut srv = StormGuardedServicer::new(PMC_BIT_PGRAPH);
        let mut out = ServiceOutcome::default();
        assert_eq!(
            srv.thread_service_masked_into_with_sink(&mut cold, &mut out, &mut ()),
            Err(NvStatus(0x40))
        );
        assert_eq!(out.error_source_mask, PMC_BIT_PGRAPH);
        assert_eq!(out.pgraph_serviced, 0);

        // Pending pgraph_fifo_restore_pending is retried even when PGRAPH_INTR already reads 0.
        let mut fifo_gpu = FakeGpu::new();
        fifo_gpu.set(PGRAPH_INTR, 0);
        fifo_gpu.set(PGRAPH_FIFO, 0);
        let mut srv2 = StormGuardedServicer::new(PMC_BIT_PGRAPH);
        srv2.pgraph_fifo_restore_pending = true;
        let mut out2 = ServiceOutcome::default();
        srv2.thread_service_masked_into_with_sink(&mut fifo_gpu, &mut out2, &mut ())
            .unwrap();
        assert!(!srv2.pgraph_fifo_restore_pending);
        assert_eq!(fifo_gpu.get(PGRAPH_FIFO), 1);

        // Unreadable PMC_BOOT_0 with METHOD/SEMAPHORE pending leaves those bits unacked and
        // returns UnreadableBank rather than reporting Serviced.
        let mut boot_fault = FakeGpu::new();
        boot_fault.set(PMC_BOOT_0, 0xbadf_1100);
        boot_fault.set(PPBDMA_INTR_0_BASE, PPBDMA_INTR_0_METHOD_OR_SEMAPHORE);
        boot_fault.set(PPBDMA_INTR_1_BASE, 0);
        let mut out3 = ServiceOutcome::default();
        assert_eq!(
            service_pbdma_intr_with_sink(&mut boot_fault, 0, &mut out3, &mut (), true).unwrap(),
            PbdmaServiceStep::UnreadableBank
        );
        assert_eq!(
            boot_fault.get(PPBDMA_INTR_0_BASE),
            PPBDMA_INTR_0_METHOD_OR_SEMAPHORE
        );
    }

    #[test]
    fn racing_pgraph_exceptions_exhausting_recheck_budget_do_not_quarantine() {
        struct RacingExGpu {
            phase: u32,
            gr_intr: u32,
            pmc_reads: u32,
            pmc_intr_en: u32,
        }
        impl RegisterIo for RacingExGpu {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                Ok(match offset {
                    PMC_INTR_EN_0 => self.pmc_intr_en,
                    PMC_INTR_0 => {
                        self.pmc_reads += 1;
                        if self.pmc_reads == 1 {
                            // First recheck after 63 drained exceptions: 2 fresh exceptions arrive.
                            self.gr_intr = PGRAPH_INTR_EXCEPTION;
                            self.phase = 65;
                            PMC_BIT_PGRAPH
                        } else if self.gr_intr != 0 {
                            PMC_BIT_PGRAPH
                        } else {
                            0
                        }
                    }
                    PGRAPH_INTR => self.gr_intr,
                    PGRAPH_EXCEPTION => {
                        if self.gr_intr != 0 {
                            0x1
                        } else {
                            0
                        }
                    }
                    PGRAPH_FIFO => 1,
                    _ => 0,
                })
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    PMC_INTR_EN_CLEAR_0 => self.pmc_intr_en &= !value,
                    PMC_INTR_EN_SET_0 => self.pmc_intr_en |= value,
                    PGRAPH_INTR if (value & PGRAPH_INTR_EXCEPTION) != 0 => {
                        if self.phase < 62 {
                            self.phase += 1;
                            self.gr_intr = PGRAPH_INTR_EXCEPTION;
                        } else if self.phase == 62 {
                            // 63rd exception cleared -> read 0 on first drain with budget=1 left.
                            self.phase = 63;
                            self.gr_intr = 0;
                        } else if self.phase == 65 {
                            // 64th exception cleared on recheck -> 2nd racing exception remains.
                            self.phase = 66;
                            self.gr_intr = PGRAPH_INTR_EXCEPTION;
                        } else {
                            self.gr_intr = 0;
                        }
                    }
                    _ => {}
                }
                Ok(())
            }
        }
        let mut gpu = RacingExGpu {
            phase: 0,
            gr_intr: PGRAPH_INTR_EXCEPTION,
            pmc_reads: 0,
            pmc_intr_en: PMC_BIT_PGRAPH,
        };
        let mut svc = StormGuardedServicer::new(PMC_BIT_PGRAPH);
        let out = svc.thread_service(&mut gpu).unwrap();
        assert_eq!(out.stuck_mask, 0);
        assert_eq!(out.rearmed_mask, PMC_BIT_PGRAPH);
    }

    #[test]
    fn production_irq_service_claims_and_services_non_replayable_mmu_fault() {
        struct NonReplayableFaultGpu {
            regs: BTreeMap<u32, u32>,
            reads: std::vec::Vec<u32>,
            pmc_en: u32,
        }
        impl NonReplayableFaultGpu {
            fn get(&self, reg: u32) -> u32 {
                self.regs.get(&reg).copied().unwrap_or(0)
            }
        }
        impl RegisterIo for NonReplayableFaultGpu {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                self.reads.push(offset);
                match offset {
                    PMC_INTR_0 => {
                        let mut pmc = 0u32;
                        if self.get(PFIFO_INTR_0) != 0 {
                            pmc |= PMC_BIT_PFIFO;
                        }
                        if self.get(PGRAPH_INTR) != 0 {
                            pmc |= PMC_BIT_PGRAPH;
                        }
                        if (self.get(PFB_NISO_INTR) & GV100_HUB_NON_REPLAYABLE_INTR_MASK) != 0 {
                            pmc |= PMC_BIT_HUB;
                        }
                        Ok(pmc)
                    }
                    PMC_INTR_EN_0 => Ok(self.pmc_en),
                    _ => Ok(self.get(offset)),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    PFIFO_INTR_0 | PFIFO_INTR_RUNLIST | PGRAPH_INTR | PFB_NISO_INTR => {
                        let cur = self.get(offset);
                        self.regs.insert(offset, cur & !value);
                    }
                    MMU_FAULT_STATUS => {
                        let cur = self.get(offset);
                        self.regs
                            .insert(offset, cur & !(value & MMU_FAULT_STATUS_VALID));
                    }
                    PMC_INTR_EN_SET_0 => self.pmc_en |= value,
                    PMC_INTR_EN_CLEAR_0 => self.pmc_en &= !value,
                    _ => {
                        self.regs.insert(offset, value);
                    }
                }
                Ok(())
            }
        }

        struct RecordingSink {
            mmu_faults: std::vec::Vec<(NonReplayableMmuFault, u32)>,
        }
        impl FatalFaultSink for RecordingSink {
            fn can_accept(&mut self) -> bool {
                true
            }
            fn record(&mut self, _summary: PgraphExceptionSummary, _xid_code: u32) {}
            fn record_mmu_fault(&mut self, fault: NonReplayableMmuFault, xid_code: u32) {
                self.mmu_faults.push((fault, xid_code));
            }
        }

        let mut gpu = NonReplayableFaultGpu {
            regs: BTreeMap::new(),
            reads: std::vec::Vec::new(),
            pmc_en: 0,
        };
        gpu.regs
            .insert(PFB_NISO_INTR, PFB_NISO_INTR_MMU_NONREPLAYABLE_FAULT_NOTIFY);
        gpu.regs
            .insert(MMU_FAULT_STATUS, MMU_FAULT_STATUS_VALID | 0x2);
        gpu.regs.insert(MMU_FAULT_ADDR_LO, 0x1234_5001);
        gpu.regs.insert(MMU_FAULT_ADDR_HI, 0x0000_007f);
        gpu.regs.insert(MMU_FAULT_INST_LO, 0xabcd_0000);
        gpu.regs.insert(MMU_FAULT_INST_HI, 0x0000_0003);
        gpu.regs.insert(MMU_FAULT_INFO, 0xdead_beef);

        // Exact active mask installed by LiveIrqContext / arm_pgraph_irq on GV100.
        let mut svc = StormGuardedServicer::new(GV100_LIVE_IRQ_MASK);
        assert!(
            svc.top_half(&mut gpu).unwrap(),
            "a latched non-replayable HUB MMU fault must wake the threaded handler"
        );
        let mut outcome = ServiceOutcome::default();
        let mut sink = RecordingSink {
            mmu_faults: std::vec::Vec::new(),
        };
        svc.thread_service_into_with_sink(&mut gpu, &mut outcome, &mut sink)
            .expect("service pass completes");
        assert_eq!(
            outcome.stuck_mask, 0,
            "the HUB MMU interrupt must not be quarantined"
        );
        assert_eq!(outcome.rearmed_mask, GV100_LIVE_IRQ_MASK);
        assert_eq!(outcome.fatal_xid, XID_MMU_FAULT);
        assert_eq!(outcome.fatal_inst_ptr, 0x0000_0003_abcd_0000);
        assert!(outcome.should_note_irq_serviced(true));
        assert!(
            gpu.reads.contains(&MMU_FAULT_STATUS)
                && gpu.reads.contains(&MMU_FAULT_ADDR_LO)
                && gpu.reads.contains(&MMU_FAULT_ADDR_HI)
                && gpu.reads.contains(&MMU_FAULT_INST_LO)
                && gpu.reads.contains(&MMU_FAULT_INST_HI),
            "the fault snapshot must be read before recovery"
        );
        assert_eq!(
            gpu.get(MMU_FAULT_STATUS) & MMU_FAULT_STATUS_VALID,
            0,
            "MMU_FAULT_STATUS.VALID must be cleared after the fault is accepted"
        );
        assert_eq!(
            gpu.get(MMU_FAULT_INST_LO) & !0xfff,
            0xabcd_0000,
            "the faulting instance pointer must survive for channel identification"
        );
        assert_eq!(sink.mmu_faults.len(), 1);
        assert_eq!(sink.mmu_faults[0].1, XID_MMU_FAULT);
        assert_eq!(sink.mmu_faults[0].0.fault_va, 0x0000_007f_1234_5000);
        assert_eq!(sink.mmu_faults[0].0.inst_ptr, 0x0000_0003_abcd_0000);
        assert_eq!(sink.mmu_faults[0].0.fault_info, 0xdead_beef);
    }

    #[test]
    fn non_replayable_mmu_other_notify_backpressure_multi_drain_and_bus_error() {
        struct QueuedPriFaultGpu {
            queue: std::collections::VecDeque<NonReplayableMmuFault>,
            extra_niso_bits: u32,
            pmc_en: u32,
            bus_err_inst_lo: bool,
        }
        impl QueuedPriFaultGpu {
            fn current(&self) -> Option<&NonReplayableMmuFault> {
                self.queue.front()
            }
        }
        impl RegisterIo for QueuedPriFaultGpu {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    PMC_INTR_0 => {
                        // On real GV100 HW with buffer 0 disabled, OTHER_FAULT_NOTIFY (bit 31)
                        // is level-triggered on MMU_FAULT_STATUS.VALID; masked replayable bit 27
                        // does NOT assert PMC_BIT_HUB.
                        Ok(if self.current().is_some() {
                            PMC_BIT_HUB
                        } else {
                            0
                        })
                    }
                    PMC_INTR_EN_0 => Ok(self.pmc_en),
                    PFB_NISO_INTR => {
                        let mut bits = self.extra_niso_bits;
                        if self.current().is_some() {
                            bits |= PFB_NISO_INTR_MMU_OTHER_FAULT_NOTIFY;
                        }
                        Ok(bits)
                    }
                    MMU_FAULT_STATUS => Ok(self
                        .current()
                        .map_or(0, |f| f.fault_status | MMU_FAULT_STATUS_VALID)),
                    MMU_FAULT_ADDR_LO => Ok(self.current().map_or(0, |f| f.fault_va as u32)),
                    MMU_FAULT_ADDR_HI => {
                        Ok(self.current().map_or(0, |f| (f.fault_va >> 32) as u32))
                    }
                    MMU_FAULT_INST_LO => {
                        if self.bus_err_inst_lo {
                            Ok(u32::MAX)
                        } else {
                            Ok(self.current().map_or(0, |f| f.inst_ptr as u32))
                        }
                    }
                    MMU_FAULT_INST_HI => {
                        Ok(self.current().map_or(0, |f| (f.inst_ptr >> 32) as u32))
                    }
                    MMU_FAULT_INFO => Ok(self.current().map_or(0, |f| f.fault_info)),
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    MMU_FAULT_STATUS if (value & MMU_FAULT_STATUS_VALID) != 0 => {
                        self.queue.pop_front();
                    }
                    PMC_INTR_EN_SET_0 => self.pmc_en |= value,
                    PMC_INTR_EN_CLEAR_0 => self.pmc_en &= !value,
                    _ => {}
                }
                Ok(())
            }
        }

        struct CappedSink {
            cap: usize,
            faults: std::vec::Vec<(NonReplayableMmuFault, u32)>,
        }
        impl FatalFaultSink for CappedSink {
            fn can_accept(&mut self) -> bool {
                self.faults.len() < self.cap
            }
            fn record(&mut self, _summary: PgraphExceptionSummary, _xid_code: u32) {}
            fn record_mmu_fault(&mut self, fault: NonReplayableMmuFault, xid_code: u32) {
                self.faults.push((fault, xid_code));
            }
        }

        let f1 = NonReplayableMmuFault {
            fault_va: 0x0000_7f00_1000_0000,
            inst_ptr: 0x0000_0007_fc10_0000,
            fault_info: 0x1111_0001,
            fault_status: MMU_FAULT_STATUS_VALID,
        };
        let f2 = NonReplayableMmuFault {
            fault_va: 0x0000_7f00_2000_0000,
            inst_ptr: 0, // unattributable PRI fault
            fault_info: 0x2222_0002,
            fault_status: MMU_FAULT_STATUS_VALID,
        };

        // 1. Masked replayable bit 27 alone in PFB_NISO_INTR is ignored cleanly.
        let mut idle_gpu = QueuedPriFaultGpu {
            queue: std::collections::VecDeque::new(),
            extra_niso_bits: 1 << 27,
            pmc_en: 0,
            bus_err_inst_lo: false,
        };
        let mut svc = StormGuardedServicer::new(GV100_LIVE_IRQ_MASK);
        let mut sink = CappedSink {
            cap: 1,
            faults: std::vec::Vec::new(),
        };
        let mut out0 = ServiceOutcome::default();
        svc.thread_service_into_with_sink(&mut idle_gpu, &mut out0, &mut sink)
            .unwrap();
        assert_eq!(out0.hub_intr_serviced, 0);
        assert!(out0.non_replayable_mmu_fault.is_none());
        assert_eq!(out0.stuck_mask, 0);

        // 2. Two latched faults with sink capacity 1: first drains, second stays latched and
        //    temporarily masks ONLY PMC_BIT_HUB (without quarantining it in stuck_mask) while
        //    keeping PFIFO and PGRAPH armed; once capacity reopens, `resume_hub_after_capacity`
        //    re-enables HUB and the next pass drains the second fault cleanly.
        let mut gpu = QueuedPriFaultGpu {
            queue: std::collections::VecDeque::from([f1, f2]),
            extra_niso_bits: 1 << 27,
            pmc_en: 0,
            bus_err_inst_lo: false,
        };
        let mut out1 = ServiceOutcome::default();
        svc.thread_service_into_with_sink(&mut gpu, &mut out1, &mut sink)
            .unwrap();
        assert_eq!(out1.stuck_mask, 0);
        assert!(out1.hub_paused_for_capacity);
        assert!(svc.hub_paused_for_capacity);
        assert_eq!(out1.rearmed_mask, PMC_BIT_PFIFO | PMC_BIT_PGRAPH);
        assert_eq!(sink.faults, std::vec![(f1, XID_MMU_FAULT)]);
        assert_eq!(gpu.queue.len(), 1);

        sink.cap = 2;
        assert!(svc.resume_hub_after_capacity(&mut gpu).unwrap());
        assert!(!svc.hub_paused_for_capacity);
        assert_eq!(svc.active_mask, GV100_LIVE_IRQ_MASK);
        let mut out2 = ServiceOutcome::default();
        svc.thread_service_into_with_sink(&mut gpu, &mut out2, &mut sink)
            .unwrap();
        assert_eq!(out2.stuck_mask, 0);
        assert!(!out2.hub_paused_for_capacity);
        assert_eq!(out2.rearmed_mask, GV100_LIVE_IRQ_MASK);
        assert_eq!(
            sink.faults,
            std::vec![(f1, XID_MMU_FAULT), (f2, XID_MMU_FAULT)]
        );
        assert!(gpu.queue.is_empty());

        // 2a. If XVE_EOI fails right after HUB enters capacity pause (disabling NISO in HW),
        //     a retry using the carried-over paused servicer preserves `hub_paused_for_capacity`
        //     even if sink capacity reopens before the retry, so HUB is never reported active
        //     while NISO notifications stay disabled in hardware.
        struct FailOnceEoiGpu {
            inner: QueuedPriFaultGpu,
            fail_eoi: bool,
            niso_en: u32,
        }
        impl RegisterIo for FailOnceEoiGpu {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    PFB_NISO_INTR_EN_CLEAR => {
                        self.niso_en &= !value;
                        Ok(())
                    }
                    PFB_NISO_INTR_EN_SET => {
                        self.niso_en |= value;
                        Ok(())
                    }
                    XVE_EOI if self.fail_eoi => {
                        self.fail_eoi = false;
                        Err(NvStatus(0x28))
                    }
                    _ => self.inner.write32(offset, value),
                }
            }
        }
        let mut retry_gpu = FailOnceEoiGpu {
            inner: QueuedPriFaultGpu {
                queue: std::collections::VecDeque::from([f2]),
                extra_niso_bits: 0,
                pmc_en: 0,
                bus_err_inst_lo: false,
            },
            fail_eoi: true,
            niso_en: GV100_HUB_NON_REPLAYABLE_INTR_MASK,
        };
        let mut retry_svc = StormGuardedServicer::new(GV100_LIVE_IRQ_MASK);
        let mut retry_sink = CappedSink {
            cap: 0,
            faults: std::vec::Vec::new(),
        };
        let mut retry_out = ServiceOutcome::default();
        assert!(retry_svc
            .thread_service_into_with_sink(&mut retry_gpu, &mut retry_out, &mut retry_sink)
            .is_err());
        assert!(retry_svc.hub_paused_for_capacity);
        assert_eq!(retry_gpu.niso_en, 0);
        // Even if capacity reopens before the retry, retrying with the carried-over paused
        // servicer commits a recoverable pause rather than an active servicer with NISO=0.
        retry_sink.cap = 1;
        retry_svc
            .thread_service_into_with_sink(&mut retry_gpu, &mut retry_out, &mut retry_sink)
            .unwrap();
        assert!(retry_svc.hub_paused_for_capacity);
        assert!(retry_out.hub_paused_for_capacity);
        assert_eq!(retry_out.rearmed_mask, PMC_BIT_PFIFO | PMC_BIT_PGRAPH);
        assert_eq!(retry_gpu.inner.queue.len(), 1);
        assert!(retry_svc.resume_hub_after_capacity(&mut retry_gpu).unwrap());
        assert_eq!(retry_gpu.niso_en, GV100_HUB_NON_REPLAYABLE_INTR_MASK);
        retry_svc
            .thread_service_into_with_sink(&mut retry_gpu, &mut retry_out, &mut retry_sink)
            .unwrap();
        assert!(!retry_svc.hub_paused_for_capacity);
        assert_eq!(retry_sink.faults, std::vec![(f2, XID_MMU_FAULT)]);
        assert!(retry_gpu.inner.queue.is_empty());

        // 2b. All-ones PFB_NISO_INTR read (`Ok(u32::MAX)`) is treated consistently with a HUB
        //     read failure: quarantines ONLY PMC_BIT_HUB while PFIFO and PGRAPH stay armed.
        struct AllOnesNisoGpu {
            pmc_en: u32,
        }
        impl RegisterIo for AllOnesNisoGpu {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    PFB_NISO_INTR => Ok(u32::MAX),
                    PMC_INTR_0 => Ok(PMC_BIT_HUB),
                    PMC_INTR_EN_0 => Ok(self.pmc_en),
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    PMC_INTR_EN_SET_0 => self.pmc_en |= value,
                    PMC_INTR_EN_CLEAR_0 => self.pmc_en &= !value,
                    _ => {}
                }
                Ok(())
            }
        }
        let mut ones_gpu = AllOnesNisoGpu { pmc_en: 0 };
        let mut ones_svc = StormGuardedServicer::new(GV100_LIVE_IRQ_MASK);
        let mut ones_out = ServiceOutcome::default();
        ones_svc
            .thread_service_into_with_sink(&mut ones_gpu, &mut ones_out, &mut sink)
            .expect("all-ones PFB_NISO_INTR must be contained to PMC_BIT_HUB");
        assert_eq!(ones_out.stuck_mask, PMC_BIT_HUB);
        assert_eq!(ones_out.rearmed_mask, PMC_BIT_PFIFO | PMC_BIT_PGRAPH);
        assert!(!ones_svc.hub_paused_for_capacity);

        // 3. Bus-error snapshot (inst_lo == u32::MAX) quarantines ONLY PMC_BIT_HUB without
        //    clearing VALID or disarming PFIFO/PGRAPH.
        let mut err_gpu = QueuedPriFaultGpu {
            queue: std::collections::VecDeque::from([f1]),
            extra_niso_bits: 0,
            pmc_en: 0,
            bus_err_inst_lo: true,
        };
        let mut out3 = ServiceOutcome::default();
        svc.thread_service_into_with_sink(&mut err_gpu, &mut out3, &mut sink)
            .expect("HUB read failure is contained to PMC_BIT_HUB");
        assert_eq!(out3.stuck_mask, PMC_BIT_HUB);
        assert_eq!(out3.rearmed_mask, PMC_BIT_PFIFO | PMC_BIT_PGRAPH);
        assert_eq!(err_gpu.queue.len(), 1);

        // 4. Nine distinct faults: 8 drain in pass 1, HUB is deferred (not quarantined), and
        //    the 9th fault drains cleanly in pass 2.
        let mut nine_faults = std::collections::VecDeque::new();
        for i in 0..9u64 {
            nine_faults.push_back(NonReplayableMmuFault {
                fault_va: 0x0000_7f01_0000_0000 + (i << 16),
                inst_ptr: 0x0000_0007_fc10_0000,
                fault_info: 0x3300_0000 | (i as u32),
                fault_status: MMU_FAULT_STATUS_VALID,
            });
        }
        let mut burst_gpu = QueuedPriFaultGpu {
            queue: nine_faults,
            extra_niso_bits: 0,
            pmc_en: 0,
            bus_err_inst_lo: false,
        };
        let mut burst_svc = StormGuardedServicer::new(GV100_LIVE_IRQ_MASK);
        let mut burst_sink = CappedSink {
            cap: 16,
            faults: std::vec::Vec::new(),
        };
        let mut out4 = ServiceOutcome::default();
        burst_svc
            .thread_service_into_with_sink(&mut burst_gpu, &mut out4, &mut burst_sink)
            .unwrap();
        assert_eq!(out4.stuck_mask, 0);
        assert_eq!(out4.rearmed_mask, GV100_LIVE_IRQ_MASK);
        assert_eq!(burst_sink.faults.len(), 8);
        assert_eq!(burst_gpu.queue.len(), 1);

        let mut out5 = ServiceOutcome::default();
        burst_svc
            .thread_service_into_with_sink(&mut burst_gpu, &mut out5, &mut burst_sink)
            .unwrap();
        assert_eq!(out5.stuck_mask, 0);
        assert_eq!(out5.rearmed_mask, GV100_LIVE_IRQ_MASK);
        assert_eq!(burst_sink.faults.len(), 9);
        assert!(burst_gpu.queue.is_empty());

        // 5. A fault arriving after the initial PFB_NISO_INTR read returned 0 must NOT
        //    quarantine PMC_BIT_HUB; a stuck identical latch that ignores W1C MUST quarantine it.
        struct LateArrivalAndStuckGpu {
            mode_late_arrival: bool,
            niso_reads: u32,
            fault: NonReplayableMmuFault,
            pmc_en: u32,
        }
        impl RegisterIo for LateArrivalAndStuckGpu {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    PFB_NISO_INTR => {
                        self.niso_reads += 1;
                        if self.mode_late_arrival && self.niso_reads == 1 {
                            Ok(0)
                        } else {
                            Ok(PFB_NISO_INTR_MMU_OTHER_FAULT_NOTIFY)
                        }
                    }
                    PMC_INTR_0 => Ok(PMC_BIT_HUB),
                    PMC_INTR_EN_0 => Ok(self.pmc_en),
                    MMU_FAULT_STATUS => Ok(self.fault.fault_status | MMU_FAULT_STATUS_VALID),
                    MMU_FAULT_ADDR_LO => Ok(self.fault.fault_va as u32),
                    MMU_FAULT_ADDR_HI => Ok((self.fault.fault_va >> 32) as u32),
                    MMU_FAULT_INST_LO => Ok(self.fault.inst_ptr as u32),
                    MMU_FAULT_INST_HI => Ok((self.fault.inst_ptr >> 32) as u32),
                    MMU_FAULT_INFO => Ok(self.fault.fault_info),
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    PMC_INTR_EN_SET_0 => self.pmc_en |= value,
                    PMC_INTR_EN_CLEAR_0 => self.pmc_en &= !value,
                    _ => {}
                }
                Ok(())
            }
        }
        let mut late_gpu = LateArrivalAndStuckGpu {
            mode_late_arrival: true,
            niso_reads: 0,
            fault: f1,
            pmc_en: 0,
        };
        let mut late_svc = StormGuardedServicer::new(GV100_LIVE_IRQ_MASK);
        let mut late_out = ServiceOutcome::default();
        late_svc
            .thread_service_into_with_sink(&mut late_gpu, &mut late_out, &mut burst_sink)
            .unwrap();
        assert_eq!(late_out.stuck_mask, 0);
        assert_eq!(late_out.rearmed_mask, GV100_LIVE_IRQ_MASK);

        let mut stuck_gpu = LateArrivalAndStuckGpu {
            mode_late_arrival: false,
            niso_reads: 0,
            fault: f1,
            pmc_en: 0,
        };
        let mut stuck_svc = StormGuardedServicer::new(GV100_LIVE_IRQ_MASK);
        let mut stuck_out = ServiceOutcome::default();
        stuck_svc
            .thread_service_into_with_sink(&mut stuck_gpu, &mut stuck_out, &mut burst_sink)
            .unwrap();
        assert_eq!(stuck_out.stuck_mask, PMC_BIT_HUB);
        assert_eq!(stuck_out.rearmed_mask, PMC_BIT_PFIFO | PMC_BIT_PGRAPH);
    }

    #[test]
    fn failed_pmc_reread_keeps_fresh_hub_fault_armed() {
        struct LateHubGpu {
            gpu: FakeGpu,
            first_niso_read: bool,
            pmc_reads: u32,
            reread: Result<u32, NvStatus>,
        }
        impl RegisterIo for LateHubGpu {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                let latched = self.gpu.get(MMU_FAULT_STATUS) & MMU_FAULT_STATUS_VALID != 0;
                match offset {
                    PFB_NISO_INTR if self.first_niso_read => {
                        self.first_niso_read = false;
                        self.gpu.set(MMU_FAULT_STATUS, MMU_FAULT_STATUS_VALID);
                        Ok(0)
                    }
                    PFB_NISO_INTR if latched => Ok(PFB_NISO_INTR_MMU_OTHER_FAULT_NOTIFY),
                    PMC_INTR_0 => {
                        self.pmc_reads += 1;
                        match self.pmc_reads {
                            2 => self.reread,
                            _ if latched => Ok(PMC_BIT_HUB),
                            _ => Ok(0),
                        }
                    }
                    _ => self.gpu.read32(offset),
                }
            }

            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                self.gpu.write32(offset, value)
            }
        }

        for reread in [Err(NvStatus(0x40)), Ok(0xbad0_0000)] {
            for unreadable_latch in [false, true] {
                let mut io = LateHubGpu {
                    gpu: FakeGpu::new(),
                    first_niso_read: true,
                    pmc_reads: 0,
                    reread,
                };
                io.gpu.set(MMU_FAULT_ADDR_LO, 0x1234_5000);
                io.gpu.set(
                    MMU_FAULT_INST_LO,
                    if unreadable_latch { u32::MAX } else { 0x8000 },
                );
                let mut svc = StormGuardedServicer::new(GV100_LIVE_IRQ_MASK);
                let first = svc.thread_service(&mut io).unwrap();
                // A failed reread is retried once even when no queue-1 notification was masked here.
                assert_eq!(io.pmc_reads, 3);
                assert!(first.non_replayable_mmu_fault.is_none());
                assert_ne!(io.gpu.get(MMU_FAULT_STATUS) & MMU_FAULT_STATUS_VALID, 0);
                if unreadable_latch {
                    assert_eq!(first.stuck_mask, PMC_BIT_HUB);
                    assert_eq!(first.rearmed_mask, PMC_BIT_PFIFO | PMC_BIT_PGRAPH);
                } else {
                    assert_eq!(first.stuck_mask, 0);
                    assert_eq!(first.rearmed_mask, GV100_LIVE_IRQ_MASK);
                    let second = svc.thread_service(&mut io).unwrap();
                    assert_eq!(
                        second.non_replayable_mmu_fault.unwrap().fault_va,
                        0x1234_5000
                    );
                    assert_eq!(second.stuck_mask, 0);
                    assert_eq!(io.gpu.get(MMU_FAULT_STATUS) & MMU_FAULT_STATUS_VALID, 0);
                }
            }
        }
    }

    #[test]
    fn late_replayable_hub_fault_gets_one_confirmation_after_failed_pmc_reread() {
        struct LateReplayableGpu {
            gpu: FakeGpu,
            samples: std::collections::VecDeque<Result<u32, NvStatus>>,
            masked: bool,
        }
        impl RegisterIo for LateReplayableGpu {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if offset == PMC_INTR_0 {
                    assert_eq!(self.masked, self.samples.len() < 3);
                    return self.samples.pop_front().expect("unexpected PMC read");
                }
                self.gpu.read32(offset)
            }

            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                self.gpu.write32(offset, value)
            }

            fn defer_replayable_fault_irq(
                &mut self,
                hub_status: Option<u32>,
            ) -> Result<bool, NvStatus> {
                if let Some(status) = hub_status {
                    assert_eq!(status, 0);
                    return Ok(false);
                }
                assert_eq!(self.samples.len(), 2);
                assert!(!self.masked);
                self.masked = true;
                Ok(true)
            }
        }

        for unavailable in [Err(NvStatus(0x40)), Ok(0xbad0_0000)] {
            for (confirmation, stuck) in [
                (Ok(0), 0),
                (unavailable, PMC_BIT_HUB),
                (Ok(PMC_BIT_HUB), PMC_BIT_HUB),
            ] {
                let mut io = LateReplayableGpu {
                    gpu: FakeGpu::new(),
                    samples: [Ok(PMC_BIT_HUB), unavailable, confirmation].into(),
                    masked: false,
                };
                let mut svc = StormGuardedServicer::new(GV100_LIVE_IRQ_MASK);
                let outcome = svc.thread_service(&mut io).unwrap();
                assert!(io.masked);
                assert!(io.samples.is_empty());
                assert!(outcome.non_replayable_mmu_fault.is_none());
                assert_eq!(outcome.stuck_mask, stuck);
                assert_eq!(outcome.rearmed_mask, GV100_LIVE_IRQ_MASK & !stuck);
                assert_eq!(io.gpu.get(PMC_INTR_EN_0), outcome.rearmed_mask);
            }
        }
    }

    #[test]
    fn hub_stuck_fault_survives_pfifo_error_and_clears_on_transition() {
        struct PfifoErrAndHubGpu {
            fail_pfifo: bool,
            latched: Option<NonReplayableMmuFault>,
            sticky_latch: bool,
            niso_intr: u32,
            pmc_en: u32,
            ack_count: u32,
        }
        impl RegisterIo for PfifoErrAndHubGpu {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    PFIFO_INTR_0 if self.fail_pfifo => Err(NvStatus(0x28)),
                    PFB_NISO_INTR => Ok(self.niso_intr),
                    PMC_INTR_0 => {
                        let mut pmc = 0;
                        if self.niso_intr != 0 || self.latched.is_some() {
                            pmc |= PMC_BIT_HUB;
                        }
                        Ok(pmc)
                    }
                    PMC_INTR_EN_0 => Ok(self.pmc_en),
                    MMU_FAULT_STATUS => Ok(self
                        .latched
                        .map_or(0, |f| f.fault_status | MMU_FAULT_STATUS_VALID)),
                    MMU_FAULT_ADDR_LO => Ok(self.latched.map_or(0, |f| f.fault_va as u32)),
                    MMU_FAULT_ADDR_HI => Ok(self.latched.map_or(0, |f| (f.fault_va >> 32) as u32)),
                    MMU_FAULT_INST_LO => Ok(self.latched.map_or(0, |f| f.inst_ptr as u32)),
                    MMU_FAULT_INST_HI => Ok(self.latched.map_or(0, |f| (f.inst_ptr >> 32) as u32)),
                    MMU_FAULT_INFO => Ok(self.latched.map_or(0, |f| f.fault_info)),
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    MMU_FAULT_STATUS if (value & MMU_FAULT_STATUS_VALID) != 0 => {
                        self.ack_count += 1;
                        if !self.sticky_latch {
                            self.latched = None;
                        }
                    }
                    PFB_NISO_INTR => {
                        if !self.sticky_latch {
                            self.niso_intr &= !value;
                        }
                    }
                    PMC_INTR_EN_SET_0 => self.pmc_en |= value,
                    PMC_INTR_EN_CLEAR_0 => self.pmc_en &= !value,
                    _ => {}
                }
                Ok(())
            }
        }
        struct RecordingSink {
            faults: std::vec::Vec<(NonReplayableMmuFault, u32)>,
        }
        impl FatalFaultSink for RecordingSink {
            fn can_accept(&mut self) -> bool {
                true
            }
            fn record(&mut self, _summary: PgraphExceptionSummary, _xid_code: u32) {}
            fn record_mmu_fault(&mut self, fault: NonReplayableMmuFault, xid: u32) {
                self.faults.push((fault, xid));
            }
        }

        let f1 = NonReplayableMmuFault {
            fault_va: 0x0000_7f00_1111_0000,
            inst_ptr: 0x0000_0007_fc00_0000,
            fault_info: 0x1111_0001,
            fault_status: MMU_FAULT_STATUS_VALID,
        };
        let f2 = NonReplayableMmuFault {
            fault_va: 0x0000_7f00_2222_0000,
            inst_ptr: 0x0000_0007_fc00_1000,
            fault_info: 0x2222_0002,
            fault_status: MMU_FAULT_STATUS_VALID,
        };

        // 1. PFIFO fails while HUB sees stuck fault `f1`: `f1` is recorded once and saved in
        //    `quarantined_hub_fault` BEFORE `Err(pfifo_err)` propagates.
        let mut gpu = PfifoErrAndHubGpu {
            fail_pfifo: true,
            latched: Some(f1),
            sticky_latch: true,
            niso_intr: PFB_NISO_INTR_MMU_OTHER_FAULT_NOTIFY,
            pmc_en: 0,
            ack_count: 0,
        };
        let mut svc = StormGuardedServicer::new(GV100_LIVE_IRQ_MASK);
        let mut sink = RecordingSink {
            faults: std::vec::Vec::new(),
        };
        let mut out = ServiceOutcome::default();
        assert!(svc
            .thread_service_into_with_sink(&mut gpu, &mut out, &mut sink)
            .is_err());
        assert_eq!(out.error_source_mask, PMC_BIT_PFIFO);
        assert_eq!(svc.quarantined_hub_fault, Some(f1));
        assert_eq!(sink.faults, std::vec![(f1, XID_MMU_FAULT)]);

        // 2. Retry while PFIFO still fails and `f1` stays stuck: `f1` is NOT recorded again
        //    and `quarantined_hub_fault` stays `Some(f1)`.
        assert!(svc
            .thread_service_into_with_sink(&mut gpu, &mut out, &mut sink)
            .is_err());
        assert_eq!(svc.quarantined_hub_fault, Some(f1));
        assert_eq!(sink.faults.len(), 1);

        // 3. PFIFO recovers while `f1` stays stuck: HUB quarantines cleanly without duplicating
        //    `f1` and keeps `quarantined_hub_fault == Some(f1)`.
        gpu.fail_pfifo = false;
        svc.thread_service_into_with_sink(&mut gpu, &mut out, &mut sink)
            .unwrap();
        assert_eq!(out.stuck_mask, PMC_BIT_HUB);
        assert_eq!(out.rearmed_mask, PMC_BIT_PFIFO | PMC_BIT_PGRAPH);
        assert_eq!(svc.quarantined_hub_fault, Some(f1));
        assert_eq!(sink.faults.len(), 1);

        // 4. Separate retry where the latch transitions to empty after a `pfifo_err` saved `f1`:
        //    `quarantined_hub_fault` is cleared so a genuinely new occurrence of `f1` later is
        //    still reported.
        let mut gpu2 = PfifoErrAndHubGpu {
            fail_pfifo: true,
            latched: Some(f1),
            sticky_latch: true,
            niso_intr: PFB_NISO_INTR_MMU_OTHER_FAULT_NOTIFY,
            pmc_en: 0,
            ack_count: 0,
        };
        let mut svc2 = StormGuardedServicer::new(GV100_LIVE_IRQ_MASK);
        let mut sink2 = RecordingSink {
            faults: std::vec::Vec::new(),
        };
        let mut out2 = ServiceOutcome::default();
        assert!(svc2
            .thread_service_into_with_sink(&mut gpu2, &mut out2, &mut sink2)
            .is_err());
        assert_eq!(svc2.quarantined_hub_fault, Some(f1));
        assert_eq!(sink2.faults, std::vec![(f1, XID_MMU_FAULT)]);

        // Latch clears before retry, PFIFO recovers -> `quarantined_hub_fault` clears to None.
        gpu2.fail_pfifo = false;
        gpu2.sticky_latch = false;
        gpu2.latched = None;
        gpu2.niso_intr = 0;
        svc2.thread_service_into_with_sink(&mut gpu2, &mut out2, &mut sink2)
            .unwrap();
        assert_eq!(out2.stuck_mask, 0);
        assert_eq!(out2.rearmed_mask, GV100_LIVE_IRQ_MASK);
        assert_eq!(svc2.quarantined_hub_fault, None);

        // Genuinely new fault with the same signature as `f1` is now reported again!
        gpu2.latched = Some(f1);
        gpu2.niso_intr = PFB_NISO_INTR_MMU_OTHER_FAULT_NOTIFY;
        svc2.thread_service_into_with_sink(&mut gpu2, &mut out2, &mut sink2)
            .unwrap();
        assert_eq!(out2.stuck_mask, 0);
        assert_eq!(svc2.quarantined_hub_fault, None);
        assert_eq!(
            sink2.faults,
            std::vec![(f1, XID_MMU_FAULT), (f1, XID_MMU_FAULT)]
        );

        // 5. Latch transitions directly from stuck `f1` to distinct `f2` on retry -> clears
        //    `f1` snapshot, captures `f2`, and leaves `quarantined_hub_fault == None`.
        gpu2.fail_pfifo = true;
        gpu2.sticky_latch = true;
        gpu2.latched = Some(f1);
        gpu2.niso_intr = PFB_NISO_INTR_MMU_OTHER_FAULT_NOTIFY;
        assert!(svc2
            .thread_service_into_with_sink(&mut gpu2, &mut out2, &mut sink2)
            .is_err());
        assert_eq!(svc2.quarantined_hub_fault, Some(f1));
        assert_eq!(sink2.faults.len(), 3);

        gpu2.fail_pfifo = false;
        gpu2.sticky_latch = false;
        gpu2.latched = Some(f2);
        gpu2.niso_intr = PFB_NISO_INTR_MMU_OTHER_FAULT_NOTIFY;
        svc2.thread_service_into_with_sink(&mut gpu2, &mut out2, &mut sink2)
            .unwrap();
        assert_eq!(out2.stuck_mask, 0);
        assert_eq!(svc2.quarantined_hub_fault, None);
        assert_eq!(sink2.faults.len(), 4);
        assert_eq!(sink2.faults[3], (f2, XID_MMU_FAULT));
    }

    #[test]
    fn repeating_pfifo_sched_error_escalates_once_and_quarantines_only_pfifo() {
        struct CapSink {
            cap: usize,
            records: std::vec::Vec<(PgraphExceptionSummary, u32)>,
        }
        impl FatalFaultSink for CapSink {
            fn can_accept(&mut self) -> bool {
                self.records.len() < self.cap
            }
            fn record(&mut self, summary: PgraphExceptionSummary, xid: u32) {
                self.records.push((summary, xid));
            }
        }

        // Packed state round-trip (code, clamped streak, rc_sent, sched_err_quarantined).
        let mut s = StormGuardedServicer::new(PMC_BIT_PFIFO | PMC_BIT_PGRAPH);
        s.pfifo_last_sched_err = PFIFO_SCHED_ERROR_NEW_RUNLIST as u8;
        s.pfifo_sched_err_streak = 16;
        s.pfifo_sched_err_rc_sent = true;
        s.pfifo_sched_err_quarantined = true;
        assert_eq!(
            StormGuardedServicer::unpack_sched_err_state(s.packed_sched_err_state()),
            (PFIFO_SCHED_ERROR_NEW_RUNLIST as u8, 16, true, true)
        );

        // 1. Repeating NEW_RUNLIST (0x0d): passes 1..3 clean, pass 4 records Xid 8 once,
        //    passes 5..15 do not duplicate, pass 16 quarantines ONLY PMC_BIT_PFIFO.
        let mut gpu = FakeGpu::new();
        gpu.set(FECS_CURRENT_CTX, (1 << 31) | 0x0001_2345);
        let mut svc = StormGuardedServicer::new(PMC_BIT_PFIFO | PMC_BIT_PGRAPH);
        let mut sink = CapSink {
            cap: 8,
            records: std::vec::Vec::new(),
        };
        for pass in 1..=PFIFO_REPEAT_SCHED_ERR_QUARANTINE_THRESHOLD {
            gpu.set(PFIFO_INTR_0, 0x0000_0100);
            gpu.set(PFIFO_INTR_SCHED_ERROR, PFIFO_SCHED_ERROR_NEW_RUNLIST);
            let mut out = ServiceOutcome::default();
            svc.thread_service_into_with_sink(&mut gpu, &mut out, &mut sink)
                .unwrap();
            if pass < PFIFO_REPEAT_SCHED_ERR_RC_THRESHOLD {
                assert_eq!(sink.records.len(), 0);
                assert_eq!(out.fatal_xid, 0);
                assert_eq!(out.stuck_mask, 0);
            } else if pass == PFIFO_REPEAT_SCHED_ERR_RC_THRESHOLD {
                assert_eq!(sink.records.len(), 1);
                assert_eq!(sink.records[0].1, XID_FIFO_CTXSW_TIMEOUT);
                assert_eq!(out.fatal_xid, XID_FIFO_CTXSW_TIMEOUT);
                assert_eq!(out.fatal_inst_ptr, 0x0001_2345u64 << 12);
                assert_eq!(out.stuck_mask, 0);
            } else if pass < PFIFO_REPEAT_SCHED_ERR_QUARANTINE_THRESHOLD {
                assert_eq!(sink.records.len(), 1);
                assert_eq!(out.stuck_mask, 0);
            } else {
                assert_eq!(sink.records.len(), 1);
                assert_eq!(out.stuck_mask, PMC_BIT_PFIFO);
                assert_eq!(svc.stuck_mask, PMC_BIT_PFIFO);
                assert!(svc.pfifo_sched_err_quarantined);
                assert_eq!(svc.active_mask, PMC_BIT_PGRAPH);
                assert_eq!(out.rearmed_mask, PMC_BIT_PGRAPH);
                assert_eq!(gpu.get(PMC_INTR_EN_0), PMC_BIT_PGRAPH);
            }
        }

        // 2. Interleaved pure-PGRAPH passes preserve streak; non-SCHED_ERROR PFIFO progress
        //    resets it; switching 0x0d -> 0x0c starts a fresh streak at 1.
        let mut gpu2 = FakeGpu::new();
        let mut svc2 = StormGuardedServicer::new(PMC_BIT_PFIFO | PMC_BIT_PGRAPH);
        let mut sink2 = CapSink {
            cap: 8,
            records: std::vec::Vec::new(),
        };
        for _ in 0..3 {
            gpu2.set(PFIFO_INTR_0, 0x0000_0100);
            gpu2.set(PFIFO_INTR_SCHED_ERROR, PFIFO_SCHED_ERROR_NEW_RUNLIST);
            let mut out = ServiceOutcome::default();
            svc2.thread_service_into_with_sink(&mut gpu2, &mut out, &mut sink2)
                .unwrap();
        }
        assert_eq!(svc2.pfifo_sched_err_streak, 3);
        // Pure PGRAPH-only pass leaves streak intact.
        gpu2.set(PGRAPH_INTR, 0x0000_0001);
        let mut out_gr = ServiceOutcome::default();
        svc2.thread_service_into_with_sink(&mut gpu2, &mut out_gr, &mut sink2)
            .unwrap();
        assert_eq!(svc2.pfifo_sched_err_streak, 3);
        // Shared-outcome retry with PFIFO_INTR_0 == 0 neither double-counts nor resets.
        let mut shared_out = ServiceOutcome {
            pfifo_serviced: 0x0000_0100,
            pfifo_sched_error: PFIFO_SCHED_ERROR_NEW_RUNLIST,
            ..ServiceOutcome::default()
        };
        svc2.thread_service_into_with_sink(&mut gpu2, &mut shared_out, &mut sink2)
            .unwrap();
        assert_eq!(svc2.pfifo_sched_err_streak, 3);
        assert_eq!(sink2.records.len(), 0);
        // Switching to RL_REQ_TIMEOUT (0x0c) starts a fresh streak at 1.
        gpu2.set(PFIFO_INTR_0, 0x0000_0100);
        gpu2.set(PFIFO_INTR_SCHED_ERROR, PFIFO_SCHED_ERROR_RL_REQ_TIMEOUT);
        let mut out_sw = ServiceOutcome::default();
        svc2.thread_service_into_with_sink(&mut gpu2, &mut out_sw, &mut sink2)
            .unwrap();
        assert_eq!(
            svc2.pfifo_last_sched_err,
            PFIFO_SCHED_ERROR_RL_REQ_TIMEOUT as u8
        );
        assert_eq!(svc2.pfifo_sched_err_streak, 1);
        // Non-SCHED_ERROR PFIFO progress (RUNLIST_EVENT) clears the streak.
        gpu2.set(PFIFO_INTR_0, PFIFO_INTR_0_RUNLIST_EVENT);
        gpu2.set(PFIFO_INTR_RUNLIST, 0x1);
        let mut out_rl = ServiceOutcome::default();
        svc2.thread_service_into_with_sink(&mut gpu2, &mut out_rl, &mut sink2)
            .unwrap();
        assert_eq!(svc2.pfifo_last_sched_err, 0);
        assert_eq!(svc2.pfifo_sched_err_streak, 0);
        assert!(!svc2.pfifo_sched_err_rc_sent);

        // 3. Sink backpressure at pass 4 defers Xid 8 to pass 5 when capacity opens,
        //    and a permanently full sink still quarantines PMC_BIT_PFIFO at pass 16.
        let mut gpu3 = FakeGpu::new();
        gpu3.set(FECS_CURRENT_CTX, (1 << 31) | 0x0003_3333);
        let mut svc3 = StormGuardedServicer::new(PMC_BIT_PFIFO | PMC_BIT_PGRAPH);
        let mut sink3 = CapSink {
            cap: 0,
            records: std::vec::Vec::new(),
        };
        for _ in 0..PFIFO_REPEAT_SCHED_ERR_RC_THRESHOLD {
            gpu3.set(PFIFO_INTR_0, 0x0000_0100);
            gpu3.set(PFIFO_INTR_SCHED_ERROR, PFIFO_SCHED_ERROR_RL_REQ_TIMEOUT);
            let mut out = ServiceOutcome::default();
            svc3.thread_service_into_with_sink(&mut gpu3, &mut out, &mut sink3)
                .unwrap();
        }
        assert_eq!(svc3.pfifo_sched_err_streak, 4);
        assert!(!svc3.pfifo_sched_err_rc_sent);
        assert_eq!(sink3.records.len(), 0);
        sink3.cap = 2;
        gpu3.set(PFIFO_INTR_0, 0x0000_0100);
        gpu3.set(PFIFO_INTR_SCHED_ERROR, PFIFO_SCHED_ERROR_RL_REQ_TIMEOUT);
        let mut out5 = ServiceOutcome::default();
        svc3.thread_service_into_with_sink(&mut gpu3, &mut out5, &mut sink3)
            .unwrap();
        assert_eq!(svc3.pfifo_sched_err_streak, 5);
        assert!(svc3.pfifo_sched_err_rc_sent);
        assert_eq!(sink3.records.len(), 1);
        assert_eq!(sink3.records[0].1, XID_FIFO_CTXSW_TIMEOUT);

        // Permanently full sink (cap == 0) must still reach quarantine at streak == 16.
        let mut gpu4 = FakeGpu::new();
        let mut svc4 = StormGuardedServicer::new(PMC_BIT_PFIFO | PMC_BIT_PGRAPH);
        let mut full_sink = CapSink {
            cap: 0,
            records: std::vec::Vec::new(),
        };
        for _ in 0..PFIFO_REPEAT_SCHED_ERR_QUARANTINE_THRESHOLD {
            gpu4.set(PFIFO_INTR_0, 0x0000_0100);
            gpu4.set(PFIFO_INTR_SCHED_ERROR, PFIFO_SCHED_ERROR_RL_REQ_TIMEOUT);
            let mut out = ServiceOutcome::default();
            svc4.thread_service_into_with_sink(&mut gpu4, &mut out, &mut full_sink)
                .unwrap();
        }
        assert_eq!(svc4.stuck_mask, PMC_BIT_PFIFO);
        assert_eq!(svc4.active_mask, PMC_BIT_PGRAPH);
        assert_eq!(full_sink.records.len(), 0);

        // 4. Same-pass non-SCHED_ERROR PFIFO progress (e.g. BIND_ERROR | SCHED_ERROR 0x0d)
        //    resets the repeating streak instead of incrementing toward quarantine.
        let mut gpu5 = FakeGpu::new();
        let mut svc5 = StormGuardedServicer::new(PMC_BIT_PFIFO | PMC_BIT_PGRAPH);
        let mut sink5 = CapSink {
            cap: 8,
            records: std::vec::Vec::new(),
        };
        for _ in 0..3 {
            gpu5.set(PFIFO_INTR_0, 0x0000_0100);
            gpu5.set(PFIFO_INTR_SCHED_ERROR, PFIFO_SCHED_ERROR_NEW_RUNLIST);
            let mut out = ServiceOutcome::default();
            svc5.thread_service_into_with_sink(&mut gpu5, &mut out, &mut sink5)
                .unwrap();
        }
        assert_eq!(svc5.pfifo_sched_err_streak, 3);
        gpu5.set(PFIFO_INTR_0, 0x0000_0101);
        gpu5.set(PFIFO_INTR_SCHED_ERROR, PFIFO_SCHED_ERROR_NEW_RUNLIST);
        gpu5.set(PFIFO_INTR_BIND_ERROR, 0x1);
        let mut out_mix = ServiceOutcome::default();
        svc5.thread_service_into_with_sink(&mut gpu5, &mut out_mix, &mut sink5)
            .unwrap();
        assert_eq!(svc5.pfifo_last_sched_err, 0);
        assert_eq!(svc5.pfifo_sched_err_streak, 0);
        assert!(!svc5.pfifo_sched_err_rc_sent);

        // 5. Failed / PRI-fault FECS_CURRENT_CTX read at streak 4 keeps Xid 8 retryable;
        //    the next pass with a readable context records Xid 8 once.
        let mut gpu6 = FakeGpu::new();
        gpu6.set(FECS_CURRENT_CTX, 0xbadf_5040);
        let mut svc6 = StormGuardedServicer::new(PMC_BIT_PFIFO | PMC_BIT_PGRAPH);
        let mut sink6 = CapSink {
            cap: 8,
            records: std::vec::Vec::new(),
        };
        for _ in 0..PFIFO_REPEAT_SCHED_ERR_RC_THRESHOLD {
            gpu6.set(PFIFO_INTR_0, 0x0000_0100);
            gpu6.set(PFIFO_INTR_SCHED_ERROR, PFIFO_SCHED_ERROR_NEW_RUNLIST);
            let mut out = ServiceOutcome::default();
            svc6.thread_service_into_with_sink(&mut gpu6, &mut out, &mut sink6)
                .unwrap();
        }
        assert_eq!(svc6.pfifo_sched_err_streak, 4);
        assert!(!svc6.pfifo_sched_err_rc_sent);
        assert_eq!(sink6.records.len(), 0);
        gpu6.set(FECS_CURRENT_CTX, (1 << 31) | 0x0002_3456);
        gpu6.set(PFIFO_INTR_0, 0x0000_0100);
        gpu6.set(PFIFO_INTR_SCHED_ERROR, PFIFO_SCHED_ERROR_NEW_RUNLIST);
        let mut out_retry_ctx = ServiceOutcome::default();
        svc6.thread_service_into_with_sink(&mut gpu6, &mut out_retry_ctx, &mut sink6)
            .unwrap();
        assert_eq!(svc6.pfifo_sched_err_streak, 5);
        assert!(svc6.pfifo_sched_err_rc_sent);
        assert_eq!(sink6.records.len(), 1);
        assert_eq!(sink6.records[0].1, XID_FIFO_CTXSW_TIMEOUT);
        assert_eq!(out_retry_ctx.fatal_inst_ptr, 0x0002_3456u64 << 12);

        // 6. Early PFIFO_INTR_0 read failure right after acknowledging SCHED_ERROR preserves
        //    the incremented streak and Xid 8 across the kernel retry without recounting.
        struct FailSecondPfifoRead {
            inner: FakeGpu,
            pfifo_reads: u32,
            fail_on_read: u32,
        }
        impl RegisterIo for FailSecondPfifoRead {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if offset == PFIFO_INTR_0 {
                    self.pfifo_reads += 1;
                    if self.pfifo_reads == self.fail_on_read {
                        return Err(NvStatus(0x40));
                    }
                }
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                self.inner.write32(offset, value)
            }
        }
        let mut early_gpu = FailSecondPfifoRead {
            inner: FakeGpu::new(),
            pfifo_reads: 0,
            fail_on_read: 0,
        };
        early_gpu
            .inner
            .set(FECS_CURRENT_CTX, (1 << 31) | 0x0003_4567);
        let mut early_svc = StormGuardedServicer::new(PMC_BIT_PFIFO | PMC_BIT_PGRAPH);
        let mut early_sink = CapSink {
            cap: 8,
            records: std::vec::Vec::new(),
        };
        for _ in 0..3 {
            early_gpu.inner.set(PFIFO_INTR_0, 0x0000_0100);
            early_gpu
                .inner
                .set(PFIFO_INTR_SCHED_ERROR, PFIFO_SCHED_ERROR_NEW_RUNLIST);
            let mut out = ServiceOutcome::default();
            early_svc
                .thread_service_into_with_sink(&mut early_gpu, &mut out, &mut early_sink)
                .unwrap();
        }
        assert_eq!(early_svc.pfifo_sched_err_streak, 3);
        early_gpu.pfifo_reads = 0;
        early_gpu.fail_on_read = 2; // Fail the loop's second PFIFO_INTR_0 read after W1C clear.
        early_gpu.inner.set(PFIFO_INTR_0, 0x0000_0100);
        early_gpu
            .inner
            .set(PFIFO_INTR_SCHED_ERROR, PFIFO_SCHED_ERROR_NEW_RUNLIST);
        let mut shared_retry_out = ServiceOutcome::default();
        assert!(early_svc
            .thread_service_into_with_sink(&mut early_gpu, &mut shared_retry_out, &mut early_sink)
            .is_err());
        assert_eq!(early_svc.pfifo_sched_err_streak, 4);
        assert!(early_svc.pfifo_sched_err_rc_sent);
        assert_eq!(early_sink.records.len(), 1);
        // Retry sees PFIFO_INTR_0 == 0 and preserves streak 4 with zero double-counting.
        early_gpu.fail_on_read = 0;
        early_svc
            .thread_service_into_with_sink(&mut early_gpu, &mut shared_retry_out, &mut early_sink)
            .unwrap();
        assert_eq!(early_svc.pfifo_sched_err_streak, 4);
        assert_eq!(early_sink.records.len(), 1);

        // 7. Full-sink PBDMA deferral still counts an acknowledged repeating SCHED_ERROR,
        //    does not clear the streak on a PBDMA-only deferral, and withholds PFIFO
        //    quarantine while the deferred PBDMA interrupt waits for sink capacity.
        let mut gpu7 = FakeGpu::new();
        let mut svc7 = StormGuardedServicer::new(PMC_BIT_PFIFO | PMC_BIT_PGRAPH);
        let mut sink7 = CapSink {
            cap: 0,
            records: std::vec::Vec::new(),
        };
        for _ in 0..(PFIFO_REPEAT_SCHED_ERR_QUARANTINE_THRESHOLD - 1) {
            gpu7.set(PFIFO_INTR_0, 0x0000_0100);
            gpu7.set(PFIFO_INTR_SCHED_ERROR, PFIFO_SCHED_ERROR_NEW_RUNLIST);
            let mut out = ServiceOutcome::default();
            svc7.thread_service_into_with_sink(&mut gpu7, &mut out, &mut sink7)
                .unwrap();
        }
        assert_eq!(svc7.pfifo_sched_err_streak, 15);
        // Pending fatal PBDMA0 (PBCRC = bit 30) deferred under full sink alongside 0x0d:
        // streak advances to 16, but PFIFO quarantine is withheld while PBDMA is deferred.
        gpu7.set(PFIFO_INTR_0, PFIFO_INTR_0_PBDMA_INTR | 0x0000_0100);
        gpu7.set(PFIFO_INTR_PBDMA_ID, 0x1);
        gpu7.set(PPBDMA_INTR_0_BASE, 1 << 30);
        gpu7.set(PFIFO_INTR_SCHED_ERROR, PFIFO_SCHED_ERROR_NEW_RUNLIST);
        let mut out_def = ServiceOutcome::default();
        svc7.thread_service_into_with_sink(&mut gpu7, &mut out_def, &mut sink7)
            .unwrap();
        assert_eq!(svc7.pfifo_sched_err_streak, 16);
        assert_eq!(svc7.stuck_mask, 0);
        assert_eq!(svc7.active_mask, PMC_BIT_PFIFO | PMC_BIT_PGRAPH);
        // PBDMA-only deferral (no SCHED_ERROR) must not reset the streak.
        gpu7.set(PFIFO_INTR_0, PFIFO_INTR_0_PBDMA_INTR);
        let mut out_def2 = ServiceOutcome::default();
        svc7.thread_service_into_with_sink(&mut gpu7, &mut out_def2, &mut sink7)
            .unwrap();
        assert_eq!(svc7.pfifo_sched_err_streak, 16);
        assert_eq!(svc7.stuck_mask, 0);
        // Quiet pass with carried streak 16 and no new SCHED_ERROR must not quarantine PFIFO.
        gpu7.set(PFIFO_INTR_0, 0);
        let mut out_quiet = ServiceOutcome::default();
        svc7.thread_service_into_with_sink(&mut gpu7, &mut out_quiet, &mut sink7)
            .unwrap();
        assert_eq!(svc7.pfifo_sched_err_streak, 16);
        assert_eq!(svc7.stuck_mask, 0);
        // Next logical IRQ with a new repeating 0x0d and no deferral quarantines PFIFO.
        gpu7.set(PFIFO_INTR_0, 0x0000_0100);
        gpu7.set(PFIFO_INTR_SCHED_ERROR, PFIFO_SCHED_ERROR_NEW_RUNLIST);
        let mut out_q = ServiceOutcome::default();
        svc7.thread_service_into_with_sink(&mut gpu7, &mut out_q, &mut sink7)
            .unwrap();
        assert_eq!(svc7.pfifo_sched_err_streak, 17);
        assert_eq!(svc7.stuck_mask, PMC_BIT_PFIFO);
        assert_eq!(svc7.active_mask, PMC_BIT_PGRAPH);

        // 8. A multi-iteration drain burst inside a single logical IRQ (16 back-to-back
        //    0x0d acknowledgements that then drain to 0) advances the streak at most ONCE,
        //    never triggering Xid 8 or PFIFO quarantine in one IRQ.
        struct BurstSchedGpu {
            inner: FakeGpu,
            burst_remaining: u8,
        }
        impl RegisterIo for BurstSchedGpu {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                self.inner.write32(offset, value)?;
                if offset == PFIFO_INTR_0 && (value & 0x0000_0100) != 0 && self.burst_remaining > 0
                {
                    self.burst_remaining -= 1;
                    if self.burst_remaining > 0 {
                        self.inner.set(PFIFO_INTR_0, 0x0000_0100);
                        self.inner
                            .set(PFIFO_INTR_SCHED_ERROR, PFIFO_SCHED_ERROR_NEW_RUNLIST);
                    }
                }
                Ok(())
            }
        }
        let mut burst_gpu = BurstSchedGpu {
            inner: FakeGpu::new(),
            burst_remaining: PFIFO_REPEAT_SCHED_ERR_QUARANTINE_THRESHOLD,
        };
        burst_gpu.inner.set(PFIFO_INTR_0, 0x0000_0100);
        burst_gpu
            .inner
            .set(PFIFO_INTR_SCHED_ERROR, PFIFO_SCHED_ERROR_NEW_RUNLIST);
        let mut burst_svc = StormGuardedServicer::new(PMC_BIT_PFIFO | PMC_BIT_PGRAPH);
        let mut burst_sink = CapSink {
            cap: 8,
            records: std::vec::Vec::new(),
        };
        let mut burst_out = ServiceOutcome::default();
        burst_svc
            .thread_service_into_with_sink(&mut burst_gpu, &mut burst_out, &mut burst_sink)
            .unwrap();
        assert_eq!(burst_gpu.burst_remaining, 0);
        assert_eq!(burst_svc.pfifo_sched_err_streak, 1);
        assert!(!burst_svc.pfifo_sched_err_rc_sent);
        assert_eq!(burst_sink.records.len(), 0);
        assert_eq!(burst_svc.stuck_mask, 0);
        assert_eq!(burst_svc.active_mask, PMC_BIT_PFIFO | PMC_BIT_PGRAPH);

        // Retry with the same `ServiceOutcome` after an early error must also not
        // advance the streak a second time even if another 0x0d arrives during retry.
        early_gpu.fail_on_read = 0;
        early_gpu.inner.set(PFIFO_INTR_0, 0x0000_0100);
        early_gpu
            .inner
            .set(PFIFO_INTR_SCHED_ERROR, PFIFO_SCHED_ERROR_NEW_RUNLIST);
        early_svc
            .thread_service_into_with_sink(&mut early_gpu, &mut shared_retry_out, &mut early_sink)
            .unwrap();
        assert_eq!(early_svc.pfifo_sched_err_streak, 4);
        assert_eq!(early_sink.records.len(), 1);

        // 9. Regression: completed PFIFO leaf progress (`PFIFO_INTR_RUNLIST` or a
        //    PBDMA leaf ack) must reset the repeating `SCHED_ERROR` streak immediately
        //    even when a subsequent `PFIFO_INTR_SCHED_ERROR` read fails in the same
        //    iteration, so the retry starts from streak 1 rather than hitting streak 4.
        struct EarlyErrGpu {
            inner: FakeGpu,
            fail_on_read: u32,
        }
        impl RegisterIo for EarlyErrGpu {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if self.fail_on_read != 0 && offset == self.fail_on_read {
                    return Err(NvStatus(0x40));
                }
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                self.inner.write32(offset, value)
            }
        }
        let mut rl_early_gpu = EarlyErrGpu {
            inner: FakeGpu::new(),
            fail_on_read: PFIFO_INTR_SCHED_ERROR,
        };
        rl_early_gpu
            .inner
            .set(PFIFO_INTR_0, PFIFO_INTR_0_RUNLIST_EVENT | 0x0000_0100);
        rl_early_gpu.inner.set(PFIFO_INTR_RUNLIST, 0x1);
        rl_early_gpu
            .inner
            .set(PFIFO_INTR_SCHED_ERROR, PFIFO_SCHED_ERROR_NEW_RUNLIST);
        rl_early_gpu
            .inner
            .set(FECS_CURRENT_CTX, (1 << 31) | 0x0005_5555);
        let mut rl_early_svc = StormGuardedServicer::new(PMC_BIT_PFIFO | PMC_BIT_PGRAPH);
        rl_early_svc.pfifo_last_sched_err = PFIFO_SCHED_ERROR_NEW_RUNLIST as u8;
        rl_early_svc.pfifo_sched_err_streak = 3;
        let mut rl_early_sink = CapSink {
            cap: 4,
            records: std::vec::Vec::new(),
        };
        let mut rl_early_out = ServiceOutcome::default();
        assert!(rl_early_svc
            .thread_service_into_with_sink(&mut rl_early_gpu, &mut rl_early_out, &mut rl_early_sink)
            .is_err());
        assert_eq!(rl_early_svc.pfifo_sched_err_streak, 0);
        assert_eq!(rl_early_svc.pfifo_last_sched_err, 0);
        rl_early_gpu.fail_on_read = 0;
        rl_early_gpu.inner.set(PFIFO_INTR_0, 0x0000_0100);
        rl_early_gpu
            .inner
            .set(PFIFO_INTR_SCHED_ERROR, PFIFO_SCHED_ERROR_NEW_RUNLIST);
        let mut rl_retry_out = ServiceOutcome::default();
        rl_early_svc
            .thread_service_into_with_sink(&mut rl_early_gpu, &mut rl_retry_out, &mut rl_early_sink)
            .unwrap();
        assert_eq!(rl_early_svc.pfifo_sched_err_streak, 1);
        assert!(!rl_early_svc.pfifo_sched_err_rc_sent);
        assert_eq!(rl_early_sink.records.len(), 0);

        // Same invariant when a PBDMA leaf ack succeeds before a later SCHED_ERROR read fails.
        let mut pbdma_early_gpu = EarlyErrGpu {
            inner: FakeGpu::new(),
            fail_on_read: PFIFO_INTR_SCHED_ERROR,
        };
        pbdma_early_gpu
            .inner
            .set(PFIFO_INTR_0, PFIFO_INTR_0_PBDMA_INTR | 0x0000_0100);
        pbdma_early_gpu.inner.set(PFIFO_INTR_PBDMA_ID, 0x1);
        pbdma_early_gpu.inner.set(PPBDMA_INTR_0_BASE, 0x0000_0001);
        pbdma_early_gpu.inner.set(PPBDMA_INTR_1_BASE, 0);
        pbdma_early_gpu
            .inner
            .set(PFIFO_INTR_SCHED_ERROR, PFIFO_SCHED_ERROR_NEW_RUNLIST);
        pbdma_early_gpu
            .inner
            .set(FECS_CURRENT_CTX, (1 << 31) | 0x0005_5555);
        let mut pbdma_early_svc = StormGuardedServicer::new(PMC_BIT_PFIFO | PMC_BIT_PGRAPH);
        pbdma_early_svc.pfifo_last_sched_err = PFIFO_SCHED_ERROR_NEW_RUNLIST as u8;
        pbdma_early_svc.pfifo_sched_err_streak = 3;
        let mut pbdma_early_sink = CapSink {
            cap: 4,
            records: std::vec::Vec::new(),
        };
        let mut pbdma_early_out = ServiceOutcome::default();
        assert!(pbdma_early_svc
            .thread_service_into_with_sink(
                &mut pbdma_early_gpu,
                &mut pbdma_early_out,
                &mut pbdma_early_sink
            )
            .is_err());
        assert_eq!(pbdma_early_svc.pfifo_sched_err_streak, 0);
        pbdma_early_gpu.fail_on_read = 0;
        pbdma_early_gpu.inner.set(PFIFO_INTR_0, 0x0000_0100);
        pbdma_early_gpu
            .inner
            .set(PFIFO_INTR_SCHED_ERROR, PFIFO_SCHED_ERROR_NEW_RUNLIST);
        let mut pbdma_retry_out = ServiceOutcome::default();
        pbdma_early_svc
            .thread_service_into_with_sink(
                &mut pbdma_early_gpu,
                &mut pbdma_retry_out,
                &mut pbdma_early_sink,
            )
            .unwrap();
        assert_eq!(pbdma_early_svc.pfifo_sched_err_streak, 1);
        assert!(!pbdma_early_svc.pfifo_sched_err_rc_sent);
        assert_eq!(pbdma_early_sink.records.len(), 1);
        assert_eq!(pbdma_early_sink.records[0].1, XID_PBDMA_ERROR);

        // 10. Invalid/unloaded FECS_CURRENT_CTX (0 or bit 31 set with zero pointer) at
        //     streak 4 must NOT emit an unattributed Xid 8 or latch `pfifo_sched_err_rc_sent`;
        //     once a valid FECS_CURRENT_CTX appears, Xid 8 fires once.
        let mut inv_gpu = FakeGpu::new();
        inv_gpu.set(FECS_CURRENT_CTX, 0);
        let mut inv_svc = StormGuardedServicer::new(PMC_BIT_PFIFO | PMC_BIT_PGRAPH);
        let mut inv_sink = CapSink {
            cap: 4,
            records: std::vec::Vec::new(),
        };
        for pass in 1..=5 {
            if pass == 5 {
                inv_gpu.set(FECS_CURRENT_CTX, 0x8000_0000);
            }
            inv_gpu.set(PFIFO_INTR_0, 0x0000_0100);
            inv_gpu.set(PFIFO_INTR_SCHED_ERROR, PFIFO_SCHED_ERROR_RL_REQ_TIMEOUT);
            let mut out = ServiceOutcome::default();
            inv_svc
                .thread_service_into_with_sink(&mut inv_gpu, &mut out, &mut inv_sink)
                .unwrap();
            assert_eq!(inv_sink.records.len(), 0);
            assert!(!inv_svc.pfifo_sched_err_rc_sent);
        }
        inv_gpu.set(FECS_CURRENT_CTX, (1 << 31) | 0x0007_7777);
        inv_gpu.set(PFIFO_INTR_0, 0x0000_0100);
        inv_gpu.set(PFIFO_INTR_SCHED_ERROR, PFIFO_SCHED_ERROR_RL_REQ_TIMEOUT);
        let mut inv_valid_out = ServiceOutcome::default();
        inv_svc
            .thread_service_into_with_sink(&mut inv_gpu, &mut inv_valid_out, &mut inv_sink)
            .unwrap();
        assert_eq!(inv_sink.records.len(), 1);
        assert_eq!(inv_sink.records[0].1, XID_FIFO_CTXSW_TIMEOUT);
        assert_eq!(inv_valid_out.fatal_inst_ptr, 0x0007_7777u64 << 12);
        assert!(inv_svc.pfifo_sched_err_rc_sent);

        // 11. With PMC_BIT_HUB enabled in `active_mask` (GV100 live mask), 16-pass PFIFO
        //     quarantine masks ONLY PMC_BIT_PFIFO while keeping both PMC_BIT_PGRAPH and
        //     PMC_BIT_HUB armed so subsequent HUB non-replayable MMU faults still deliver.
        struct HubCapSink {
            cap: usize,
            records: std::vec::Vec<(PgraphExceptionSummary, u32)>,
            mmu_faults: std::vec::Vec<(NonReplayableMmuFault, u32)>,
        }
        impl FatalFaultSink for HubCapSink {
            fn can_accept(&mut self) -> bool {
                self.records.len() + self.mmu_faults.len() < self.cap
            }
            fn record(&mut self, summary: PgraphExceptionSummary, xid: u32) {
                self.records.push((summary, xid));
            }
            fn record_mmu_fault(&mut self, fault: NonReplayableMmuFault, xid: u32) {
                self.mmu_faults.push((fault, xid));
            }
        }
        struct HubFakeGpu {
            inner: FakeGpu,
            niso_intr: u32,
            mmu_status: u32,
        }
        impl RegisterIo for HubFakeGpu {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    PMC_INTR_0 => {
                        let mut v = self.inner.read32(PMC_INTR_0)?;
                        if self.niso_intr != 0 {
                            v |= PMC_BIT_HUB;
                        }
                        Ok(v)
                    }
                    PFB_NISO_INTR => Ok(self.niso_intr),
                    MMU_FAULT_STATUS => Ok(self.mmu_status),
                    _ => self.inner.read32(offset),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == MMU_FAULT_STATUS && (value & MMU_FAULT_STATUS_VALID) != 0 {
                    self.mmu_status = 0;
                    self.niso_intr = 0;
                    return Ok(());
                }
                self.inner.write32(offset, value)
            }
        }
        let mut hub_gpu = HubFakeGpu {
            inner: FakeGpu::new(),
            niso_intr: 0,
            mmu_status: 0,
        };
        hub_gpu.inner.set(FECS_CURRENT_CTX, (1 << 31) | 0x0008_8888);
        let mut hub_svc = StormGuardedServicer::new(PMC_BIT_PFIFO | PMC_BIT_PGRAPH | PMC_BIT_HUB);
        let mut hub_sink = HubCapSink {
            cap: 8,
            records: std::vec::Vec::new(),
            mmu_faults: std::vec::Vec::new(),
        };
        for pass in 1..=PFIFO_REPEAT_SCHED_ERR_QUARANTINE_THRESHOLD {
            hub_gpu.inner.set(PFIFO_INTR_0, 0x0000_0100);
            hub_gpu
                .inner
                .set(PFIFO_INTR_SCHED_ERROR, PFIFO_SCHED_ERROR_NEW_RUNLIST);
            let mut out = ServiceOutcome::default();
            hub_svc
                .thread_service_into_with_sink(&mut hub_gpu, &mut out, &mut hub_sink)
                .unwrap();
            if pass == PFIFO_REPEAT_SCHED_ERR_QUARANTINE_THRESHOLD {
                assert_eq!(out.stuck_mask, PMC_BIT_PFIFO);
                assert_eq!(hub_svc.stuck_mask, PMC_BIT_PFIFO);
                assert_eq!(hub_svc.active_mask, PMC_BIT_PGRAPH | PMC_BIT_HUB);
                assert_eq!(out.rearmed_mask, PMC_BIT_PGRAPH | PMC_BIT_HUB);
                assert!(hub_svc.pfifo_sched_err_quarantined);
            }
        }
        // Inject a post-quarantine GV100 HUB non-replayable MMU fault and verify delivery:
        let hub_fault_inst = 0x0009_9000u64;
        let hub_fault_addr = 0x0000_0001_2345_6000u64;
        hub_gpu.niso_intr = PFB_NISO_INTR_MMU_OTHER_FAULT_NOTIFY;
        hub_gpu.mmu_status = MMU_FAULT_STATUS_VALID;
        hub_gpu.inner.set(MMU_FAULT_INST_LO, hub_fault_inst as u32);
        hub_gpu
            .inner
            .set(MMU_FAULT_INST_HI, (hub_fault_inst >> 32) as u32);
        hub_gpu.inner.set(MMU_FAULT_ADDR_LO, hub_fault_addr as u32);
        hub_gpu
            .inner
            .set(MMU_FAULT_ADDR_HI, (hub_fault_addr >> 32) as u32);
        hub_gpu.inner.set(MMU_FAULT_INFO, 0x8000_0005);
        let mut hub_out = ServiceOutcome::default();
        hub_svc
            .thread_service_into_with_sink(&mut hub_gpu, &mut hub_out, &mut hub_sink)
            .unwrap();
        assert_eq!(hub_out.stuck_mask, PMC_BIT_PFIFO);
        assert_eq!(hub_out.rearmed_mask, PMC_BIT_PGRAPH | PMC_BIT_HUB);
        assert_eq!(hub_sink.records.len(), 1);
        assert_eq!(hub_sink.mmu_faults.len(), 1);
        assert_eq!(hub_sink.mmu_faults[0].1, XID_MMU_FAULT);
    }
}
