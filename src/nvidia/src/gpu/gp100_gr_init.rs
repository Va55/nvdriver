//! GP100 PGRAPH setup before the context controllers start: what Nouveau's `gf100_gr_init` does
//! with GP100's functions (`nvkm/engine/gr/{gf100,gk104,gm107,gm200,gp100}.c`), over
//! [`gr_golden::Io`](super::gr_golden::Io).
//!
//! [`read_topology`] finds the active GPCs, TPCs and PPCs, and writes nothing. [`init`] replays
//! `sw_nonctx`, copies the FB MMU words into the GPC MMUs, and programs zcull, the active LTC and
//! ROP counts and the exception enables; its caller has just reset GR and lets no channel reach it.
use super::bar0_poll::{checked, Wait, WaitError};
use super::gr_golden::{
    crstr_share, encode_crstr_tile_map, gp100, gp100::PPCS_PER_GPC, pascal_tile_map, GoldenRegions,
    Io, PascalTopology, GENERIC, GPC_STRIDE, GPC_UNICAST_BASE, GR_ACTIVITY_PENDING, MAX_POLLS,
    PPC_IN_GPC_BASE, PPC_STRIDE, TIMEOUT, TPC_IN_GPC_BASE, TPC_STRIDE,
};
use super::pascal_sm_order::{PesMasks, MAX_GPCS, MAX_TPCS_PER_GPC};
use crate::le::idx;
use nv_rs_abi::NvStatus;

pub(super) const GR_CONFIG: u32 = 0x40_9604;
/// `gm200_gr_rops`: an HBM2 GP100 counts 16 here.
const ROP_COUNT: u32 = 0x12_006c;
const MAX_ROPS: u32 = 16;
const FIFO_ACCESS: u32 = 0x40_0500;
const FIFO_ACCESS_ENABLE: u32 = 0x0001_0001;
const MAX_RECORDS: usize = 4096;

/// The active graphics units of one GP100.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Topology {
    pub pascal: PascalTopology,
    pub tpcs: [u8; MAX_GPCS],
    pub gpc_count: u8,
    pub tpc_count: u8,
    pub rop_count: u8,
}

impl Topology {
    /// The geometry fields of [`GoldenRegions`], with the init lists still empty.
    pub fn regions(&self) -> GoldenRegions<'static> {
        let mut regions = GoldenRegions {
            gpc_count: self.gpc_count,
            tpc_count: self.tpc_count,
            ..GoldenRegions::default()
        };
        idx::copy(&mut regions.gpc_tpc_counts, &self.tpcs);
        regions
    }

    /// What [`PesMasks::sm_order`] numbers the SMs from.
    pub fn pes_masks(&self) -> Option<PesMasks> {
        gp100::pes_masks(self.gpc_count, &self.pascal)
    }

    fn gpcs(&self) -> impl Iterator<Item = (u32, u32)> + '_ {
        let active = usize::from(self.gpc_count).min(MAX_GPCS);
        (0..active).map(|gpc| (gpc as u32, u32::from(self.tpcs[gpc])))
    }
}

const fn gpc_register(gpc: u32, offset: u32) -> u32 {
    GPC_UNICAST_BASE + gpc * GPC_STRIDE + offset
}

/// Reads `register`. A failed read is [`TIMEOUT`].
pub(super) fn read<I: Io>(io: &mut I, register: u32) -> Result<u32, NvStatus> {
    checked(io.read32(register)).map_err(|_| TIMEOUT)
}

/// Waits up to [`MAX_POLLS`] reads, 1 us apart. A failed read ends the wait, with [`TIMEOUT`] too.
pub(super) fn wait<I: Io>(
    io: &mut I,
    read: impl FnMut(&mut I) -> Result<u32, WaitError>,
    ready: impl FnMut(u32) -> bool,
) -> Result<(), NvStatus> {
    let limit = Wait {
        tries: MAX_POLLS,
        step_us: 1,
    };
    let done = limit.until(io, read, I::delay_us, ready);
    done.map(drop).map_err(|_| TIMEOUT)
}

fn set_bits<I: Io>(io: &mut I, register: u32, bits: u32) -> Result<(), NvStatus> {
    let value = read(io, register)?;
    io.write32(register, value | bits);
    Ok(())
}

/// `gf100_gr_oneinit`: the active units as the hardware reports them. `GENERIC` when they are not
/// a GP100's: 1..=6 GPCs, 1..=5 TPCs each, every TPC in one of two PPCs, 1..=16 ROP units.
#[inline(never)]
pub fn read_topology<I: Io>(io: &mut I) -> Result<Topology, NvStatus> {
    let gpcs = read(io, GR_CONFIG)? & 0x1f;
    let rops = read(io, ROP_COUNT)? & 0xff;
    if !(1..=MAX_GPCS as u32).contains(&gpcs) || !(1..=MAX_ROPS).contains(&rops) {
        return Err(GENERIC);
    }
    let mut topology = Topology {
        pascal: PascalTopology {
            ppc_tpc_counts: [[0; 3]; 6],
            ppc_tpc_masks: [[0; 3]; 6],
            ppc_masks: [0; 6],
            max_tpc_per_ppc: 0,
            min_tpc_per_ppc: u8::MAX,
            gpc_max: MAX_GPCS as u8,
            tpc_max: MAX_TPCS_PER_GPC as u8,
        },
        tpcs: [0; MAX_GPCS],
        gpc_count: gpcs as u8,
        tpc_count: 0,
        rop_count: rops as u8,
    };
    for gpc in 0..gpcs {
        let index = gpc as usize;
        let tpcs = read(io, gpc_register(gpc, 0x2608))? & 0xff;
        if !(1..=MAX_TPCS_PER_GPC).contains(&tpcs) {
            return Err(GENERIC);
        }
        let mut seen = 0u8;
        for ppc in 0..PPCS_PER_GPC {
            let mask = read(io, gpc_register(gpc, 0xc30 + ppc as u32 * 4))? as u8;
            let count = mask.count_ones() as u8;
            if mask == 0 {
                continue;
            }
            if seen & mask != 0 || mask >> MAX_TPCS_PER_GPC != 0 {
                return Err(GENERIC);
            }
            seen |= mask;
            let pascal = &mut topology.pascal;
            pascal.ppc_tpc_masks[index][ppc] = mask;
            pascal.ppc_tpc_counts[index][ppc] = count;
            pascal.ppc_masks[index] |= 1 << ppc;
            pascal.max_tpc_per_ppc = pascal.max_tpc_per_ppc.max(count);
            pascal.min_tpc_per_ppc = pascal.min_tpc_per_ppc.min(count);
        }
        if seen.count_ones() != tpcs {
            return Err(GENERIC);
        }
        topology.tpcs[index] = tpcs as u8;
        topology.tpc_count += tpcs as u8;
    }
    Ok(topology)
}

/// `gm200_gr_init_gpc_mmu`: the GPC MMUs take the hub MMU's control word and debug buffers.
fn init_gpc_mmu<I: Io>(io: &mut I) -> Result<(), NvStatus> {
    let control = read(io, 0x10_0c80)?;
    io.write32(0x41_8880, control & 0xf000_1fff);
    io.write32(0x41_8890, 0);
    io.write32(0x41_8894, 0);
    for (hub, gpc) in [
        (0x10_0cc8, 0x41_88b4),
        (0x10_0ccc, 0x41_88b8),
        (0x10_0cc4, 0x41_88b0),
    ] {
        let value = read(io, hub)?;
        io.write32(gpc, value);
    }
    Ok(())
}

/// Waits for `NV_PGRAPH_ACTIVITY` to clear. The golden path's `wait_gr_idle` returns at once
/// here, since no context is resident yet.
pub(super) fn wait_quiet<I: Io>(io: &mut I) -> Result<(), NvStatus> {
    wait(
        io,
        |io| checked(io.read32(GR_ACTIVITY_PENDING)),
        |pending| pending & 1 == 0,
    )
}

/// `gf100_gr_init_vsc_stream_master`, `gf100_gr_init_zcull`, `gm200_gr_init_num_active_ltcs` and
/// `gp100_gr_init_rop_active_fbps`.
#[inline(never)]
fn init_raster<I: Io>(io: &mut I, topology: &Topology) -> Result<(), NvStatus> {
    io.write32(gpc_register(0, 0x3018), 1);
    let total = u32::from(topology.tpc_count);
    let gpcs = usize::from(topology.gpc_count);
    let (row_offset, map) = pascal_tile_map(&topology.tpcs, gpcs, total);
    // Four map words on Pascal; Nouveau's fifth and later ones raise a GPC privilege error.
    for (index, word) in encode_crstr_tile_map(&map, total).into_iter().enumerate() {
        io.write32(0x41_8980 + index as u32 * 4, word);
    }
    for (gpc, tpcs) in topology.gpcs() {
        io.write32(gpc_register(gpc, 0x914), row_offset << 8 | tpcs);
        io.write32(gpc_register(gpc, 0x910), 0x0004_0000 | total);
        io.write32(gpc_register(gpc, 0x918), crstr_share(total));
    }
    io.write32(0x41_bfd4, crstr_share(total));
    for (source, target) in [(0x10_0800, 0x41_88ac), (0x10_0804, 0x41_833c)] {
        let value = read(io, source)?;
        io.write32(target, value);
    }
    for register in [0x40_8850, 0x40_8958] {
        let value = read(io, register)?;
        io.write32(register, value & !0xf | u32::from(topology.rop_count & 0xf));
    }
    Ok(())
}

/// Clears and enables the PGRAPH exceptions of every active unit.
#[inline(never)]
fn init_exceptions<I: Io>(io: &mut I, topology: &Topology) -> Result<(), NvStatus> {
    for (register, value) in [
        (0x40_0100, u32::MAX),
        (0x40_013c, u32::MAX),
        (0x40_0124, 2),
        (0x40_9c24, 0x000e_0002),
        (0x40_5848, 0xc000_0000),
    ] {
        io.write32(register, value);
    }
    set_bits(io, 0x40_584c, 1)?;
    for (register, value) in [
        (0x40_4000, 0xc000_0000),
        (0x40_4600, 0xc000_0000),
        (0x40_8030, 0xc000_0000),
        (0x40_6018, 0xc000_0000),
        (0x40_4490, 0xc000_0000),
        (0x40_7020, 0x4000_0000),
        (0x40_5840, 0xc000_0000),
        (0x40_5844, 0x00ff_ffff),
    ] {
        io.write32(register, value);
    }
    set_bits(io, 0x41_9cc0, 8)?;
    for (gpc, tpcs) in topology.gpcs() {
        for tpc in 0..tpcs {
            let register = gpc_register(gpc, TPC_IN_GPC_BASE + tpc * TPC_STRIDE + 0x48c);
            io.write32(register, 0xc000_0000);
        }
    }
    // `gp100_gr_init_419c9c`.
    set_bits(io, 0x41_9c9c, 0x0001_0000)?;
    set_bits(io, 0x41_9c9c, 0x0002_0000)?;
    for (gpc, _) in topology.gpcs() {
        for ppc in 0..PPCS_PER_GPC as u32 {
            if topology.pascal.ppc_masks[gpc as usize] >> ppc & 1 != 0 {
                let register = gpc_register(gpc, PPC_IN_GPC_BASE + ppc * PPC_STRIDE + 0x38);
                io.write32(register, 0xc000_0000);
            }
        }
    }
    for (gpc, tpcs) in topology.gpcs() {
        for offset in [0x420, 0x900, 0x1028, 0x824] {
            io.write32(gpc_register(gpc, offset), 0xc000_0000);
        }
        for tpc in 0..tpcs {
            let base = gpc_register(gpc, TPC_IN_GPC_BASE + tpc * TPC_STRIDE);
            for (offset, value) in [
                (0x508, u32::MAX),
                (0x50c, u32::MAX),
                (0x224, 0xc000_0000),
                (0x084, 0xc000_0000),
                (0x430, 0xc000_0000),
                // Warp and global ESR report masks as stock 580.178.04 leaves them on a Tesla
                // P100 (docs/FIELD-REPORT-tesla-p100-stock-baseline.md, section 4).
                (0x644, 0x00d3_eff2),
                (0x64c, 0x17f),
            ] {
                io.write32(base + offset, value);
            }
        }
        io.write32(gpc_register(gpc, 0x2c90), u32::MAX);
        io.write32(gpc_register(gpc, 0x2c94), u32::MAX);
    }
    for rop in 0..u32::from(topology.rop_count) {
        let base = 0x41_0000 + rop * 0x400;
        io.write32(base + 0x144, 0x4000_0000);
        io.write32(base + 0x070, 0x4000_0000);
        io.write32(base + 0x204, u32::MAX);
        io.write32(base + 0x208, u32::MAX);
    }
    for register in [
        0x40_0108, 0x40_0138, 0x40_0118, 0x40_0130, 0x40_011c, 0x40_0134,
    ] {
        io.write32(register, u32::MAX);
    }
    Ok(())
}

/// Whether `sw_nonctx` is a non-empty list of 8-byte `(register, value)` records that name PGRAPH
/// registers only, and not the FIFO access word: `init` keeps that one off during the replay.
pub fn sw_nonctx_ok(list: &[u8]) -> bool {
    let (records, rest) = list.as_chunks::<8>();
    !records.is_empty()
        && records.len() <= MAX_RECORDS
        && rest.is_empty()
        && records.iter().all(|record| {
            let register = idx::u32(record, 0);
            (0x40_0000..0x42_0000).contains(&register)
                && register & 3 == 0
                && register != FIFO_ACCESS
        })
}

/// The steps of [`init`]. FIFO access is off up to the raster setup and goes on before the
/// exception enables, the order Nouveau's `gf100_gr_init` has.
fn init_steps<I: Io>(io: &mut I, sw_nonctx: &[u8]) -> Result<Topology, NvStatus> {
    init_gpc_mmu(io)?;
    for record in sw_nonctx.as_chunks::<8>().0 {
        io.write32(idx::u32(record, 0), idx::u32(record, 4));
    }
    wait_quiet(io)?;
    let topology = read_topology(io)?;
    init_raster(io, &topology)?;
    io.write32(FIFO_ACCESS, FIFO_ACCESS_ENABLE);
    init_exceptions(io, &topology)?;
    Ok(topology)
}

/// Brings a freshly reset PGRAPH to the state FECS and GPCCS start from, with PGRAPH FIFO access
/// enabled at the end. On an error the FIFO access word is as it was found; the caller resets GR
/// again before anything else uses it. The caller keeps channels off GR for the whole setup.
pub fn init<I: Io>(io: &mut I, sw_nonctx: &[u8]) -> Result<Topology, NvStatus> {
    if !sw_nonctx_ok(sw_nonctx) {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let fifo_access = read(io, FIFO_ACCESS)?;
    io.write32(FIFO_ACCESS, fifo_access & !FIFO_ACCESS_ENABLE);
    let result = init_steps(io, sw_nonctx);
    if result.is_err() {
        io.write32(FIFO_ACCESS, fifo_access);
    }
    result
}

#[cfg(test)]
#[path = "gp100_gr_init_tests.rs"]
mod tests;
