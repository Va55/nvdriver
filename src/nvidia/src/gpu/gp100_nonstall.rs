//! Tesla P100 (GP100) engine interrupts for the Pascal runtime: the engines' non-stall interrupts
//! as RM events, and an optional prompt service of the PMC stall bank (PGRAPH and PFIFO). Pure
//! decision logic
//! over [`Bar0`]; the kernel (`kernel/gp100_events.rs`) owns the MSI vector, the RM event posting,
//! the locks and the notes.
//!
//! libcuda waits for GPU work on an OS event (class `0x79`) registered on the subdevice for an
//! engine notifier with `NV01_EVENT_NONSTALL_INTR` (GR0 `0x0c`, CE0.. `0x17..`). NVIDIA posts it
//! from the engine's non-stall interrupt (`engineNonStallIntrNotify` -> `nv_post_event`). Without
//! it every wait ends at libcuda's poll timeout. This is the GV100 mechanism of
//! `kernel/ga10x_events.rs` (`Gv100`) moved to an MSI vector of the GP100's own, since the Pascal
//! runtime has no Linux IRQ owner.
//!
//! Registers (Nouveau v6.8, all GP100-specific where it matters):
//! - `NV_PMC_INTR(0)` `0x100` stall, `NV_PMC_INTR(1)` `0x104` non-stall; enables read back at
//!   `0x140` / `0x144`, set at `0x160` / `0x164`, cleared at `0x180` / `0x184`
//!   (`nvkm/subdev/mc/gp100.c` `gp100_mc_intr_update`, `gf100_mc_intr_stat`).
//! - One PMC bit per engine, the same bit in both trees, from `NV_PTOP_DEVICE_INFO` `0x22700`
//!   (`nvkm/subdev/top/gk104.c` `gk104_top_oneinit`: GR type 0, LCE type `0x13`).
//! - GR non-stall status `0x400120` bit 1, write 1 to clear; enabled by `0x400124 = 2` in the GR
//!   init (`gp100_gr.rs`, `nvkm/engine/gr/gf100.c` `gf100_gr_init`).
//! - LCE `i` status `0x104410 + 0x80 i`, bit 1 `NONBLOCKPIPE` (the non-stall interrupt), write 1 to
//!   clear; enable `0x10440c + 0x80 i` (`nvkm/engine/ce/gp100.c` `gp100_ce_intr`).
//! - MSI re-arm `NV_XVE` `0x88704 = 0` (`nvkm/subdev/pci/gp100.c` `gp100_pci_msi_rearm`). The GPU
//!   sends no further MSI until it is written.
//!
//! Storms are impossible by construction and guarded on top: every source we enable is cleared or
//! masked before the MSI is re-armed, enabled stall bits that are not ours are left for their
//! owner, and more than [`STORM_LIMIT`] interrupts in [`STORM_WINDOW_NS`] turn everything off for
//! the session.

/// `NV_PMC_INTR(0)`, stall tree status.
pub const PMC_INTR_STALL: u32 = 0x100;
/// `NV_PMC_INTR(1)`, non-stall tree status.
pub const PMC_INTR_NONSTALL: u32 = 0x104;
/// `NV_PMC_INTR_EN(0)` / `(1)` read back.
pub const PMC_INTR_EN_STALL: u32 = 0x140;
pub const PMC_INTR_EN_NONSTALL: u32 = 0x144;
/// `NV_PMC_INTR_EN_SET(0)` / `(1)`.
pub const PMC_INTR_EN_SET_STALL: u32 = 0x160;
pub const PMC_INTR_EN_SET_NONSTALL: u32 = 0x164;
/// `NV_PMC_INTR_EN_CLEAR(0)` / `(1)`.
pub const PMC_INTR_EN_CLEAR_STALL: u32 = 0x180;
pub const PMC_INTR_EN_CLEAR_NONSTALL: u32 = 0x184;
/// `NV_XVE` MSI re-arm (`0x88000 + 0x704`).
pub const MSI_REARM: u32 = 0x8_8704;
/// `NV_PTOP_DEVICE_INFO(0)`, 64 words.
pub const PTOP_DEVICE_INFO: u32 = 0x2_2700;
/// GR non-stall status and enable.
pub const GR_NONSTALL_STATUS: u32 = 0x40_0120;
pub const GR_NONSTALL_ENABLE: u32 = 0x40_0124;
/// LCE interrupt enable and status, stride `0x80`.
pub const CE_INTR_ENABLE: u32 = 0x10_440c;
pub const CE_INTR_STATUS: u32 = 0x10_4410;
pub const CE_STRIDE: u32 = 0x80;
/// The non-stall bit of the GR and LCE status registers.
pub const NONSTALL_BIT: u32 = 2;
/// `NV_PMC_INTR(0)` PFIFO bit (`NV_PMC_INTR_0_PFIFO`), also bit 8 of the stall enable/status bank.
/// It rolls up `NV_PFIFO_INTR_0`, including PBDMA `DEVICE` traps (`NV_PPBDMA_INTR_0_DEVICE`): a
/// channel host-class method stalls the PBDMA until the host clears the `NV_PPBDMA_METHOD` slots.
pub const PFIFO_STALL_BIT: u32 = 1 << 8;
/// `NV_PFIFO_INTR_0` (`0x2100`), `NV_PFIFO_INTR_EN_0` (`0x2140`) and
/// `NV_PFIFO_CFG0` (`0x2004`, low byte = `NUM_PBDMA`, the same word the FIFO load reads as
/// `pbdma_count`). Not `0x204`, which is the separate PBDMA enable-mask register. The signed
/// Pascal runtime never ran the RM FIFO StateLoad that enables these, so PFIFO never
/// asserted its PMC bit.
pub const PFIFO_INTR_0: u32 = 0x2100;
pub const PFIFO_INTR_EN_0: u32 = 0x2140;
pub const PFIFO_SCHEDULER_REG: u32 = 0x2528;
pub const PFIFO_CFG0: u32 = 0x2004;
/// `NV_PFIFO_INTR_PBDMA_ID_STATUS__SIZE_1`: PBDMAs of the GP100-class FIFO (14).
pub const PFIFO_MAX_PBDMAS: u8 = 14;
/// What the original's FIFO StateLoad writes (`_nv027984rm` -> `fifo::init::initialize_interrupts`):
/// every PFIFO interrupt except the non-stall bit 31 (`PDB_PROP_GPU_ALTERNATE_TREE_ENABLED`
/// policy), and the scheduler mask.
pub const PFIFO_INTR_ENABLE_MASK: u32 = 0x7fff_ffff;
pub const PFIFO_SCHEDULER_MASK: u32 = 0x8000_0000;
/// First PBDMA and PBDMA stride in BAR0.
pub const PBDMA_BASE: u32 = 0x4_0000;
pub const PBDMA_STRIDE: u32 = 0x2000;
/// `NV_PPBDMA_INTR_EN_0(0)` (`0x4010c`, stride `0x2000`).
pub const PBDMA_INTR_EN_0: u32 = PBDMA_BASE + PBDMA_INTR_EN_0_OFF;
/// `NV_PPBDMA_INTR_EN_1(0)` (`0x4014c`, stride `0x2000`): the load writes `u32::MAX`.
pub const PBDMA_INTR_EN_1_OFF: u32 = 0x14c;
/// Per-PBDMA word `0x4013c` the FIFO load reads and writes with bit 11 cleared
/// (`fifo::init::initialize_pbdma_interrupts`). Its bit meaning is not named there; the value
/// read back is kept so it can be restored.
const PBDMA_INTR_RMW_OFF: u32 = 0x13c;
const PBDMA_INTR_EN_0_OFF: u32 = 0x10c;
/// What the load writes to the PBDMA interrupt enables (`0xffff_f7ff`; bit 11 clear).
pub const PBDMA_INTR_ENABLE_MASK: u32 = 0xffff_f7ff;
/// LCEs decoded from PTOP (GP100 has 6; the decoder is the GV100 one).
pub const MAX_LCE: usize = 9;

/// Event slot of GR0 and of LCE `i` (`1 + i`), as `kernel/ga10x_events.rs` numbers them.
pub const SLOT_GR0: u32 = 0;
pub const fn slot_of_lce(lce: usize) -> u32 {
    1 + lce as u32
}

/// Storm guard: more than this many interrupts within one window turn the source off.
/// Real non-stall traffic is one interrupt per awaited GPU operation; 20 000 in 100 ms is
/// 200 000 per second, far above any CUDA wait rate and far below a CPU-locking storm.
pub const STORM_WINDOW_NS: u64 = 100_000_000;
pub const STORM_LIMIT: u32 = 20_000;
/// PGRAPH stall services per window before the stall service is turned off for the session.
/// Software-method traps come a few per context creation; 500 in 100 ms is far above that.
pub const STALL_LIMIT: u32 = 500;
/// Services one [`service_and_rearm`] runs at most before it leaves the PGRAPH stall bit masked.
pub const STALL_REARM_ROUNDS: u32 = 16;

/// What the module parameter `gp100_events` turns on.
pub mod mode {
    /// The engines' non-stall interrupts become RM events.
    pub const NONSTALL: u32 = 1;
    /// The PMC stall bank bits of PGRAPH and PFIFO are serviced from the IRQ thread instead of
    /// only at libcuda's `MC_SERVICE_INTERRUPTS`. PFIFO's bit is required for the PBDMA device
    /// methods a channel's host-class pushbuffer issues (they stall the channel until serviced).
    pub const GR_STALL: u32 = 2;
}

/// Notes of each kind ([`note::PARK`], [`note::KICK`]) per module load, so a park storm cannot
/// flood the log. Parks come about one per 2000 context rounds; the counts at stop stay exact.
pub const EVERY_NOTE_CAP: u32 = 64;

/// Bring-up notes `0x4c47_03e0..0x4c47_03f6`. `0x4c47_03f7..0x4c47_03fa` are taken by the
/// C side (`kernel-open/nvidia/rmapi_node.c`, report 88, diagnostic, only above 500 ms):
/// `3f7` RM file release lock hold, `3f8` UVM file release hold, `3f9` RM ioctl wait for the
/// RM API lock (first 64 per module load), `3fa` clients freed by a release noted in `3f7`.
/// Value bits 23:0 milliseconds, bits 31:24 where (`3f7`: 1 control, 2 device, 3 trim;
/// `3f9`: the escape). `0x4c47_03fb..0x4c47_03fd` split a client free at file release of
/// 200 ms or more (`src/nvidia/kernel/rmapi_node.rs` `close_split_notes`, report 89,
/// diagnostic, the first 16 per module load): `3fb` step milliseconds, `3fc` counts, `3fd`
/// classes, the id in bits 31:24 and the value in bits 23:0.
pub mod note {
    /// Start result: 0 armed; `0x8000_0000 | -errno` for a failure; 1 off (parameter);
    /// 2 nothing to enable (no GR / LCE bit decoded); 3 no free entry.
    pub const START: u32 = 0x4c47_03e0;
    /// PMC non-stall bits enabled (GR and the exposed LCEs).
    pub const NONSTALL_MASK: u32 = 0x4c47_03e1;
    /// PMC stall bits serviced from the IRQ thread (0 = off; PGRAPH and PFIFO).
    pub const STALL_MASK: u32 = 0x4c47_03e2;
    /// `NV_PMC_INTR_EN(0)` and `(1)` before we enable anything (expected 0 and 0).
    pub const EN_STALL_BEFORE: u32 = 0x4c47_03e3;
    pub const EN_NONSTALL_BEFORE: u32 = 0x4c47_03e4;
    /// Source enables: `0x400124` bits 7:0, LCE0..2 `0x10440c` in bits 15:8, 23:16, 31:24.
    pub const SOURCE_ENABLES: u32 = 0x4c47_03e5;
    /// At stop: interrupts taken (saturating).
    pub const IRQS: u32 = 0x4c47_03e8;
    /// At stop: successful RM event post batches (saturating).
    pub const POSTS: u32 = 0x4c47_03e9;
    /// At stop: slots seen (bit 0 GR, bit 1 + i LCE i) in bits 15:0, most non-stall events
    /// registered on the GPU at one post in bits 31:16.
    pub const SEEN: u32 = 0x4c47_03ea;
    /// At stop: PGRAPH stall services run from the IRQ thread (saturating).
    pub const STALL_SERVICED: u32 = 0x4c47_03eb;
    /// At stop: bit 0 storm guard tripped, bit 1 stall service parked (bit still pending after a
    /// service), bit 2 the RM API lock stayed busy and the deferred retry was used, bit 3 the RM
    /// API lock stayed busy for a stall service, bit 4 the stall service hit its own rate limit
    /// and stayed off.
    pub const FLAGS: u32 = 0x4c47_03ec;
    /// At stop: non-stall bits masked because their source register showed nothing.
    pub const STUCK: u32 = 0x4c47_03ed;
    /// At stop: enabled stall bits that were not ours, seen pending and left for their owner.
    pub const FOREIGN: u32 = 0x4c47_03ee;
    /// At stop, after everything is off: `NV_PMC_INTR_EN(1)` and `(0)`.
    pub const EN_NONSTALL_AFTER: u32 = 0x4c47_03ef;
    pub const EN_STALL_AFTER: u32 = 0x4c47_03f0;
    /// At stop: times a PGRAPH stall interrupt was found pending again right after a service
    /// or right after the enable, and was serviced again instead of being left masked
    /// (saturating). Before this count existed, the first such race left the stall service
    /// off for the rest of the activation (report 34).
    pub const STALL_RACES: u32 = 0x4c47_03f1;
    /// At stop: times the stall bit was left masked and pending after [`STALL_REARM_ROUNDS`]
    /// services or a busy RM API lock (saturating).
    pub const STALL_PARKS: u32 = 0x4c47_03f2;
    /// At stop: times `MC_SERVICE_INTERRUPTS` found the stall bit masked and enabled it again
    /// (saturating). Each one is a CUDA wait that ran to libcuda's 1 s timeout.
    pub const STALL_KICKS: u32 = 0x4c47_03f3;
    /// At the first park of an activation: bits 15:0 the stall services so far, bit 16 the
    /// RM API lock was busy (otherwise the round limit was hit).
    pub const FIRST_PARK: u32 = 0x4c47_03f4;
    /// At each kick by `MC_SERVICE_INTERRUPTS` (diagnostic, the first [`EVERY_NOTE_CAP`] of a
    /// module load): milliseconds since the bit was parked (saturating; 0 = no park time).
    /// Each one is a CUDA wait that ran to libcuda's 1 s timeout.
    pub const KICK: u32 = 0x4c47_03f5;
    /// At each park (diagnostic, the first [`EVERY_NOTE_CAP`] of a module load): the
    /// [`FIRST_PARK`] word, bits 15:0 the stall services so far, bit 16 the RM API lock was busy.
    pub const PARK: u32 = 0x4c47_03f6;
    /// At GP100 start: `NV_PFIFO_INTR_EN_0` (`0x2140`) before and after the runtime restores
    /// the FIFO interrupt enables (`enable_pfifo_interrupts`).
    pub const PFIFO_INTR_EN_BEFORE: u32 = 0x4c47_03e6;
    pub const PFIFO_INTR_EN_AFTER: u32 = 0x4c47_03e7;
    /// At GP100 start: `NV_PPBDMA_INTR_EN_0(0)` (`0x4010c`) before that restore.
    pub const PBDMA0_INTR_EN_BEFORE: u32 = 0x4c47_03fe;
    /// At the first PBDMA `DEVICE` services of this module load: bits 31:24 the PBDMA index,
    /// bits 23:0 its `NV_PPBDMA_INTR_0` (`0x40108`, bit 23 = `DEVICE`).
    pub const PBDMA_DEVICE: u32 = 0x4c47_03ff;
}

pub mod flags {
    pub const TRIPPED: u32 = 1;
    pub const STALL_PARKED: u32 = 2;
    pub const POST_DEFERRED: u32 = 4;
    pub const STALL_LOCK_BUSY: u32 = 8;
    pub const STALL_STORM: u32 = 16;
}

/// BAR0 access usable in hard-IRQ context.
pub trait Bar0 {
    fn rd(&mut self, offset: u32) -> u32;
    fn wr(&mut self, offset: u32, value: u32);
}

/// Source configuration of the PFIFO and PBDMA interrupt enables before
/// [`enable_pfifo_interrupts`] wrote them, for [`restore_pfifo_interrupts`]. The caller tracks
/// whether a record exists: all-zero values (a zero PBDMA count, scheduler and PFIFO enable) are
/// a valid saved configuration. Not `Copy` or `Default`, and passed by reference, so no return or
/// assignment copies the 180-byte record through `memcpy` in the kernel object.
#[derive(Debug)]
pub struct PfifoInterrupts {
    /// `0x2528` (the FIFO load's scheduler mask).
    pub scheduler: u32,
    /// `0x2140` (`NV_PFIFO_INTR_EN_0`).
    pub intr_en: u32,
    /// PBDMAs visited (`NV_PFIFO_CFG0` `0x2004` low byte, clamped to [`PFIFO_MAX_PBDMAS`]).
    pub pbdmas: u8,
    /// Per-PBDMA `0x4013c`, `0x4010c` and `0x4014c` before the enables.
    pub pbdma_rmw: [u32; PFIFO_MAX_PBDMAS as usize],
    pub pbdma_en0: [u32; PFIFO_MAX_PBDMAS as usize],
    pub pbdma_en1: [u32; PFIFO_MAX_PBDMAS as usize],
}

impl PfifoInterrupts {
    /// All-zero record. The zero words go through `black_box` so initializing one on the stack
    /// never becomes a `memset` call in the kernel object (the same pattern as `le::idx::zero`).
    pub fn zeroed() -> Self {
        Self {
            scheduler: 0,
            intr_en: 0,
            pbdmas: 0,
            pbdma_rmw: core::array::from_fn(|_| core::hint::black_box(0)),
            pbdma_en0: core::array::from_fn(|_| core::hint::black_box(0)),
            pbdma_en1: core::array::from_fn(|_| core::hint::black_box(0)),
        }
    }
}

/// P100 (GP100) signed runtime: enable the PFIFO/PBDMA interrupt sources the boot path left
/// unprogrammed. That path never runs the RM FIFO StateLoad (`_nv028308rm`), so
/// `NV_PFIFO_INTR_EN_0` (`0x2140`), the scheduler mask (`0x2528`) and the PBDMA interrupt
/// enables (`0x4010c`, `0x4014c`) keep their reset values; without them `NV_PFIFO_INTR_0`
/// (`0x2100`) never raises its PMC bit (`NV_PMC_INTR_0_PFIFO`, bit 8), whatever the PMC stall
/// enable says.
///
/// Writes only the configuration registers, with the `PDB_PROP_GPU_ALTERNATE_TREE_ENABLED` mask
/// policy and the PBDMA count from `NV_PFIFO_CFG0` `0x2004` (low byte, clamped to 14); see
/// [`restore_pfifo_interrupts`]. The pending-status registers the load also clears (`0x2100`,
/// `0x40108`, `0x40148`, write-1-to-clear) are not written: a pending PFIFO or PBDMA status stays
/// for the poller and the interrupt service instead of being erased at start.
///
/// Fills `saved` with the previous configuration and returns `(0x2140 after, 0x4010c(0) before)`
/// for the start notes.
pub fn enable_pfifo_interrupts(io: &mut impl Bar0, saved: &mut PfifoInterrupts) -> (u32, u32) {
    saved.scheduler = io.rd(PFIFO_SCHEDULER_REG);
    saved.intr_en = io.rd(PFIFO_INTR_EN_0);
    saved.pbdmas = (io.rd(PFIFO_CFG0) & 0xff).min(u32::from(PFIFO_MAX_PBDMAS)) as u8;
    let before_pbdma = io.rd(PBDMA_INTR_EN_0);
    io.wr(PFIFO_SCHEDULER_REG, PFIFO_SCHEDULER_MASK);
    io.wr(PFIFO_INTR_EN_0, PFIFO_INTR_ENABLE_MASK);
    for i in 0..usize::from(saved.pbdmas) {
        let base = PBDMA_BASE + (i as u32) * PBDMA_STRIDE;
        let rmw = io.rd(base + PBDMA_INTR_RMW_OFF);
        saved.pbdma_rmw[i] = rmw;
        io.wr(base + PBDMA_INTR_RMW_OFF, rmw & PBDMA_INTR_ENABLE_MASK);
        saved.pbdma_en0[i] = io.rd(base + PBDMA_INTR_EN_0_OFF);
        io.wr(base + PBDMA_INTR_EN_0_OFF, PBDMA_INTR_ENABLE_MASK);
        saved.pbdma_en1[i] = io.rd(base + PBDMA_INTR_EN_1_OFF);
        io.wr(base + PBDMA_INTR_EN_1_OFF, u32::MAX);
    }
    let after_en = io.rd(PFIFO_INTR_EN_0);
    (after_en, before_pbdma)
}

/// Restores the PFIFO/PBDMA source configuration saved by [`enable_pfifo_interrupts`]. The
/// caller decides whether a save happened: an all-zero `saved` record still restores the
/// scheduler and PFIFO enables that `enable_pfifo_interrupts` set (a zero PBDMA count visits no
/// PBDMA).
pub fn restore_pfifo_interrupts(io: &mut impl Bar0, saved: &PfifoInterrupts) {
    io.wr(PFIFO_SCHEDULER_REG, saved.scheduler);
    io.wr(PFIFO_INTR_EN_0, saved.intr_en);
    for i in 0..usize::from(saved.pbdmas) {
        let base = PBDMA_BASE + (i as u32) * PBDMA_STRIDE;
        io.wr(base + PBDMA_INTR_RMW_OFF, saved.pbdma_rmw[i]);
        io.wr(base + PBDMA_INTR_EN_0_OFF, saved.pbdma_en0[i]);
        io.wr(base + PBDMA_INTR_EN_1_OFF, saved.pbdma_en1[i]);
    }
}

/// PTOP LCE presence mask for a board with PCI ID `id` (`0x8_8000`). The three-engine
/// restriction [`GP100_PCIE_PRESENT`] belongs to the PCIe P100 (`0x15f8_10de`) only; the other
/// GP100 boards (`0x15f9_10de`, ...) keep every LCE PTOP decodes, as the runtime does in
/// `rmapi_engine.rs` (the `0x15f8_10de` test at `read_ptop_copy_runlists`).
pub fn pci_present_mask(id: u32) -> u32 {
    use crate::gpu::gp100_cold_post::P100_PCI_ID;
    use crate::rmapi::providers::kernel_ce::GP100_PCIE_PRESENT;
    if id == P100_PCI_ID {
        GP100_PCIE_PRESENT
    } else {
        u32::MAX
    }
}

/// PMC bits of GR and the LCEs. `u32::MAX` = not decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Routing {
    pub gr_bit: u32,
    pub ce_bit: [u32; MAX_LCE],
}

impl Routing {
    pub const NONE: Self = Self {
        gr_bit: u32::MAX,
        ce_bit: [u32::MAX; MAX_LCE],
    };

    /// Decodes `NV_PTOP_DEVICE_INFO` (`read(i)` = word `i` of 64), keeping only the LCEs in
    /// `ce_present` (bit `i` = LCE `i`). Same decoder as `ga10x_events.rs` `Gv100::ptop`.
    pub fn from_ptop(mut read: impl FnMut(u32) -> u32, ce_present: u32) -> Self {
        let mut r = Self::NONE;
        let (mut kind, mut inst, mut intr) = (u32::MAX, 0u32, u32::MAX);
        for i in 0..64 {
            let d = read(i);
            if d == u32::MAX {
                break;
            }
            match d & 3 {
                0 => continue,
                1 => inst = (d >> 26) & 0xf,
                2 => {
                    if d & 8 != 0 {
                        intr = (d >> 15) & 0x1f;
                    }
                }
                _ => kind = (d >> 2) & 0x1fff_ffff,
            }
            if d & 0x8000_0000 != 0 {
                continue;
            }
            if kind == 0 && intr < 32 {
                r.gr_bit = intr;
            } else if kind == 0x13
                && (inst as usize) < MAX_LCE
                && intr < 32
                && ce_present & (1 << inst) != 0
            {
                r.ce_bit[inst as usize] = intr;
            }
            kind = u32::MAX;
            inst = 0;
            intr = u32::MAX;
        }
        r
    }

    /// The PMC non-stall bits to enable.
    pub fn nonstall_mask(&self) -> u32 {
        let mut m = if self.gr_bit < 32 {
            1 << self.gr_bit
        } else {
            0
        };
        for &b in self.ce_bit.iter() {
            if b < 32 {
                m |= 1 << b;
            }
        }
        m
    }

    /// The PMC stall bit of GR (0 when not decoded).
    pub fn gr_stall_mask(&self) -> u32 {
        if self.gr_bit < 32 {
            1 << self.gr_bit
        } else {
            0
        }
    }

    /// The PMC stall bits to service from the IRQ thread: the GR bit decoded from PTOP and the
    /// fixed PFIFO bit (`NV_PMC_INTR_0_PFIFO`). PFIFO reports PBDMA device-method traps
    /// (`NV_PPBDMA_INTR_0_DEVICE`), which stall a GL channel until the host clears the
    /// `NV_PPBDMA_METHOD` slots.
    pub fn stall_mask(&self) -> u32 {
        self.gr_stall_mask() | PFIFO_STALL_BIT
    }
}

/// What one top half found and did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Top {
    /// Something of ours was handled or masked: the interrupt was this GPU's.
    pub claimed: bool,
    /// Event slots whose non-stall source was cleared.
    pub slots: u32,
    /// Non-stall PMC bits masked now because the source register showed nothing.
    pub stuck: u32,
    /// Our PGRAPH stall bit fired and was masked; the thread services it and enables it again.
    pub stall: bool,
    /// Enabled stall bits that are not ours and were left enabled for their owner.
    pub foreign: u32,
}

/// Hard IRQ. Reads both trees, clears the non-stall sources of the bits in `nonstall_mask`,
/// masks what it cannot clear and masks our stall bits for the thread to service. Enabled stall
/// bits that are not ours are left enabled for their owner (for example the Pascal replayable
/// fault source), only recorded in [`Top::foreign`]: this handler neither services them nor owns
/// their enables. Does not re-arm the MSI; the caller does, after this.
pub fn top(io: &mut impl Bar0, routing: &Routing, nonstall_mask: u32, stall_mask: u32) -> Top {
    let mut t = Top::default();
    let stall = io.rd(PMC_INTR_STALL);
    let en0 = io.rd(PMC_INTR_EN_STALL);
    let raw = io.rd(PMC_INTR_NONSTALL);
    if stall == u32::MAX || raw == u32::MAX {
        return t; // the GPU is gone
    }
    if stall_mask != 0 && stall & stall_mask != 0 {
        io.wr(PMC_INTR_EN_CLEAR_STALL, stall_mask);
        t.stall = true;
        t.claimed = true;
    }
    if en0 != u32::MAX {
        let foreign = stall & en0 & !stall_mask;
        if foreign != 0 {
            t.foreign = foreign;
        }
    }
    let p = raw & nonstall_mask;
    if p == 0 {
        return t;
    }
    t.claimed = true;
    if routing.gr_bit < 32 && p & (1 << routing.gr_bit) != 0 {
        let s = io.rd(GR_NONSTALL_STATUS);
        if s != u32::MAX && s & NONSTALL_BIT != 0 {
            io.wr(GR_NONSTALL_STATUS, NONSTALL_BIT);
            t.slots |= 1 << SLOT_GR0;
        } else {
            t.stuck |= 1 << routing.gr_bit;
        }
    }
    for (i, &b) in routing.ce_bit.iter().enumerate() {
        if b >= 32 || p & (1 << b) == 0 {
            continue;
        }
        let r = CE_INTR_STATUS + CE_STRIDE * i as u32;
        let s = io.rd(r);
        if s != u32::MAX && s & NONSTALL_BIT != 0 {
            io.wr(r, NONSTALL_BIT);
            t.slots |= 1 << slot_of_lce(i);
        } else {
            t.stuck |= 1 << b;
        }
    }
    // A bit shared by GR and an LCE that one of them cleared is not stuck.
    let cleared = routing_bits_of_slots(routing, t.slots);
    t.stuck &= !cleared;
    if t.stuck != 0 {
        io.wr(PMC_INTR_EN_CLEAR_NONSTALL, t.stuck);
    }
    t
}

fn routing_bits_of_slots(routing: &Routing, slots: u32) -> u32 {
    let mut m = 0;
    if slots & (1 << SLOT_GR0) != 0 && routing.gr_bit < 32 {
        m |= 1 << routing.gr_bit;
    }
    for (i, &b) in routing.ce_bit.iter().enumerate() {
        if b < 32 && slots & (1 << slot_of_lce(i)) != 0 {
            m |= 1 << b;
        }
    }
    m
}

/// What [`service_and_rearm`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rearm {
    /// The stall bit is enabled again and was not pending after the enable.
    pub enabled: bool,
    /// Services run.
    pub services: u32,
    /// Times the bit was pending again after a service or after the enable.
    pub races: u32,
}

/// IRQ thread (or `MC_SERVICE_INTERRUPTS`), with the RM API node lock held, while our PGRAPH
/// stall bit is masked: runs `service`, then enables `stall_mask` again so that the next trap
/// raises an interrupt.
///
/// GR resumes as soon as a software-method trap is acknowledged, so the next trap can arrive
/// after `service` has seen 0x400100 clear and before the enable. Such a trap is pending while
/// masked and raises no interrupt; it must not be left there, or the stall service is off for
/// good and every later trap waits for libcuda's 1 s `MC_SERVICE_INTERRUPTS`. So:
/// - service, then read `NV_PMC_INTR(0)`; pending again: service again;
/// - not pending: enable, read again; pending now (the trap raced the enable): mask again and
///   service again, so the outcome does not depend on whether the enable of a pending bit sends
///   an MSI;
/// - at most `rounds` services; then the bit is left masked (`enabled == false`).
///
/// A GPU that reads all ones counts as not pending (nothing more to do for it).
pub fn service_and_rearm<B: Bar0>(
    io: &mut B,
    stall_mask: u32,
    rounds: u32,
    mut service: impl FnMut(&mut B),
) -> Rearm {
    let mut r = Rearm::default();
    if stall_mask == 0 {
        return r;
    }
    while !r.enabled && r.services < rounds {
        service(io);
        service_and_rearm_after_service(io, stall_mask, &mut r);
    }
    r
}

/// One step of [`service_and_rearm`] after the `service` call: counts it, reads
/// `NV_PMC_INTR(0)`, and either leaves the bit masked (pending again, a race to service
/// again), enables it (`enabled = true` when still clear after the write) or takes it back
/// and counts another race. Split out so the caller may run the service under the RM API
/// node lock outside its interrupt-state spinlock and only this register part inside it.
pub fn service_and_rearm_after_service<B: Bar0>(io: &mut B, stall_mask: u32, r: &mut Rearm) {
    if stall_mask == 0 {
        return;
    }
    r.services += 1;
    let p = io.rd(PMC_INTR_STALL);
    if p != u32::MAX && p & stall_mask != 0 {
        r.races += 1;
        return;
    }
    io.wr(PMC_INTR_EN_SET_STALL, stall_mask);
    let p = io.rd(PMC_INTR_STALL);
    if p == u32::MAX || p & stall_mask == 0 {
        r.enabled = true;
        return;
    }
    io.wr(PMC_INTR_EN_CLEAR_STALL, stall_mask);
    r.races += 1;
}

/// `note::FIRST_PARK`.
pub fn pack_first_park(services: u64, lock_busy: bool) -> u32 {
    (services.min(0xffff) as u32) | u32::from(lock_busy) << 16
}

/// `note::KICK`: milliseconds from the park at `since_ns` to `now_ns` (saturating). 0 when no
/// park time was taken or the clock went backwards.
pub fn parked_ms(since_ns: u64, now_ns: u64) -> u32 {
    if since_ns == 0 || now_ns < since_ns {
        return 0;
    }
    u32::try_from((now_ns - since_ns) / 1_000_000).unwrap_or(u32::MAX)
}

/// One note taken against [`EVERY_NOTE_CAP`]: the new count, or `None` once the cap is reached
/// (for `fetch_update`, so the count never wraps).
pub fn note_take(taken: u32) -> Option<u32> {
    (taken < EVERY_NOTE_CAP).then(|| taken + 1)
}

/// One event counted against a rate window of `window_ns`. Returns the new window start and
/// count and whether more than `limit` events fell into the window.
pub fn rate_tick(start: u64, count: u32, now: u64, window_ns: u64, limit: u32) -> (u64, u32, bool) {
    if count == 0 || now < start || now - start >= window_ns {
        return (now, 1, false);
    }
    let count = count.saturating_add(1);
    (start, count, count > limit)
}

/// One interrupt counted against the storm window ([`STORM_LIMIT`] per [`STORM_WINDOW_NS`]).
pub fn storm_tick(start: u64, count: u32, now: u64) -> (u64, u32, bool) {
    rate_tick(start, count, now, STORM_WINDOW_NS, STORM_LIMIT)
}

/// One PGRAPH stall service counted against its own window ([`STALL_LIMIT`] per
/// [`STORM_WINDOW_NS`]). A GR interrupt the service clears but that comes straight back would
/// otherwise loop at IRQ-thread speed below the interrupt storm limit.
pub fn stall_tick(start: u64, count: u32, now: u64) -> (u64, u32, bool) {
    rate_tick(start, count, now, STORM_WINDOW_NS, STALL_LIMIT)
}

/// `note::SOURCE_ENABLES`: GR `0x400124` and LCE0..2 `0x10440c`, low byte each.
pub fn pack_source_enables(gr: u32, ce: [u32; 3]) -> u32 {
    (gr & 0xff) | (ce[0] & 0xff) << 8 | (ce[1] & 0xff) << 16 | (ce[2] & 0xff) << 24
}

/// `note::SEEN`.
pub fn pack_seen(slots: u32, registered: u32) -> u32 {
    (slots & 0xffff) | registered.min(0xffff) << 16
}

#[cfg(test)]
#[path = "gp100_nonstall_tests.rs"]
mod tests;
