//! GP104 (Tesla P4) PGRAPH netlist decoding, `gp106_gr_init` wiring, and golden context save.

use super::{
    gp106_gr_init::{self, Topology},
    gr_global_buffers::{self, GP104_FAMILY},
    gr_golden::{self, GlobalCtxBuffers, GoldenOutcome, GoldenRegions, Io},
    gr_netlist::{self, Limits, Netlist},
};
use nv_rs_abi::NvStatus;

/// GP104 netlist descriptor in `gp104-runtime.fw` (`580.178.04`, `wpr_blob::GP104_RECORDS.netlist`).
pub const GP104_NETLIST_DESCRIPTOR: u32 = 0x0114_84f8;
pub const REGION_SW_BUNDLE_INIT: u32 = 4;
pub const REGION_SW_CTX_LOAD: u32 = 5;
pub const REGION_SW_NONCTX: u32 = 6;
pub const REGION_SW_METHOD_INIT: u32 = 7;
pub const REGION_SW_VEID_BUNDLE_INIT: u32 = 0x1c;
pub const NETLIST_LIMITS: Limits = Limits {
    max_bytes: 0x10_0000,
    max_regions: 64,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetlistError {
    Parse(gr_netlist::Error),
    MissingRegion(u32),
    InvalidNonCtx,
    InvalidCtxLoad,
    InvalidBundleInit,
    InvalidMethodInit,
    InvalidRegionAlignment(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NetlistInitLists<'a> {
    pub sw_nonctx: &'a [u8],
    pub sw_bundle_init: &'a [u8],
    pub sw_ctx_load: &'a [u8],
    pub sw_method_init: &'a [u8],
    pub sw_veid_bundle_init: &'a [u8],
}

fn require_aligned<'a>(nl: &Netlist<'a>, id: u32, stride: usize) -> Result<&'a [u8], NetlistError> {
    let bytes = nl.get(id).ok_or(NetlistError::MissingRegion(id))?.bytes;
    if bytes.is_empty() || !bytes.len().is_multiple_of(stride) {
        return Err(NetlistError::InvalidRegionAlignment(id));
    }
    Ok(bytes)
}

impl<'a> NetlistInitLists<'a> {
    /// Parses and validates all GR init lists from a decoded GP104 netlist before any MMIO.
    pub fn parse(netlist_bytes: &'a [u8]) -> Result<Self, NetlistError> {
        let nl = Netlist::parse(netlist_bytes, NETLIST_LIMITS).map_err(NetlistError::Parse)?;
        let sw_nonctx = nl
            .get(REGION_SW_NONCTX)
            .ok_or(NetlistError::MissingRegion(REGION_SW_NONCTX))?
            .bytes;
        if !gp106_gr_init::sw_nonctx_ok(sw_nonctx) {
            return Err(NetlistError::InvalidNonCtx);
        }
        let sw_veid_bundle_init = match nl.get(REGION_SW_VEID_BUNDLE_INIT) {
            Some(r) if !r.bytes.len().is_multiple_of(8) => {
                return Err(NetlistError::InvalidRegionAlignment(
                    REGION_SW_VEID_BUNDLE_INIT,
                ));
            }
            Some(r) if !r.bytes.is_empty() && !gr_golden::gp100::bundles_ok(r.bytes) => {
                return Err(NetlistError::InvalidBundleInit);
            }
            Some(r) => r.bytes,
            None => &[],
        };
        let sw_bundle_init = require_aligned(&nl, REGION_SW_BUNDLE_INIT, 8)?;
        if !gr_golden::gp100::bundles_ok(sw_bundle_init) {
            return Err(NetlistError::InvalidBundleInit);
        }
        let sw_ctx_load = require_aligned(&nl, REGION_SW_CTX_LOAD, 12)?;
        if !gr_golden::gp100::sw_ctx_load_ok(sw_ctx_load) {
            return Err(NetlistError::InvalidCtxLoad);
        }
        let sw_method_init = require_aligned(&nl, REGION_SW_METHOD_INIT, 8)?;
        if !gr_golden::gp100::methods_ok(sw_method_init, |class_id| {
            matches!(class_id, 0x902d | 0xc197 | 0xc1c0)
        }) {
            return Err(NetlistError::InvalidMethodInit);
        }
        Ok(Self {
            sw_nonctx,
            sw_bundle_init,
            sw_ctx_load,
            sw_method_init,
            sw_veid_bundle_init,
        })
    }
}

/// Builds GP104 [`GlobalCtxBuffers`] using stock `GP104_FAMILY` sizes (`0x3000`, `0x627400`).
pub const fn global_ctx_buffers(
    bundle_cb_va: u64,
    pagepool_va: u64,
    attrib_cb_va: u64,
) -> Option<GlobalCtxBuffers> {
    let (Some(bundle), Some(max_tpcs)) = (
        gr_global_buffers::bundle_cb(&GP104_FAMILY),
        gr_global_buffers::tpcs_before_init(&GP104_FAMILY.chip),
    ) else {
        return None;
    };
    let Some(attrib) =
        gr_global_buffers::attribute_cb(&GP104_FAMILY, max_tpcs, GP104_FAMILY.chip.id_14)
    else {
        return None;
    };
    Some(GlobalCtxBuffers {
        bundle_cb_va,
        bundle_cb_size: bundle.bytes,
        pagepool_va,
        attrib_cb_va,
        attrib_cb_size: attrib.bytes,
    })
}

pub fn init_gr<I: Io>(io: &mut I, lists: &NetlistInitLists<'_>) -> Result<Topology, NvStatus> {
    gp106_gr_init::init(io, lists.sw_nonctx)
}

pub fn golden_regions<'a>(topology: &Topology, lists: &NetlistInitLists<'a>) -> GoldenRegions<'a> {
    GoldenRegions {
        sw_bundle_init: lists.sw_bundle_init,
        sw_ctx_load: lists.sw_ctx_load,
        sw_method_init: lists.sw_method_init,
        sw_veid_bundle_init: lists.sw_veid_bundle_init,
        ..topology.regions()
    }
}

pub fn create_golden<I: Io>(
    io: &mut I,
    inst_block_phys: u64,
    topology: &Topology,
    lists: &NetlistInitLists<'_>,
    global_cbs: &GlobalCtxBuffers,
) -> GoldenOutcome {
    let regions = golden_regions(topology, lists);
    gr_golden::create_golden_diag_gp10x(io, inst_block_phys, &regions, &topology.pascal, global_cbs)
}

#[cfg(test)]
#[path = "gp104_gr_boot_tests.rs"]
mod tests;
