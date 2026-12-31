//! GP100 golden context: the Pascal sequence of the parent module with GP100's sizes and tables.
//!
//! What differs from GP102..GP108:
//! - the circular-buffer sizes, two PPCs per GPC instead of three, and an attribute buffer that
//!   takes a PPC's size from `PPC + 0xc0` with no `GPC + 0xc44` write (Nouveau
//!   `nvkm/engine/gr/ctxgp100.c`, `gp100.c`);
//! - the SM ids, numbered as stock 580.178.04 numbers them ([`pascal_sm_order`]);
//! - PGRAPH FIFO access is enabled again before `sw_ctx_load`: starting FECS and GPCCS clears it,
//!   and FE then never drains the first bundle;
//! - `GR_CLK_GATE_CTRL` is left alone during the bundle replay, and the ctxsw reset does not force
//!   the FECS, GPCCS and BE clocks on: the code in #2277 saves its context on a Tesla P100
//!   without either.
//!
//! `sw_ctx_load`, `sw_bundle_init` and `sw_method_init` have the record layout of Nouveau's
//! `gr/sw_ctx.bin`, `gr/sw_bundle_init.bin` and `gr/sw_method_init.bin`.
//!
//! [`pascal_sm_order`]: crate::gpu::pascal_sm_order
use super::*;
use crate::gpu::pascal_sm_order::{PesMasks, MAX_DIST_WORDS, MAX_GPC_ID_WORDS};
use crate::le::idx;

/// PPCs per GPC (`gp100.c` `ppc_nr`).
pub const PPCS_PER_GPC: usize = 2;
/// Bundle buffer bytes (`gm107_grctx_generate_bundle`).
pub const BUNDLE_CB_BYTES: u32 = 0x3000;

/// `ctxgp100.c`: `bundle_min_gpm_fifo_depth`, `bundle_token_limit`, and the alpha and beta
/// attribute record counts with their maxima.
const GPM_FIFO_DEPTH: u32 = 0x180;
const TOKEN_LIMIT: u32 = 0x1080;
const ALPHA: u32 = 0x800;
const ALPHA_MAX: u32 = 0xc00;
const BETA: u32 = 0x440;
const BETA_MAX: u32 = 0x660;
/// Bytes of one attribute record.
const RECORD_BYTES: u32 = 32;

/// Words of a copied MAIN image, `(offset, value)`, that make it the context of a new channel
/// group. `0x84` is `compute_preemption_options` of nvgpu's `hw_ctxsw_prog_gp10b.h`: 1 is CTA,
/// the mode CUDA ends up with (it asks for CILP, which this path does not offer). The context
/// switch header's stale pointers and options are cleared so a clone cannot inherit state from
/// the golden context.
pub const CLONED_CONTEXT_HEADER: [(u64, u32); 12] = [
    (0x10, 0),
    (0x14, 0),
    (0x18, 0),
    (0x1c, 1),
    (0x20, 0),
    (0x28, 0),
    (0x2c, 0),
    (0x84, 1),
    (0xa4, 0),
    (0xa8, 0),
    (0xf4, 0),
    (0xf8, 0),
];

const FIFO_ACCESS: u32 = 0x40_0500;
const FIFO_ACCESS_ENABLE: u32 = 0x0001_0001;
/// Written between the ctxsw reset and the bind.
const SCC_CTXSW_INIT: u32 = 0x40_802c;
/// Factor of [`Patient`].
const DELAY_SCALE: u32 = 10;
const _: () = assert!(MAX_POLLS * DELAY_SCALE >= 2_000_000);
/// Records in one init list, at most.
const MAX_RECORDS: usize = 4096;

/// Attribute buffer bytes for `tpcs` TPCs in `gpcs` GPCs with at most `max_tpc_per_ppc` TPCs in a
/// PPC (`gp100_grctx_generate_attrib_cb_size`).
pub const fn attrib_cb_bytes(tpcs: u32, gpcs: u32, max_tpc_per_ppc: u32) -> u32 {
    let records = ALPHA_MAX * tpcs + BETA_MAX * PPCS_PER_GPC as u32 * gpcs * max_tpc_per_ppc;
    (records * RECORD_BYTES + 128) & !127
}

fn required_attrib_cb_bytes(regions: &GoldenRegions<'_>, pascal: &PascalTopology) -> u32 {
    attrib_cb_bytes(
        u32::from(regions.tpc_count),
        u32::from(regions.gpc_count),
        u32::from(pascal.max_tpc_per_ppc),
    )
}

/// The PES masks [`PesMasks::sm_order`] numbers the SMs from, or `None` for a PPC 2 (GP100 has
/// none) or masks that give no order.
pub(in crate::gpu) fn pes_masks(gpc_count: u8, pascal: &PascalTopology) -> Option<PesMasks> {
    let pes = PesMasks {
        gpcs: gpc_count,
        ppc_nr: PPCS_PER_GPC as u8,
        masks: pascal.ppc_tpc_masks,
    };
    pes.valid().then_some(pes)
}

/// Whether every record of `list` (`N` bytes each) passes `accept`; an empty, oversized or torn
/// list does not.
fn records_ok<const N: usize>(list: &[u8], accept: impl Fn(&[u8]) -> bool) -> bool {
    let (records, rest) = list.as_chunks::<N>();
    !records.is_empty()
        && records.len() <= MAX_RECORDS
        && rest.is_empty()
        && records.iter().all(|record| accept(record))
}

/// Whether `sw_ctx_load` is a non-empty bounded list of 12-byte `(addr, index, value)` records
/// targeting 4-byte-aligned PGRAPH registers (`0x40_0000..0x42_0000`), never `FIFO_ACCESS`,
/// with `index == 0`.
pub(crate) fn sw_ctx_load_ok(list: &[u8]) -> bool {
    records_ok::<12>(list, |record| {
        let address = idx::u32(record, 0);
        (0x40_0000..0x42_0000).contains(&address)
            && address & 3 == 0
            && address != FIFO_ACCESS
            && idx::u32(record, 4) == 0
    })
}

/// Whether `sw_bundle_init` is a non-empty bounded list of 8-byte `(addr, data)` records
/// with 17-bit bundle addresses (`addr < 0x2_0000`).
pub(crate) fn bundles_ok(list: &[u8]) -> bool {
    records_ok::<8>(list, |record| idx::u32(record, 0) < 0x2_0000)
}

/// Whether `sw_method_init` is a non-empty bounded list of 8-byte `(addr, data)` records
/// with zero top nibble (`addr >> 28 == 0`) and a class accepted by `class_ok`.
pub(crate) fn methods_ok(list: &[u8], class_ok: impl Fn(u16) -> bool) -> bool {
    records_ok::<8>(list, |record| {
        let address = idx::u32(record, 0);
        address >> 28 == 0 && class_ok(address as u16)
    })
}

/// Checks the init lists, the topology and the buffers before the first register access.
///
/// The lists come from a file, so each address must lie where its register sequence can only
/// reach PGRAPH: `0x40_0000..0x42_0000` for `sw_ctx_load`, a 17-bit bundle address, and a method
/// of a class GP100 has (2D `0x902d`, `PASCAL_A`, `PASCAL_COMPUTE_A`). `sw_ctx_load` may not write
/// the FIFO access word, which the bundles after it need enabled.
pub fn validate(
    regions: &GoldenRegions<'_>,
    pascal: &PascalTopology,
    cb: &GlobalCtxBuffers,
) -> Result<(), NvStatus> {
    validate_regions_gp10x(regions, pascal)?;
    let ctx_ok = sw_ctx_load_ok(regions.sw_ctx_load);
    let bundles_ok = bundles_ok(regions.sw_bundle_init);
    let methods_ok = methods_ok(regions.sw_method_init, |class_id| {
        matches!(class_id, 0x902d | 0xc097 | 0xc0c0)
    });
    let lists_ok = ctx_ok && bundles_ok && methods_ok && regions.sw_veid_bundle_init.is_empty();
    let buffers_ok = validate_global_cb_vas(cb)?
        && cb.bundle_cb_size == BUNDLE_CB_BYTES
        && cb.attrib_cb_size >= required_attrib_cb_bytes(regions, pascal);
    if !lists_ok || !buffers_ok || pes_masks(regions.gpc_count, pascal).is_none() {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    Ok(())
}

/// `gp100_grctx_generate_{pagepool,attrib_cb,attrib}`, `gm107_grctx_generate_bundle` and
/// `gk104_grctx_generate_unkn`. The inputs have passed [`validate`].
#[inline(never)]
fn program_global_ctx_buffers<I: Io>(
    io: &mut I,
    regions: &GoldenRegions<'_>,
    pascal: &PascalTopology,
    cb: &GlobalCtxBuffers,
) -> NvStatus {
    let sized = GlobalCtxBuffers {
        attrib_cb_size: required_attrib_cb_bytes(regions, pascal),
        ..*cb
    };
    let (attrib, attrib_size) = write_common_pagepool_and_bundle_cbs(io, &sized);
    for (register, value) in [
        (0x40_64c8, GPM_FIFO_DEPTH << 16 | TOKEN_LIMIT),
        (0x41_8810, 0x8000_0000 | attrib),
        (0x41_9848, 0x1000_0000 | attrib),
        (0x41_9c2c, 0x1000_0000 | attrib),
        (0x41_9b00, attrib),
        (0x41_9b04, attrib_size),
        (0x40_5830, BETA),
        (0x40_585c, ALPHA),
        (0x40_64c4, (ALPHA / 4) << 16 | 0xffff),
    ] {
        io.write32(register, value);
    }
    let beta = BETA * u32::from(pascal.max_tpc_per_ppc);
    let beta_max = BETA_MAX * u32::from(pascal.max_tpc_per_ppc);
    let mut alpha_offset = 0;
    let mut beta_offset = ALPHA_MAX * u32::from(regions.tpc_count);
    let gpcs = usize::from(regions.gpc_count);
    for (gpc, counts) in pascal.ppc_tpc_counts.iter().enumerate().take(gpcs) {
        for (ppc, &tpcs) in counts.iter().enumerate().take(PPCS_PER_GPC) {
            let tpcs = u32::from(tpcs);
            if tpcs == 0 {
                continue;
            }
            let base = GPC_UNICAST_BASE
                + gpc as u32 * GPC_STRIDE
                + PPC_IN_GPC_BASE
                + ppc as u32 * PPC_STRIDE;
            let slot = (gpc * PPCS_PER_GPC + ppc) as u32;
            for (register, value) in [
                (base + 0xc0, beta),
                (base + 0xf4, beta_offset),
                (base + 0xf0, beta),
                (base + 0xe4, ALPHA * tpcs),
                (base + 0xf8, alpha_offset),
                (0x41_8ea0 + slot * 4, beta),
            ] {
                io.write32(register, value);
            }
            beta_offset += beta_max;
            alpha_offset += ALPHA_MAX * tpcs;
        }
    }
    io.write32(0x41_8eec, 0);
    io.write32(0x41_befc, 0);
    enable_context_buffer_gates(io)
}

/// `gf100_grctx_generate_floorsweep` for GP100. The SM id registers of a TPC take its register
/// index, the work distributor tables its PES-aware number.
#[inline(never)]
fn program_floorsweep<I: Io>(
    io: &mut I,
    regions: &GoldenRegions<'_>,
    pascal: &PascalTopology,
) -> NvStatus {
    let Some(pes) = pes_masks(regions.gpc_count, pascal) else {
        return NvStatus::INVALID_ARGUMENT;
    };
    let mut dist = [0u32; MAX_DIST_WORDS];
    let mut gpc_ids = [0u32; MAX_GPC_ID_WORDS];
    let Some(order) = pes.sm_order().filter(|order| {
        order.len() == usize::from(regions.tpc_count)
            && order.fill_distributor_tables(u32::from(pascal.gpc_max), &mut dist, &mut gpc_ids)
    }) else {
        return NvStatus::INVALID_ARGUMENT;
    };
    for sm in 0..order.len() {
        let Some((gpc, tpc)) = order.get(sm).and_then(|slot| {
            let tpc = pes.logical_tpc(usize::from(slot.gpc), u32::from(slot.pes_tpc))?;
            Some((u32::from(slot.gpc), tpc))
        }) else {
            return NvStatus::INVALID_ARGUMENT;
        };
        let gpc_base = GPC_UNICAST_BASE + gpc * GPC_STRIDE;
        let tpc_base = gpc_base + TPC_IN_GPC_BASE + tpc * TPC_STRIDE;
        io.write32(tpc_base + 0x698, sm as u32);
        io.write32(gpc_base + 0xc10 + tpc * 4, sm as u32);
        io.write32(tpc_base + 0x088, sm as u32);
    }
    program_pascal_screen_tile_map(io, regions);
    program_pascal_skip_table_and_tpc_mask(io, regions, pascal);
    write_cwd_pd_tables(io, regions, order.len() as u32, &dist, &gpc_ids);
    NvStatus::OK
}

/// GP100 init-list replay on the bound context. The inputs have passed [`validate`].
fn replay_init_lists<I: Io>(
    io: &mut I,
    regions: &GoldenRegions<'_>,
    pascal: &PascalTopology,
    cb: &GlobalCtxBuffers,
) -> NvStatus {
    io.write32(FIFO_ACCESS, FIFO_ACCESS_ENABLE);
    let st = replay_init_lists_pascal(
        io,
        regions,
        |io| {
            let st = program_global_ctx_buffers(io, regions, pascal, cb);
            if st != NvStatus::OK {
                return st;
            }
            program_floorsweep(io, regions, pascal)
        },
        |io, saved_404154| {
            let st = replay_bundles(io, regions);
            io.write32(FE_CTXSW_HALT_REG, saved_404154);
            st
        },
    );
    if st != NvStatus::OK {
        return st;
    }
    // PGRAPH that dropped the writes would save an unusable image without any other sign.
    let bundle = (cb.bundle_cb_va >> 8) as u32;
    if io.read32(SCC_RM_BUNDLE_CB_BASE) != bundle
        || io.read32(SCC_RM_BUNDLE_CB_SIZE) != 0x8000_0000 | BUNDLE_CB_BYTES >> 8
    {
        return GENERIC;
    }
    NvStatus::OK
}

/// `Io` with longer delays. The parent module's waits give up after `MAX_POLLS` polls 1 us apart,
/// which is 0.2 s and the register reads. The code in #2277 gives GP100's FECS and GR 2 s, and so
/// does this, with the waits and the limits of the other chips left alone. The ctxsw reset's two
/// pauses grow from 3 to 30 us with it; #2277 has 10 us there.
struct Patient<'a, I>(&'a mut I);

impl<I: Io> Io for Patient<'_, I> {
    fn read32(&mut self, offset: u32) -> u32 {
        self.0.read32(offset)
    }
    fn read32_diag(&mut self, offset: u32) -> u32 {
        self.0.read32_diag(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) {
        self.0.write32(offset, value);
    }
    fn delay_us(&mut self, microseconds: u32) {
        self.0.delay_us(microseconds.saturating_mul(DELAY_SCALE));
    }
}

/// Creates the GP100 golden context in the context buffer of `inst_block_phys`, with FECS and
/// GPCCS running. Step 0 means the inputs were refused and no register was accessed.
pub fn create_golden_diag<I: Io>(
    io: &mut I,
    inst_block_phys: u64,
    regions: &GoldenRegions<'_>,
    pascal: &PascalTopology,
    cb: &GlobalCtxBuffers,
) -> GoldenOutcome {
    if let Err(status) = validate(regions, pascal, cb) {
        return GoldenOutcome {
            status,
            step: 0,
            fecs_mailbox0: 0,
            gr_status: 0,
            unload_failed: false,
        };
    }
    create_golden_diag_with(
        &mut Patient(io),
        inst_block_phys,
        ctxsw_reset_gm107,
        |io| io.write32(SCC_CTXSW_INIT, 1),
        |io| replay_init_lists(io, regions, pascal, cb),
    )
}

#[cfg(test)]
#[path = "gp100_tests.rs"]
mod tests;
