//! GK104 (Kepler) PGRAPH, FECS/GPCCS, and golden GR context initialization.
//!
//! Offline clean-room module — nothing calls it yet, and Kepler runtime admission
//! remains fail-closed (`-EOPNOTSUPP`).
//!
//! Uses the open-source MIT-licensed `nouveau` `hubgk104`/`gpcgk104` Falcon
//! context-switch microcode (`gk104_gr_data.rs`; GK104 FECS/GPCCS are unsecured
//! Falcons requiring no ACR/WPR) and programs GK104 PGRAPH non-context and
//! golden-context state. Reuses [`super::gr_golden::Io`], register constants,
//! and [`super::bar0_poll`] so detached-device / PRI-fault reads
//! fail closed instead of misinterpreting `0xffff_ffff` or `0xbadf_xxxx`.

use nv_rs_abi::NvStatus;

use crate::rmapi::status::INVALID_STATE;

use super::bar0_poll::{checked, is_pri_fault_word, Wait, WaitError};
use super::gk104_gr_data::{
    GrInitEntry, GrMthdEntry, GK104_FECS_CODE, GK104_FECS_DATA, GK104_GPCCS_CODE, GK104_GPCCS_DATA,
    GK104_GRCTX_GPC_0, GK104_GRCTX_GPC_1, GK104_GRCTX_HUB, GK104_GRCTX_ICMD, GK104_GRCTX_MTHD,
    GK104_GRCTX_PPC, GK104_GRCTX_TPC, GK104_GRCTX_ZCULL, GK104_GR_MMIO,
};
use super::gr_golden::{
    inst_block_word_vidmem, Io, CWD_FS, CWD_GPC_TPC_ID_BASE, FECS_CTXSW_RESET_CTL, FECS_MAILBOX0,
    FECS_MAILBOX0_CLEAR, FECS_METHOD_DATA, FECS_METHOD_PUSH, FE_BUNDLE_ADDR, FE_BUNDLE_CONFIG,
    FE_BUNDLE_DATA, FE_CTXSW_HALT_REG, FE_CTXSW_USER_STATE, FE_METHOD_ADDR, FE_METHOD_DATA,
    GPCS_GCC_RM_PAGEPOOL, GPCS_GCC_RM_PAGEPOOL_BASE, GPC_STRIDE, GPC_UNICAST_BASE, GR_CUR_CTX,
    GR_STATUS, PD_GPC_TPC_ID_BASE, PMC_ENABLE, PMC_ENABLE_GR, PPC_IN_GPC_BASE, PPC_STRIDE,
    SCC_RM_BUNDLE_CB_BASE, SCC_RM_BUNDLE_CB_SIZE, SCC_RM_PAGEPOOL, SCC_RM_PAGEPOOL_BASE, TIMEOUT,
    TPC_IN_GPC_BASE, TPC_STRIDE,
};
use super::legacy_hal::pre_gsp_boot::{FECS_FALCON_BASE, GPCCS_FALCON_BASE};

const MAX_GPC: usize = 8;
const MAX_TPC: usize = 32;

/// GK104 global GR buffer sizes.
pub const GK104_BUNDLE_SIZE: u32 = 0x3000;
pub const GK104_PAGEPOOL_SIZE: u32 = 0x8000;
const GK104_BUNDLE_MIN_GPM_FIFO_DEPTH: u32 = 0x180;
const GK104_BUNDLE_TOKEN_LIMIT: u32 = 0x600;
const GK104_ATTRIB_NR_MAX: u32 = 0x324;
const GK104_ATTRIB_NR: u32 = 0x218;
const GK104_ALPHA_NR_MAX: u32 = 0x7ff;
const GK104_ALPHA_NR: u32 = 0x648;

/// SM exception report mask (broadcast to every GPC/TPC); part of the GR context.
/// Programmed to `0x0000_1f8f` by `GK104_GRCTX_TPC` (MIT-licensed `nouveau` `ctxgk104.c`).
pub const SM_ESR_REPORT_MASK: u32 = 0x41_9eac;

/// Reads `reg` and refuses PRI/bus-error words with `INVALID_STATE`.
fn read_checked<I: Io>(io: &mut I, reg: u32) -> Result<u32, NvStatus> {
    checked(io.read32(reg)).map_err(|_| INVALID_STATE)
}

#[inline]
fn mask32<I: Io>(io: &mut I, reg: u32, mask: u32, val: u32) -> Result<u32, NvStatus> {
    let old = read_checked(io, reg)?;
    io.write32(reg, (old & !mask) | (val & mask));
    Ok(old)
}

fn poll_mask_eq<I: Io>(
    io: &mut I,
    reg: u32,
    mask: u32,
    expect: u32,
    iters: u32,
) -> Result<(), NvStatus> {
    if iters == 0 {
        return Err(TIMEOUT);
    }
    Wait {
        tries: iters,
        step_us: 10,
    }
    .until(
        io,
        |io| checked(io.read32(reg)),
        |io, us| io.delay_us(us),
        |val| (val & mask) == expect,
    )
    .map(|_| ())
    .map_err(|err| match err {
        WaitError::TimeOver(_) => TIMEOUT,
        WaitError::ReadFailed(_) | WaitError::GpuGone => INVALID_STATE,
        WaitError::Status(status) => status,
    })
}

#[inline]
const fn gpc_bcast(r: u32) -> u32 {
    0x41_8000 + r
}

#[inline]
const fn gpc_unit(gpc: usize, r: u32) -> u32 {
    GPC_UNICAST_BASE + (gpc as u32) * GPC_STRIDE + r
}

#[inline]
const fn ppc_unit(gpc: usize, ppc: usize, r: u32) -> u32 {
    GPC_UNICAST_BASE + PPC_IN_GPC_BASE + (gpc as u32) * GPC_STRIDE + (ppc as u32) * PPC_STRIDE + r
}

#[inline]
const fn tpc_unit(gpc: usize, tpc: usize, r: u32) -> u32 {
    GPC_UNICAST_BASE + TPC_IN_GPC_BASE + (gpc as u32) * GPC_STRIDE + (tpc as u32) * TPC_STRIDE + r
}

#[inline]
const fn rop_unit(rop: usize, r: u32) -> u32 {
    0x41_0000 + (rop as u32) * 0x400 + r
}

/// Probed GK104 GPC/TPC/PPC/ROP topology and tile/SM mappings.
#[derive(Clone, Copy, Debug)]
pub struct Gk104GrTopology {
    pub gpc_nr: usize,
    pub rop_nr: usize,
    pub tpc_max: usize,
    pub tpc_total: usize,
    pub tpc_nr: [u8; MAX_GPC],
    pub ppc_mask: [u8; MAX_GPC],
    pub ppc_tpc_mask: [u8; MAX_GPC],
    pub ppc_tpc_nr: [u8; MAX_GPC],
    pub screen_tile_row_offset: u8,
    pub tile: [u8; MAX_TPC],
    pub sm_gpc: [u8; MAX_TPC],
    pub sm_tpc: [u8; MAX_TPC],
    pub sm_nr: usize,
}

impl Gk104GrTopology {
    /// Empty zeroed topology suitable for in-place `probe_into`.
    pub const fn empty() -> Self {
        Self {
            gpc_nr: 0,
            rop_nr: 0,
            tpc_max: 0,
            tpc_total: 0,
            tpc_nr: [0; MAX_GPC],
            ppc_mask: [0; MAX_GPC],
            ppc_tpc_mask: [0; MAX_GPC],
            ppc_tpc_nr: [0; MAX_GPC],
            screen_tile_row_offset: 3,
            tile: [0xff; MAX_TPC],
            sm_gpc: [0; MAX_TPC],
            sm_tpc: [0; MAX_TPC],
            sm_nr: 0,
        }
    }

    /// Required attribute circular buffer size in bytes for this topology.
    pub const fn attrib_cb_size(&self) -> u32 {
        0x20 * (GK104_ATTRIB_NR_MAX + GK104_ALPHA_NR_MAX) * (self.tpc_total as u32)
    }

    /// Probes GK104 GPC/TPC/PPC/ROP counts from BAR0 in-place and computes tile + SM tables.
    pub fn probe_into<I: Io>(&mut self, io: &mut I) -> Result<(), NvStatus> {
        let cfg = read_checked(io, 0x40_9604)?;
        let rop_nr = (((cfg & 0x001f_0000) >> 16) as usize).min(MAX_GPC);
        let gpc_nr = (cfg & 0x0000_001f) as usize;
        if gpc_nr == 0 || gpc_nr > MAX_GPC {
            return Err(INVALID_STATE);
        }

        let mut probed = Self::empty();
        probed.gpc_nr = gpc_nr;
        probed.rop_nr = rop_nr;

        for gpc in 0..gpc_nr {
            let tpc_reg = read_checked(io, gpc_unit(gpc, 0x2608))?;
            let tpc = (tpc_reg & 0x1f) as usize;
            if tpc > 8 {
                return Err(INVALID_STATE);
            }
            probed.tpc_nr[gpc] = tpc as u8;
            if tpc > probed.tpc_max {
                probed.tpc_max = tpc;
            }
            probed.tpc_total += tpc;

            // GK104 has ppc_nr = 1 per GPC. Refuse registers whose PPC TPC mask
            // disagrees with the GPC TPC count so attrib_cb_size() and alpha/beta
            // allocation stay consistent.
            let ppc_reg = read_checked(io, gpc_unit(gpc, 0x0c30))?;
            let mask = (ppc_reg & 0xff) as u8;
            let mask_tpcs = mask.count_ones() as usize;
            if mask_tpcs != tpc {
                return Err(INVALID_STATE);
            }
            if tpc > 0 {
                probed.ppc_mask[gpc] = 1;
                probed.ppc_tpc_mask[gpc] = mask;
                probed.ppc_tpc_nr[gpc] = tpc as u8;
            }
        }

        if probed.tpc_total == 0 || probed.tpc_total >= MAX_TPC {
            return Err(INVALID_STATE);
        }

        probed.compute_tiles();
        probed.compute_sm_ids();
        *self = probed;
        Ok(())
    }

    fn compute_tiles(&mut self) {
        const PRIMES: [u8; 17] = [
            3, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37, 41, 43, 47, 53, 59, 61,
        ];
        self.screen_tile_row_offset = match self.tpc_total {
            15 => 6,
            14 => 5,
            13 => 2,
            11 => 7,
            10 => 6,
            7 | 5 => 1,
            3 => 2,
            2 | 1 => 1,
            t => {
                let mut off = 3u8;
                for &p in &PRIMES {
                    if !t.is_multiple_of(usize::from(p)) {
                        off = p;
                        break;
                    }
                }
                off
            }
        };

        let mut gpc_map = [0u8; MAX_GPC];
        for (i, slot) in gpc_map.iter_mut().enumerate().take(self.gpc_nr) {
            *slot = i as u8;
        }
        let mut sorted = false;
        while !sorted {
            sorted = true;
            for i in 0..self.gpc_nr.saturating_sub(1) {
                let a = usize::from(gpc_map[i]);
                let b = usize::from(gpc_map[i + 1]);
                if self.tpc_nr[b] > self.tpc_nr[a] {
                    gpc_map.swap(i, i + 1);
                    sorted = false;
                }
            }
        }

        let mul_factor = if (self.gpc_nr * self.tpc_max) & 1 != 0 {
            2i32
        } else {
            1i32
        };
        let comm_denom = (self.gpc_nr * self.tpc_max) as i32 * mul_factor;
        let mut init_frac = [0i32; MAX_GPC];
        let mut run_err = [0i32; MAX_GPC];
        for i in 0..self.gpc_nr {
            let mapped = usize::from(gpc_map[i]);
            init_frac[i] = i32::from(self.tpc_nr[mapped]) * (self.gpc_nr as i32) * mul_factor;
            let init_err = (i as i32) * (self.tpc_max as i32) * mul_factor - comm_denom / 2;
            run_err[i] = init_frac[i] + init_err;
        }

        let mut out = 0usize;
        while out < self.tpc_total {
            for j in 0..self.gpc_nr {
                if out >= self.tpc_total {
                    break;
                }
                if run_err[j] * 2 >= comm_denom {
                    self.tile[out] = gpc_map[j];
                    out += 1;
                    run_err[j] += init_frac[j] - comm_denom;
                } else {
                    run_err[j] += init_frac[j];
                }
            }
        }
    }

    fn compute_sm_ids(&mut self) {
        self.sm_nr = 0;
        for tpc in 0..self.tpc_max {
            for gpc in 0..self.gpc_nr {
                if tpc < usize::from(self.tpc_nr[gpc]) && self.sm_nr < MAX_TPC {
                    self.sm_gpc[self.sm_nr] = gpc as u8;
                    self.sm_tpc[self.sm_nr] = tpc as u8;
                    self.sm_nr += 1;
                }
            }
        }
    }
}

/// GR idle per the shared `gr_golden` core check (`0x409b00` bit 31 and `0x40060c` bit 0).
/// The shared check also reads `0x400700` (`GR_STATUS`), but only to refuse PRI-fault words;
/// its idle decision does not use that word. Any non-OK result is reported as a timeout.
fn wait_gr_idle<I: Io>(io: &mut I) -> Result<(), NvStatus> {
    if super::gr_golden::wait_gr_idle(io) == NvStatus::OK {
        Ok(())
    } else {
        Err(TIMEOUT)
    }
}

fn write_mmio_table<I: Io>(io: &mut I, entries: &[GrInitEntry]) {
    for e in entries {
        let mut addr = e.addr;
        for _ in 0..e.count {
            io.write32(addr, e.data);
            addr = addr.wrapping_add(u32::from(e.pitch));
        }
    }
}

fn write_icmd_table<I: Io>(io: &mut I, entries: &[GrInitEntry]) -> Result<(), NvStatus> {
    io.write32(FE_BUNDLE_CONFIG, 0x8000_0000);
    let mut last_data = 0u32;
    let mut first = true;
    for e in entries {
        if first || last_data != e.data {
            io.write32(FE_BUNDLE_DATA, e.data);
            last_data = e.data;
            first = false;
        }
        let mut addr = e.addr;
        for _ in 0..e.count {
            io.write32(FE_BUNDLE_ADDR, addr);
            let step = if (addr & 0xffff) == 0xe100 {
                wait_gr_idle(io).and_then(|()| poll_mask_eq(io, GR_STATUS, 0x4, 0, 100_000))
            } else {
                poll_mask_eq(io, GR_STATUS, 0x4, 0, 100_000)
            };
            if let Err(err) = step {
                io.write32(FE_BUNDLE_CONFIG, 0);
                return Err(err);
            }
            addr = addr.wrapping_add(u32::from(e.pitch));
        }
    }
    io.write32(FE_BUNDLE_CONFIG, 0);
    Ok(())
}

fn write_mthd_table<I: Io>(io: &mut I, entries: &[GrMthdEntry]) {
    let mut last_data = 0u32;
    let mut first = true;
    for e in entries {
        let ctrl = 0x8000_0000 | u32::from(e.subc);
        if first || last_data != e.data {
            io.write32(FE_METHOD_DATA, e.data);
            last_data = e.data;
            first = false;
        }
        let mut addr = u32::from(e.addr);
        for _ in 0..e.count {
            io.write32(FE_METHOD_ADDR, ctrl | (addr << 14));
            addr = addr.wrapping_add(u32::from(e.pitch));
        }
    }
}

// Local unsecured Falcon PIO helpers over `gr_golden::Io`: existing IMEM/DMEM
// loaders in `gv11b_acr`, `nvdec_hs_run`, and `gp100_cold_devinit_pio` are
// module-private and bound to `RegisterIo` or chip-specific error types.
fn falcon_load_dmem<I: Io>(io: &mut I, base: u32, data: &[u32]) {
    io.write32(base + 0x1c0, 0x0100_0000);
    for &w in data {
        io.write32(base + 0x1c4, w);
    }
}

fn falcon_load_imem<I: Io>(io: &mut I, base: u32, code: &[u32]) {
    io.write32(base + 0x180, 0x0100_0000);
    for (i, &w) in code.iter().enumerate() {
        if (i & 0x3f) == 0 {
            io.write32(base + 0x188, (i / 64) as u32);
        }
        io.write32(base + 0x184, w);
    }
}

fn init_csdata<I: Io>(
    io: &mut I,
    entries: &[GrInitEntry],
    falcon: u32,
    starstar: u32,
    base: u32,
) -> Result<(), NvStatus> {
    io.write32(falcon + 0x1c0, 0x0200_0000 + starstar);
    let mut star = io.read32(falcon + 0x1c4);
    let temp = io.read32(falcon + 0x1c4);
    if is_pri_fault_word(star) || is_pri_fault_word(temp) {
        return Err(INVALID_STATE);
    }
    if temp > star {
        star = temp;
    }
    let ctl = 0x0100_0000u32.checked_add(star).ok_or(INVALID_STATE)?;
    io.write32(falcon + 0x1c0, ctl);

    let mut addr = u32::MAX;
    let mut prev = u32::MAX;
    let mut xfer = 0u32;

    for e in entries {
        let mut head = e.addr.wrapping_sub(base);
        let tail = head.wrapping_add(u32::from(e.count) * u32::from(e.pitch));
        while head < tail {
            if head != prev.wrapping_add(4) || xfer >= 32 {
                if xfer != 0 {
                    let data = ((xfer - 1) << 26) | addr;
                    io.write32(falcon + 0x1c4, data);
                    star = star.wrapping_add(4);
                }
                addr = head;
                xfer = 0;
            }
            prev = head;
            xfer += 1;
            head = head.wrapping_add(u32::from(e.pitch));
        }
    }

    if xfer != 0 {
        io.write32(falcon + 0x1c4, ((xfer - 1) << 26) | addr);
    }
    io.write32(falcon + 0x1c0, 0x0100_0004 + starstar);
    io.write32(falcon + 0x1c4, star.wrapping_add(4));
    Ok(())
}

/// Resets and initializes GK104 PGRAPH, loads `hubgk104`/`gpcgk104` microcode into FECS/GPCCS,
/// starts FECS, populates `topo`, and returns the hardware context size in bytes.
pub fn init_pgraph_and_fecs<I: Io>(
    io: &mut I,
    dummy_vram_phys: u64,
    topo: &mut Gk104GrTopology,
) -> Result<u32, NvStatus> {
    if dummy_vram_phys == 0 || dummy_vram_phys & 0xff != 0 || dummy_vram_phys >> 40 != 0 {
        return Err(NvStatus::INVALID_ARGUMENT);
    }

    // 1. Pulse PGRAPH reset via NV_PMC_ENABLE bit 12 so PGRAPH/FECS/GPCCS start clean.
    mask32(io, PMC_ENABLE, PMC_ENABLE_GR, 0)?;
    let _ = io.read32(PMC_ENABLE);
    io.delay_us(100);
    mask32(io, PMC_ENABLE, PMC_ENABLE_GR, PMC_ENABLE_GR)?;
    let _ = io.read32(PMC_ENABLE);
    io.delay_us(100);

    topo.probe_into(io)?;

    // 2. Disable GRFIFO during non-context init.
    mask32(io, 0x40_0500, 0x0001_0001, 0)?;

    // 3. Init GPC MMU (`gf100_gr_init_gpc_mmu`).
    let mmu_cfg = read_checked(io, 0x10_0c80)? & 1;
    io.write32(0x41_8880, mmu_cfg);
    io.write32(0x41_88a4, 0x0300_0000);
    io.write32(0x41_8888, 0);
    io.write32(0x41_888c, 0);
    io.write32(0x41_8890, 0);
    io.write32(0x41_8894, 0);
    let dummy_hi = (dummy_vram_phys >> 8) as u32;
    io.write32(0x41_88b4, dummy_hi);
    io.write32(0x41_88b8, dummy_hi);

    // 4. Static non-context MMIO init (`gk104_gr_pack_mmio`).
    write_mmio_table(io, GK104_GR_MMIO);
    wait_gr_idle(io)?;

    // 5. VSC stream master, ZCULL, active LTCs, active FBPs.
    io.write32(gpc_unit(0, 0x3018), 1);
    init_zcull(io, topo);
    let active_ltcs = read_checked(io, 0x10_0800)?;
    io.write32(gpc_bcast(0x08ac), active_ltcs);
    let fbp_count = read_checked(io, 0x12_0074)?;
    mask32(io, 0x40_8850, 0xf, fbp_count)?;
    mask32(io, 0x40_8958, 0xf, fbp_count)?;

    // 6. Enable GRFIFO and clear/enable PGRAPH exceptions (including FECS_ERROR bit 19 so
    // the PGRAPH IRQ handler acknowledges `hubgk104` firmware-method traps via `0x409c20`
    // + `0x400100` and unstalls GRFIFO).
    io.write32(0x40_0500, 0x0001_0001);
    io.write32(0x40_0100, u32::MAX);
    io.write32(0x40_013c, u32::MAX);
    io.write32(0x40_0124, 2);

    io.write32(0x40_9ffc, 0);
    io.write32(0x40_9c14, 0x0000_3e3e);
    // Enable FECS watchdog/error interrupts and bit 0 (`INTR_UP_SET` from `hubgk104`
    // `E_BAD_FWMTHD`, matching `nouveau` `gr/gk104.c` `gk104_gr_init_fecs_exceptions`).
    io.write32(0x40_9c24, 0x000f_0001);

    io.write32(0x40_4000, 0xc000_0000);
    io.write32(0x40_4600, 0xc000_0000);
    io.write32(0x40_8030, 0xc000_0000);
    io.write32(0x40_6018, 0xc000_0000);
    io.write32(0x40_4490, 0xc000_0000);
    io.write32(0x40_7020, 0x4000_0000);
    io.write32(0x40_5840, 0xc000_0000);
    io.write32(0x40_5844, 0x00ff_ffff);

    mask32(io, 0x41_9cc0, 0x8, 0x8)?;
    for (gpc, &tpc_count) in topo.tpc_nr.iter().enumerate().take(topo.gpc_nr) {
        for tpc in 0..usize::from(tpc_count) {
            io.write32(tpc_unit(gpc, tpc, 0x48c), 0xc000_0000);
        }
    }
    mask32(io, 0x41_9eb4, 0x1000, 0x1000)?;

    for gpc in 0..topo.gpc_nr {
        if topo.ppc_mask[gpc] & 1 != 0 {
            io.write32(ppc_unit(gpc, 0, 0x038), 0xc000_0000);
        }
        io.write32(gpc_unit(gpc, 0x0420), 0xc000_0000);
        io.write32(gpc_unit(gpc, 0x0900), 0xc000_0000);
        io.write32(gpc_unit(gpc, 0x1028), 0xc000_0000);
        io.write32(gpc_unit(gpc, 0x0824), 0xc000_0000);
        for tpc in 0..usize::from(topo.tpc_nr[gpc]) {
            io.write32(tpc_unit(gpc, tpc, 0x508), u32::MAX);
            io.write32(tpc_unit(gpc, tpc, 0x50c), u32::MAX);
            io.write32(tpc_unit(gpc, tpc, 0x224), 0xc000_0000);
            io.write32(tpc_unit(gpc, tpc, 0x084), 0xc000_0000);
            io.write32(tpc_unit(gpc, tpc, 0x644), 0x001f_fffe);
            io.write32(tpc_unit(gpc, tpc, 0x64c), 0x0000_000f);
        }
        io.write32(gpc_unit(gpc, 0x2c90), u32::MAX);
        io.write32(gpc_unit(gpc, 0x2c94), u32::MAX);
    }

    for rop in 0..topo.rop_nr {
        io.write32(rop_unit(rop, 0x144), 0x4000_0000);
        io.write32(rop_unit(rop, 0x070), 0x4000_0000);
        io.write32(rop_unit(rop, 0x204), u32::MAX);
        io.write32(rop_unit(rop, 0x208), u32::MAX);
    }

    io.write32(0x40_0108, u32::MAX);
    io.write32(0x40_0138, u32::MAX);
    io.write32(0x40_0118, u32::MAX);
    io.write32(0x40_0130, u32::MAX);
    io.write32(0x40_011c, u32::MAX);
    io.write32(0x40_0134, u32::MAX);
    io.write32(0x40_0054, 0x34ce_3464);

    // 7. Load `hubgk104` (FECS) and `gpcgk104` (GPCCS) microcode + csdata lists.
    io.write32(0x00_0260, 0);
    falcon_load_dmem(io, FECS_FALCON_BASE, GK104_FECS_DATA);
    falcon_load_imem(io, FECS_FALCON_BASE, GK104_FECS_CODE);
    falcon_load_dmem(io, GPCCS_FALCON_BASE, GK104_GPCCS_DATA);
    falcon_load_imem(io, GPCCS_FALCON_BASE, GK104_GPCCS_CODE);
    io.write32(0x00_0260, 1);

    init_csdata(io, GK104_GRCTX_HUB, FECS_FALCON_BASE, 0x000, 0x00_0000)?;
    init_csdata(io, GK104_GRCTX_GPC_0, GPCCS_FALCON_BASE, 0x000, 0x41_8000)?;
    init_csdata(io, GK104_GRCTX_GPC_1, GPCCS_FALCON_BASE, 0x000, 0x41_8000)?;
    init_csdata(io, GK104_GRCTX_TPC, GPCCS_FALCON_BASE, 0x004, 0x41_9800)?;
    init_csdata(io, GK104_GRCTX_PPC, GPCCS_FALCON_BASE, 0x008, 0x41_be00)?;

    // 8. Start FECS (`0x40910c = 0`, `0x409100 = 2`) and wait for `FECS_MAILBOX0` bit 31.
    io.write32(0x40_910c, 0);
    io.write32(0x40_9100, 2);
    poll_mask_eq(io, FECS_MAILBOX0, 0x8000_0000, 0x8000_0000, 200_000)?;

    let ctx_size = read_checked(io, 0x40_9804)?;
    if !(0x1000..=0x40_0000).contains(&ctx_size) {
        return Err(INVALID_STATE);
    }

    Ok(ctx_size)
}

fn init_zcull<I: Io>(io: &mut I, topo: &Gk104GrTopology) {
    let magic_gpc918 = 0x0080_0000u32.div_ceil(topo.tpc_total as u32);
    let tile_nr = topo.tpc_total.div_ceil(32) * 32;
    let mut bank = [0u8; MAX_GPC];

    let mut i = 0usize;
    while i < tile_nr {
        let mut data = 0u32;
        for j in 0..8 {
            if i + j < topo.tpc_total {
                let g = usize::from(topo.tile[i + j]);
                if g < MAX_GPC {
                    data |= u32::from(bank[g]) << (j * 4);
                    bank[g] = bank[g].wrapping_add(1);
                }
            }
        }
        io.write32(gpc_bcast(0x0980 + ((i / 8) as u32) * 4), data);
        i += 8;
    }

    for gpc in 0..topo.gpc_nr {
        io.write32(
            gpc_unit(gpc, 0x0914),
            (u32::from(topo.screen_tile_row_offset) << 8) | u32::from(topo.tpc_nr[gpc]),
        );
        io.write32(gpc_unit(gpc, 0x0910), 0x0004_0000 | (topo.tpc_total as u32));
        io.write32(gpc_unit(gpc, 0x0918), magic_gpc918);
    }
    io.write32(gpc_bcast(0x3fd4), magic_gpc918);
}

/// Failure details from [`generate_golden_context`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GoldenContextError {
    /// Primary failure status from the golden context sequence.
    pub status: NvStatus,
    /// True when FECS may have made the scratch channel current and cleanup
    /// could not confirm that the scratch context was unloaded and GR is idle.
    /// Callers must quiesce/reset GR before releasing scratch state.
    pub unload_failed: bool,
}

/// What the golden sequence has changed so far, so a failure can put it back.
#[derive(Default)]
struct GoldenProgress {
    /// FECS may have made the scratch channel current, so it must be retired on failure.
    bound: bool,
    /// FECS acknowledged the scratch bind through the mailbox.
    bind_confirmed: bool,
    /// HALT value that was read and cleared, written back on failure.
    halt: Option<u32>,
}

fn validate_golden_addrs(
    inst_phys: u64,
    bundle_va: u64,
    pagepool_va: u64,
    attrib_va: u64,
) -> Result<(), NvStatus> {
    if inst_phys == 0
        || inst_phys & 0xfff != 0
        || inst_phys >> 40 != 0
        || bundle_va == 0
        || bundle_va & 0xff != 0
        || bundle_va >> 40 != 0
        || pagepool_va == 0
        || pagepool_va & 0xff != 0
        || pagepool_va >> 40 != 0
        || attrib_va == 0
        || attrib_va & 0xfff != 0
        || attrib_va >> 40 != 0
    {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    Ok(())
}

/// Attempts to unload a bound GK104 `hubgk104` scratch channel context and confirms
/// that `GR_CUR_CTX` bit 31 is clear (and not a PRI fault word) and GR is idle.
fn retire_scratch_context<I: Io>(io: &mut I) -> bool {
    if mask32(io, 0x40_9b04, 0x8000_0000, 0).is_err() {
        return false;
    }
    io.write32(FECS_FALCON_BASE, 0x100);
    let poll_ok = poll_mask_eq(io, GR_CUR_CTX, 0x8000_0000, 0, 200_000).is_ok();
    let cur = io.read32(GR_CUR_CTX);
    let retired = !is_pri_fault_word(cur) && (cur & 0x8000_0000) == 0;
    let idle_ok = wait_gr_idle(io).is_ok();
    poll_ok && retired && idle_ok
}

fn validate_topology(topo: &Gk104GrTopology) -> Result<(), NvStatus> {
    if topo.gpc_nr == 0 || topo.gpc_nr > MAX_GPC {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    if topo.tpc_total == 0 || topo.tpc_total >= MAX_TPC {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let mut sum_tpc = 0usize;
    for gpc in 0..topo.gpc_nr {
        let tpc = usize::from(topo.tpc_nr[gpc]);
        if tpc > 8 {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        if usize::from(topo.ppc_tpc_nr[gpc]) != tpc {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        if topo.ppc_tpc_mask[gpc].count_ones() as usize != tpc {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        if (tpc > 0) != ((topo.ppc_mask[gpc] & 1) != 0) {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        sum_tpc += tpc;
    }
    if sum_tpc != topo.tpc_total || topo.sm_nr != topo.tpc_total {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    for sm in 0..topo.sm_nr {
        let gpc = usize::from(topo.sm_gpc[sm]);
        let tpc = usize::from(topo.sm_tpc[sm]);
        if gpc >= topo.gpc_nr || tpc >= usize::from(topo.tpc_nr[gpc]) {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
    }
    Ok(())
}

/// Generates and saves the GK104 golden GR context image into the VRAM buffer bound at
/// `inst_phys + 0x210/+0x214` (mapped in the scratch channel's MMU v1 VA space).
///
/// Programs `BUNDLE_CB`, `PAGEPOOL`, and `ATTRIB_CB` at the shared fixed VAs so every client
/// channel that maps those global buffers at the same VAs inherits them directly from the
/// saved golden image.
pub fn generate_golden_context<I: Io>(
    io: &mut I,
    topo: &Gk104GrTopology,
    inst_phys: u64,
    bundle_va: u64,
    pagepool_va: u64,
    attrib_va: u64,
) -> Result<(), GoldenContextError> {
    if let Err(status) = validate_golden_addrs(inst_phys, bundle_va, pagepool_va, attrib_va) {
        return Err(GoldenContextError {
            status,
            unload_failed: false,
        });
    }
    if let Err(status) = validate_topology(topo) {
        return Err(GoldenContextError {
            status,
            unload_failed: false,
        });
    }
    let mut progress = GoldenProgress::default();
    let res = golden_context_steps(
        io,
        topo,
        inst_phys,
        bundle_va,
        pagepool_va,
        attrib_va,
        &mut progress,
    );
    if let Err(status) = res {
        // Put back what the golden sequence changed: `0x260` on, FE in auto mode, and the
        // HALT value it cleared once that value has been read.
        io.write32(0x00_0260, 1);
        io.write32(FE_CTXSW_USER_STATE, 0x10);
        if let Some(halt) = progress.halt {
            io.write32(FE_CTXSW_HALT_REG, halt);
        }
        // FECS may have made the scratch channel current before the failure: retire it
        // via the GK104 `hubgk104` unload path and report if retirement is unconfirmed
        // (including when the initial bind was never acknowledged by FECS).
        let retired = progress.bound && retire_scratch_context(io);
        let unload_failed = progress.bound && !(progress.bind_confirmed && retired);
        return Err(GoldenContextError {
            status,
            unload_failed,
        });
    }
    Ok(())
}

fn golden_context_steps<I: Io>(
    io: &mut I,
    topo: &Gk104GrTopology,
    inst_phys: u64,
    bundle_va: u64,
    pagepool_va: u64,
    attrib_va: u64,
    progress: &mut GoldenProgress,
) -> Result<(), NvStatus> {
    // 1. Force FE power on, reset FECS context state, return FE power to auto, init SCC RAM.
    io.write32(FE_CTXSW_USER_STATE, 0x12);
    poll_mask_eq(io, FE_CTXSW_USER_STATE, 0x10, 0, 200_000)?;

    io.write32(FECS_CTXSW_RESET_CTL, 0x70);
    io.delay_us(10);
    mask32(io, FECS_CTXSW_RESET_CTL, 0x700, 0x700)?;
    io.delay_us(10);
    let _ = io.read32(FECS_CTXSW_RESET_CTL);

    io.write32(FE_CTXSW_USER_STATE, 0x10);
    poll_mask_eq(io, FE_CTXSW_USER_STATE, 0x10, 0, 200_000)?;

    io.write32(0x40_802c, 1);

    // 2. Make the scratch channel current on FECS (`FECS_METHOD_DATA` / `FECS_METHOD_PUSH = 1`).
    let inst_word = inst_block_word_vidmem(inst_phys);
    io.write32(FECS_MAILBOX0_CLEAR, 0x8000_0000);
    io.write32(FECS_METHOD_DATA, inst_word);
    progress.bound = true;
    io.write32(FECS_METHOD_PUSH, 1);
    poll_mask_eq(io, FECS_MAILBOX0, 0x8000_0000, 0x8000_0000, 200_000)?;
    progress.bind_confirmed = true;

    // 3. Populate golden context state (`gf100_grctx_generate_main`).
    io.write32(0x00_0260, 0);
    write_mmio_table(io, GK104_GRCTX_HUB);
    write_mmio_table(io, GK104_GRCTX_GPC_0);
    write_mmio_table(io, GK104_GRCTX_ZCULL);
    write_mmio_table(io, GK104_GRCTX_GPC_1);
    write_mmio_table(io, GK104_GRCTX_TPC);
    write_mmio_table(io, GK104_GRCTX_PPC);
    wait_gr_idle(io)?;

    let idle_timeout = mask32(io, FE_CTXSW_HALT_REG, u32::MAX, 0)?;
    progress.halt = Some(idle_timeout);

    // Global buffers (PAGEPOOL, BUNDLE_CB, ATTRIB_CB) at shared fixed VAs.
    io.write32(SCC_RM_PAGEPOOL_BASE, (pagepool_va >> 8) as u32);
    io.write32(SCC_RM_PAGEPOOL, 0x8000_0000);
    io.write32(GPCS_GCC_RM_PAGEPOOL_BASE, (pagepool_va >> 8) as u32);
    io.write32(GPCS_GCC_RM_PAGEPOOL, 0);
    io.write32(0x40_64cc, 0x8000_0000);

    io.write32(SCC_RM_BUNDLE_CB_BASE, (bundle_va >> 8) as u32);
    io.write32(
        SCC_RM_BUNDLE_CB_SIZE,
        0x8000_0000 | (GK104_BUNDLE_SIZE >> 8),
    );
    io.write32(0x41_8808, (bundle_va >> 8) as u32);
    io.write32(0x41_880c, 0x8000_0000 | (GK104_BUNDLE_SIZE >> 8));
    let state_limit = GK104_BUNDLE_MIN_GPM_FIFO_DEPTH.min(GK104_BUNDLE_SIZE / 0x20);
    io.write32(0x40_64c8, (state_limit << 16) | GK104_BUNDLE_TOKEN_LIMIT);

    io.write32(0x41_8810, 0x8000_0000 | ((attrib_va >> 12) as u32));
    io.write32(0x41_9848, 0x1000_0000 | ((attrib_va >> 12) as u32));

    // Attrib CB layout (`gf117_grctx_generate_attrib`).
    let mut bo = 0u32;
    let mut ao = GK104_ATTRIB_NR_MAX * (topo.tpc_total as u32);
    io.write32(0x40_5830, (GK104_ATTRIB_NR << 16) | GK104_ALPHA_NR);
    io.write32(0x40_64c4, ((GK104_ALPHA_NR / 4) << 16) | 0xffff);
    for gpc in 0..topo.gpc_nr {
        if topo.ppc_mask[gpc] & 1 == 0 {
            continue;
        }
        let n = u32::from(topo.ppc_tpc_nr[gpc]);
        let a = GK104_ALPHA_NR * n;
        let b = GK104_ATTRIB_NR * n;
        let o = ppc_unit(gpc, 0, 0);
        io.write32(o + 0xc0, (1 << 28) | (b << 16) | bo);
        bo += GK104_ATTRIB_NR_MAX * n;
        io.write32(o + 0xe4, (a << 16) | ao);
        ao += GK104_ALPHA_NR_MAX * n;
    }

    // `gk104_grctx_generate_unkn`.
    mask32(io, 0x41_8c6c, 0x0000_0001, 0x0000_0001)?;
    mask32(io, 0x41_980c, 0x0000_0010, 0x0000_0010)?;
    mask32(io, 0x41_be08, 0x0000_0004, 0x0000_0004)?;
    mask32(io, 0x40_64c0, 0x8000_0000, 0x8000_0000)?;
    mask32(io, 0x40_5800, 0x0800_0000, 0x0800_0000)?;
    mask32(io, 0x41_9c00, 0x0000_0008, 0x0000_0008)?;

    // Floorsweep (SM IDs, TPC counts, ROP mapping, alpha/beta tables, dist skip, gpc/tpc nr).
    generate_floorsweep(io, topo)?;
    wait_gr_idle(io)?;

    // Bundles (ICMD) and methods (MTHD).
    write_icmd_table(io, GK104_GRCTX_ICMD)?;
    io.write32(FE_CTXSW_HALT_REG, idle_timeout);
    write_mthd_table(io, GK104_GRCTX_MTHD);
    io.write32(0x00_0260, 1);

    // 4. Trigger context unload so FECS saves the golden image into `inst + 0x210`.
    mask32(io, 0x40_9b04, 0x8000_0000, 0)?;
    io.write32(FECS_FALCON_BASE, 0x100);
    poll_mask_eq(io, GR_CUR_CTX, 0x8000_0000, 0, 200_000)?;
    wait_gr_idle(io)
}

fn generate_floorsweep<I: Io>(io: &mut I, topo: &Gk104GrTopology) -> Result<(), NvStatus> {
    // ntpcv == 0 (tpc_total a multiple of 32) has no ROP-mapping residue: refuse before any write.
    if ((topo.tpc_total as u32) & 0x1f) == 0 {
        return Err(INVALID_STATE);
    }
    for sm in 0..topo.sm_nr {
        let gpc = usize::from(topo.sm_gpc[sm]);
        let tpc = usize::from(topo.sm_tpc[sm]);
        let sm_u = sm as u32;
        io.write32(tpc_unit(gpc, tpc, 0x698), sm_u);
        io.write32(tpc_unit(gpc, tpc, 0x4e8), sm_u);
        io.write32(gpc_unit(gpc, 0x0c10 + (tpc as u32) * 4), sm_u);
        io.write32(tpc_unit(gpc, tpc, 0x088), sm_u);
        io.write32(gpc_unit(gpc, 0x0c08), u32::from(topo.tpc_nr[gpc]));
        io.write32(gpc_unit(gpc, 0x0c8c), u32::from(topo.tpc_nr[gpc]));
    }

    for i in 0..4usize {
        let mut data = 0u32;
        for j in 0..8usize {
            let gpc = i * 8 + j;
            if gpc < topo.gpc_nr {
                data |= u32::from(topo.tpc_nr[gpc]) << (j * 4);
            }
        }
        io.write32(CWD_GPC_TPC_ID_BASE + (i as u32) * 4, data);
        io.write32(PD_GPC_TPC_ID_BASE + (i as u32) * 4, data);
    }

    // ROP mapping (`gf117_grctx_generate_rop_mapping`).
    let mut data = [0u32; 6];
    for i in 0..32usize {
        data[i / 6] |= u32::from(topo.tile[i] & 0x07) << ((i % 6) * 5);
    }
    let mut shift = 0u32;
    let mut ntpcv = (topo.tpc_total as u32) & 0x1f;
    while (ntpcv & 0x10) == 0 {
        ntpcv <<= 1;
        shift += 1;
    }
    let d2_0 = (ntpcv << 16) | (shift << 21) | (((1u32 << 5) % ntpcv) << 24);
    let mut d2_1 = 0u32;
    for i in 1..7u32 {
        d2_1 |= ((1u32 << (i + 5)) % ntpcv) << ((i - 1) * 5);
    }

    let hdr = ((topo.tpc_total as u32) << 8) | u32::from(topo.screen_tile_row_offset);
    io.write32(0x41_8bb8, hdr);
    io.write32(0x41_bfd0, hdr | d2_0);
    io.write32(0x41_bfe4, d2_1);
    io.write32(0x40_78bc, hdr);
    for (i, &w) in data.iter().enumerate() {
        let off = (i as u32) * 4;
        io.write32(0x41_8b08 + off, w);
        io.write32(0x41_bf00 + off, w);
        io.write32(0x40_780c + off, w);
    }

    // Alpha/beta tables (`gk104_grctx_generate_alpha_beta_tables`).
    for i in 0..32u32 {
        let mut atarget = ((topo.tpc_total as u32) * i / 32).max(1);
        let mut btarget = (topo.tpc_total as u32) - atarget;
        let mut alpha = atarget < btarget;
        let mut amask = 0u64;
        let mut bmask = 0u64;

        for gpc in 0..topo.gpc_nr {
            let mut ppc_tpcs = u32::from(topo.ppc_tpc_nr[gpc]);
            let (abits, bbits) = if alpha {
                let a = ppc_tpcs.min(atarget);
                (a, ppc_tpcs - a)
            } else {
                let b = ppc_tpcs.min(btarget);
                (ppc_tpcs - b, b)
            };

            let mut pmask = u32::from(topo.ppc_tpc_mask[gpc]);
            while ppc_tpcs > abits {
                pmask &= pmask.wrapping_sub(1);
                ppc_tpcs -= 1;
            }
            amask |= u64::from(pmask) << (gpc * 8);
            let pmask_b = pmask ^ u32::from(topo.ppc_tpc_mask[gpc]);
            bmask |= u64::from(pmask_b) << (gpc * 8);

            atarget = atarget.saturating_sub(abits);
            btarget = btarget.saturating_sub(bbits);
            if abits > 0 || bbits > 0 {
                alpha = !alpha;
            }
        }

        let mut j = 0usize;
        let mut am = amask;
        let mut bm = bmask;
        while j < topo.gpc_nr {
            io.write32(0x40_6800 + i * 0x20 + j as u32, am as u32);
            io.write32(0x40_6c00 + i * 0x20 + j as u32, bm as u32);
            am >>= 32;
            bm >>= 32;
            j += 4;
        }
    }

    // Dist skip table, GPC/TPC counts, r419f78.
    for i in 0..8u32 {
        io.write32(0x40_64d0 + i * 4, 0);
    }
    io.write32(
        CWD_FS,
        ((topo.tpc_total as u32) << 8) | (topo.gpc_nr as u32),
    );
    mask32(io, 0x41_9f78, 0x0000_0009, 0)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    struct MockBar0 {
        fecs_ready: bool,
        ctx_bound: bool,
        unloaded: bool,
        sm_report_mask: u32,
        cfg_override: Option<u32>,
        tpc_override: Option<u32>,
        ppc_override: Option<u32>,
        mailbox_override: Option<u32>,
        gr_status_override: Option<u32>,
        cur_ctx_override: Option<u32>,
        halt_value: u32,
        pri_reg: Option<u32>,
        writes: Vec<(u32, u32)>,
    }

    impl MockBar0 {
        fn new() -> Self {
            Self {
                fecs_ready: false,
                ctx_bound: false,
                unloaded: false,
                sm_report_mask: 0,
                cfg_override: None,
                tpc_override: None,
                ppc_override: None,
                mailbox_override: None,
                gr_status_override: None,
                cur_ctx_override: None,
                halt_value: 0,
                pri_reg: None,
                writes: Vec::new(),
            }
        }

        fn last_write(&self, reg: u32) -> Option<u32> {
            self.writes
                .iter()
                .rev()
                .find(|(r, _)| *r == reg)
                .map(|&(_, v)| v)
        }
    }

    impl Io for MockBar0 {
        fn read32(&mut self, reg: u32) -> u32 {
            if self.pri_reg == Some(reg) {
                return 0xbadf_1000;
            }
            match reg {
                0x40_9604 => self.cfg_override.unwrap_or((4 << 16) | 4),
                // Real K4200 hardware reports non-zero upper bits (`0x0004_0001`/`0x0004_0002`)
                // in `GPC_UNIT(gpc, 0x2608)`; probing must mask `& 0x1f`.
                0x50_2608 => self.tpc_override.unwrap_or(0x0004_0001),
                0x50_a608 | 0x51_2608 | 0x51_a608 => 0x0004_0002,
                0x50_0c30 => self.ppc_override.unwrap_or(0x1),
                0x50_8c30 | 0x51_0c30 | 0x51_8c30 => 0x3,
                GR_STATUS => self.gr_status_override.unwrap_or(0),
                FECS_MAILBOX0 => {
                    if let Some(v) = self.mailbox_override {
                        return v;
                    }
                    if self.fecs_ready {
                        0x8000_0000
                    } else {
                        0
                    }
                }
                0x40_9804 => 0x0004_8000,
                PMC_ENABLE => PMC_ENABLE_GR,
                FE_CTXSW_HALT_REG => self.halt_value,
                GR_CUR_CTX => {
                    let default = if self.ctx_bound { 0x8000_0000 } else { 0 };
                    self.cur_ctx_override.unwrap_or(default)
                }
                _ => 0,
            }
        }

        fn write32(&mut self, reg: u32, val: u32) {
            self.writes.push((reg, val));
            if reg == 0x40_9100 && val == 2 {
                self.fecs_ready = true;
            }
            if reg == FECS_METHOD_PUSH && val == 1 {
                self.ctx_bound = true;
            }
            if reg == SM_ESR_REPORT_MASK {
                self.sm_report_mask = val;
            }
            if reg == FECS_FALCON_BASE && val == 0x100 {
                self.ctx_bound = false;
                self.unloaded = true;
            }
        }

        fn delay_us(&mut self, _us: u32) {}
    }

    #[test]
    fn k4200_topology_and_golden_flow_succeeds() {
        let mut io = MockBar0::new();
        let mut topo = Gk104GrTopology::empty();
        let ctx_size =
            init_pgraph_and_fecs(&mut io, 0x10_0000, &mut topo).expect("init_pgraph_and_fecs");
        assert_eq!(topo.gpc_nr, 4);
        assert_eq!(topo.tpc_nr[0..4], [1, 2, 2, 2]);
        assert_eq!(topo.tpc_total, 7);
        assert_eq!(topo.sm_nr, 7);
        assert_eq!(topo.attrib_cb_size(), 0x20 * (0x324 + 0x7ff) * 7);
        assert_eq!(ctx_size, 0x0004_8000);
        generate_golden_context(
            &mut io,
            &topo,
            0x20_0000,
            0x1_0000_6000,
            0x1_0020_0000,
            0x1_0100_0000,
        )
        .expect("generate_golden_context");
        assert!(io.unloaded);
        assert_eq!(io.sm_report_mask, 0x0000_1f8f);
    }

    #[test]
    fn floorsweep_refuses_zero_ntpcv_before_any_write() {
        let mut io = MockBar0::new();
        let mut topo = Gk104GrTopology::empty();
        topo.gpc_nr = 4;
        topo.tpc_nr[0..4].copy_from_slice(&[8, 8, 8, 8]);
        topo.tpc_total = 32;
        // One SM entry, so the refusal has to come before the per-SM writes too.
        topo.sm_nr = 1;
        assert_eq!(generate_floorsweep(&mut io, &topo), Err(INVALID_STATE));
        assert!(io.writes.is_empty());
    }

    #[test]
    fn alpha_beta_masks_follow_the_row_targets() {
        let mut io = MockBar0::new();
        let mut topo = Gk104GrTopology::empty();
        topo.probe_into(&mut io).expect("probe_into");
        io.writes.clear();
        generate_floorsweep(&mut io, &topo).expect("generate_floorsweep");
        // Verify every row hits its exact alpha/beta TPC targets with disjoint masks.
        let all_tpcs = 0x0303_0301u32;
        for row in 0..32u32 {
            let amask = io.last_write(0x40_6800 + row * 0x20).unwrap();
            let bmask = io.last_write(0x40_6c00 + row * 0x20).unwrap();
            let want_a = ((topo.tpc_total as u32) * row / 32).max(1);
            let want_b = (topo.tpc_total as u32) - want_a;
            assert_eq!(amask.count_ones(), want_a, "row {row} alpha count");
            assert_eq!(bmask.count_ones(), want_b, "row {row} beta count");
            assert_eq!(amask & bmask, 0, "row {row} overlap");
            assert_eq!(amask | bmask, all_tpcs, "row {row} coverage");
        }
        // Row 10: atarget = 7 * 10 / 32 = 2 alpha, 5 beta; GPC2 splits 1 alpha + 1 beta.
        assert_eq!(io.last_write(0x40_6940), Some(0x0002_0001));
        assert_eq!(io.last_write(0x40_6d40), Some(0x0301_0300));
        // Row 28: atarget = 7 * 28 / 32 = 6 alpha, 1 beta; GPC0 takes beta, GPC1..3 alpha.
        assert_eq!(io.last_write(0x40_6b80), Some(0x0303_0300));
        assert_eq!(io.last_write(0x40_6f80), Some(0x0000_0001));
    }

    #[test]
    fn mask32_refuses_pri_words_before_writing() {
        let mut io = MockBar0::new();
        io.pri_reg = Some(FE_CTXSW_HALT_REG);
        assert_eq!(
            mask32(&mut io, FE_CTXSW_HALT_REG, u32::MAX, 0),
            Err(INVALID_STATE)
        );
        assert!(io.writes.is_empty());
    }

    #[test]
    fn config_reads_refuse_pri_words() {
        for reg in [0x10_0c80, 0x10_0800, 0x12_0074] {
            let mut io = MockBar0::new();
            io.pri_reg = Some(reg);
            let mut topo = Gk104GrTopology::empty();
            assert_eq!(
                init_pgraph_and_fecs(&mut io, 0x10_0000, &mut topo),
                Err(INVALID_STATE),
                "register {reg:#x}"
            );
        }
    }

    struct FixedRead(u32);

    impl Io for FixedRead {
        fn read32(&mut self, _reg: u32) -> u32 {
            self.0
        }
        fn write32(&mut self, _reg: u32, _val: u32) {}
        fn delay_us(&mut self, _us: u32) {}
    }

    #[test]
    fn csdata_refuses_pri_and_overflowing_dmem_words() {
        for word in [0xbadf_1100, u32::MAX, 0xff00_0000] {
            let mut io = FixedRead(word);
            assert_eq!(
                init_csdata(&mut io, GK104_GRCTX_HUB, FECS_FALCON_BASE, 0, 0),
                Err(INVALID_STATE),
                "word {word:#x}"
            );
        }
    }

    #[test]
    fn failed_golden_restores_halt_and_fe_state() {
        let mut io = MockBar0::new();
        let mut topo = Gk104GrTopology::empty();
        init_pgraph_and_fecs(&mut io, 0x10_0000, &mut topo).expect("init_pgraph_and_fecs");
        io.halt_value = 0x1234_0000;
        // Inject a PRI fault at the end of generate_floorsweep, after HALT was cleared.
        io.pri_reg = Some(0x41_9f78);
        let err = generate_golden_context(
            &mut io,
            &topo,
            0x20_0000,
            0x1_0000_6000,
            0x1_0020_0000,
            0x1_0100_0000,
        )
        .unwrap_err();
        assert_eq!(err.status, INVALID_STATE);
        assert!(!err.unload_failed);
        assert!(io.unloaded);
        assert_eq!(io.last_write(FE_CTXSW_HALT_REG), Some(0x1234_0000));
        assert_eq!(io.last_write(0x00_0260), Some(1));
    }

    #[test]
    fn failed_golden_puts_fe_back_in_auto_mode() {
        let mut io = MockBar0::new();
        let mut topo = Gk104GrTopology::empty();
        init_pgraph_and_fecs(&mut io, 0x10_0000, &mut topo).expect("init_pgraph_and_fecs");
        io.pri_reg = Some(FE_CTXSW_USER_STATE);
        let err = generate_golden_context(
            &mut io,
            &topo,
            0x20_0000,
            0x1_0000_6000,
            0x1_0020_0000,
            0x1_0100_0000,
        )
        .unwrap_err();
        assert_eq!(err.status, INVALID_STATE);
        assert!(!err.unload_failed);
        assert!(!io.unloaded);
        assert_eq!(io.last_write(FE_CTXSW_USER_STATE), Some(0x10));
    }

    #[test]
    fn failed_golden_retires_scratch_context_after_bind() {
        let mut io = MockBar0::new();
        let mut topo = Gk104GrTopology::empty();
        init_pgraph_and_fecs(&mut io, 0x10_0000, &mut topo).expect("init_pgraph_and_fecs");
        // Keep GR_CUR_CTX bit 31 stuck set so cleanup unload cannot confirm retirement.
        io.cur_ctx_override = Some(0x8000_0000);
        // Inject a PRI fault in generate_floorsweep, after the scratch channel was bound.
        io.pri_reg = Some(0x41_9f78);
        let err = generate_golden_context(
            &mut io,
            &topo,
            0x20_0000,
            0x1_0000_6000,
            0x1_0020_0000,
            0x1_0100_0000,
        )
        .unwrap_err();
        assert_eq!(err.status, INVALID_STATE);
        assert!(err.unload_failed);
        assert!(io.unloaded);
    }

    #[test]
    fn bind_timeout_with_clear_cur_ctx_reports_unload_failed() {
        let mut io = MockBar0::new();
        let mut topo = Gk104GrTopology::empty();
        init_pgraph_and_fecs(&mut io, 0x10_0000, &mut topo).expect("init_pgraph_and_fecs");
        io.mailbox_override = Some(0);
        io.cur_ctx_override = Some(0);
        let err = generate_golden_context(
            &mut io,
            &topo,
            0x20_0000,
            0x1_0000_6000,
            0x1_0020_0000,
            0x1_0100_0000,
        )
        .unwrap_err();
        assert_eq!(err.status, TIMEOUT);
        assert!(err.unload_failed);
    }

    #[test]
    fn golden_refuses_unencodable_va_before_any_write() {
        let mut io = MockBar0::new();
        let topo = Gk104GrTopology::empty();
        let cases = [
            (0, 0x1_0000_6000, 0x1_0020_0000, 0x1_0100_0000),
            (0x20_0100, 0x1_0000_6000, 0x1_0020_0000, 0x1_0100_0000),
            (1u64 << 40, 0x1_0000_6000, 0x1_0020_0000, 0x1_0100_0000),
            (0x20_0000, 0, 0x1_0020_0000, 0x1_0100_0000),
            (0x20_0000, 0x1_0000_6004, 0x1_0020_0000, 0x1_0100_0000),
            (0x20_0000, 1u64 << 40, 0x1_0020_0000, 0x1_0100_0000),
            (0x20_0000, 0x1_0000_6000, 0, 0x1_0100_0000),
            (0x20_0000, 0x1_0000_6000, 0x1_0020_0080, 0x1_0100_0000),
            (0x20_0000, 0x1_0000_6000, 1u64 << 40, 0x1_0100_0000),
            (0x20_0000, 0x1_0000_6000, 0x1_0020_0000, 0),
            (0x20_0000, 0x1_0000_6000, 0x1_0020_0000, 0x1_0100_0100),
            (
                0x20_0000,
                0x1_0000_6000,
                0x1_0020_0000,
                0x1_0100_0000 | (1 << 40),
            ),
        ];
        for (inst, b, p, a) in cases {
            io.writes.clear();
            let err = generate_golden_context(&mut io, &topo, inst, b, p, a).unwrap_err();
            assert_eq!(err.status, NvStatus::INVALID_ARGUMENT);
            assert!(!err.unload_failed);
            assert!(io.writes.is_empty());
        }
    }

    #[test]
    fn init_pgraph_rejects_unencodable_dummy_vram_before_any_write() {
        for bad_phys in [0, 0x10_0001, 1u64 << 40] {
            let mut io = MockBar0::new();
            let mut topo = Gk104GrTopology::empty();
            assert_eq!(
                init_pgraph_and_fecs(&mut io, bad_phys, &mut topo),
                Err(NvStatus::INVALID_ARGUMENT)
            );
            assert!(io.writes.is_empty());
        }
    }

    #[test]
    fn probe_rejects_pri_error_and_zero_gpc() {
        for bad_cfg in [0, 9, u32::MAX, 0xbadf_1000] {
            let mut io = MockBar0::new();
            io.cfg_override = Some(bad_cfg);
            let mut topo = Gk104GrTopology::empty();
            assert_eq!(topo.probe_into(&mut io), Err(INVALID_STATE));
        }
    }

    #[test]
    fn probe_rejects_inconsistent_tpc_and_ppc_mask() {
        let cases = [
            (Some(2), Some(0x1)),
            (Some(1), Some(0x0)),
            (Some(0), Some(0x1)),
            (Some(9), Some(0xff)),
        ];
        for (tpc, ppc) in cases {
            let mut io = MockBar0::new();
            io.tpc_override = tpc;
            io.ppc_override = ppc;
            let mut topo = Gk104GrTopology::empty();
            assert_eq!(topo.probe_into(&mut io), Err(INVALID_STATE));
            assert_eq!(topo.gpc_nr, 0);
            assert_eq!(topo.tpc_total, 0);
        }
    }

    #[test]
    fn golden_refuses_invalid_topology_before_any_write() {
        let mut io = MockBar0::new();
        let mut valid = Gk104GrTopology::empty();
        valid.probe_into(&mut io).expect("probe_into");

        let mut bad_gpc = valid;
        bad_gpc.gpc_nr = MAX_GPC + 1;
        let mut bad_total_zero = valid;
        bad_total_zero.tpc_total = 0;
        let mut bad_total_32 = valid;
        bad_total_32.tpc_total = MAX_TPC;
        let mut bad_ppc_nr = valid;
        bad_ppc_nr.ppc_tpc_nr[0] = 2;
        let mut bad_ppc_mask = valid;
        bad_ppc_mask.ppc_tpc_mask[0] = 0x3;
        let mut bad_ppc_present = valid;
        bad_ppc_present.ppc_mask[0] = 0;
        let mut bad_sm_nr = valid;
        bad_sm_nr.sm_nr = valid.tpc_total + 1;
        let mut bad_sm_gpc = valid;
        bad_sm_gpc.sm_gpc[0] = valid.gpc_nr as u8;
        let mut bad_sm_tpc = valid;
        bad_sm_tpc.sm_tpc[0] = valid.tpc_nr[0];

        let bad_cases = [
            Gk104GrTopology::empty(),
            bad_gpc,
            bad_total_zero,
            bad_total_32,
            bad_ppc_nr,
            bad_ppc_mask,
            bad_ppc_present,
            bad_sm_nr,
            bad_sm_gpc,
            bad_sm_tpc,
        ];
        for topo in bad_cases {
            io.writes.clear();
            let err = generate_golden_context(
                &mut io,
                &topo,
                0x20_0000,
                0x1_0000_6000,
                0x1_0020_0000,
                0x1_0100_0000,
            )
            .unwrap_err();
            assert_eq!(err.status, NvStatus::INVALID_ARGUMENT);
            assert!(!err.unload_failed);
            assert!(io.writes.is_empty());
        }
    }

    #[test]
    fn polls_reject_pri_error_instead_of_false_ready() {
        let mut io = MockBar0::new();
        io.mailbox_override = Some(u32::MAX);
        let mut topo = Gk104GrTopology::empty();
        assert_eq!(
            init_pgraph_and_fecs(&mut io, 0x10_0000, &mut topo),
            Err(INVALID_STATE)
        );

        // The shared GR idle check reports a PRI word as a timeout (fail closed).
        let mut io2 = MockBar0::new();
        io2.gr_status_override = Some(0xbadf_1200);
        assert_eq!(wait_gr_idle(&mut io2), Err(TIMEOUT));

        let mut io3 = MockBar0::new();
        io3.mailbox_override = Some(0);
        let mut topo3 = Gk104GrTopology::empty();
        assert_eq!(
            init_pgraph_and_fecs(&mut io3, 0x10_0000, &mut topo3),
            Err(TIMEOUT)
        );
    }

    #[test]
    fn golden_idle_wait_rejects_pri_error() {
        let mut io = MockBar0::new();
        let mut topo = Gk104GrTopology::empty();
        init_pgraph_and_fecs(&mut io, 0x10_0000, &mut topo).expect("init_pgraph_and_fecs");
        io.cur_ctx_override = Some(0xbadf_1100);
        let err = generate_golden_context(
            &mut io,
            &topo,
            0x20_0000,
            0x1_0000_6000,
            0x1_0020_0000,
            0x1_0100_0000,
        )
        .unwrap_err();
        // Step 3's wait_gr_idle reads GR_CUR_CTX (0xbadf_1100) before step 4 and fails closed
        // with TIMEOUT via gr_golden::wait_gr_idle.
        assert_eq!(err.status, TIMEOUT);
        assert!(err.unload_failed);
    }
}
