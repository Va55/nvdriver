//! Pascal (`GP104` / `GP106`) PGRAPH netlist & standalone GR init-list decoding,
//! `gp106_gr_init` wiring, and golden context save.

use super::{
    gp106_gr_init::{self, Topology},
    gr_global_buffers::{self, Family, GP104_FAMILY, GP106_FAMILY},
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

fn require_aligned_slice(bytes: &[u8], id: u32, stride: usize) -> Result<&[u8], NetlistError> {
    if bytes.is_empty() || !bytes.len().is_multiple_of(stride) {
        return Err(NetlistError::InvalidRegionAlignment(id));
    }
    Ok(bytes)
}

fn validate_nonctx(bytes: &[u8]) -> Result<&[u8], NetlistError> {
    if !gp106_gr_init::sw_nonctx_ok(bytes) {
        return Err(NetlistError::InvalidNonCtx);
    }
    Ok(bytes)
}

fn validate_veid_bundle_init(bytes: &[u8]) -> Result<&[u8], NetlistError> {
    if !bytes.len().is_multiple_of(8) {
        return Err(NetlistError::InvalidRegionAlignment(
            REGION_SW_VEID_BUNDLE_INIT,
        ));
    }
    if !bytes.is_empty() && !gr_golden::gp100::bundles_ok(bytes) {
        return Err(NetlistError::InvalidBundleInit);
    }
    Ok(bytes)
}

fn validate_bundle_init(bytes: &[u8]) -> Result<&[u8], NetlistError> {
    let bytes = require_aligned_slice(bytes, REGION_SW_BUNDLE_INIT, 8)?;
    if !gr_golden::gp100::bundles_ok(bytes) {
        return Err(NetlistError::InvalidBundleInit);
    }
    Ok(bytes)
}

fn validate_ctx_load(bytes: &[u8]) -> Result<&[u8], NetlistError> {
    let bytes = require_aligned_slice(bytes, REGION_SW_CTX_LOAD, 12)?;
    if !gr_golden::gp100::sw_ctx_load_ok(bytes) {
        return Err(NetlistError::InvalidCtxLoad);
    }
    Ok(bytes)
}

fn validate_method_init(bytes: &[u8]) -> Result<&[u8], NetlistError> {
    let bytes = require_aligned_slice(bytes, REGION_SW_METHOD_INIT, 8)?;
    if !gr_golden::gp100::methods_ok(bytes, |class_id| {
        matches!(class_id, 0x902d | 0xc197 | 0xc1c0)
    }) {
        return Err(NetlistError::InvalidMethodInit);
    }
    Ok(bytes)
}

impl<'a> NetlistInitLists<'a> {
    /// Validates standalone Pascal (`GP104` / `GP106`) GR init lists (such as `linux-firmware`
    /// `nvidia/gp106/gr/sw_{nonctx,bundle_init,ctx,method_init}.bin`) before any MMIO.
    pub fn from_slices(
        sw_nonctx: &'a [u8],
        sw_bundle_init: &'a [u8],
        sw_ctx_load: &'a [u8],
        sw_method_init: &'a [u8],
        sw_veid_bundle_init: &'a [u8],
    ) -> Result<Self, NetlistError> {
        let sw_nonctx = validate_nonctx(sw_nonctx)?;
        let sw_veid_bundle_init = validate_veid_bundle_init(sw_veid_bundle_init)?;
        let sw_bundle_init = validate_bundle_init(sw_bundle_init)?;
        let sw_ctx_load = validate_ctx_load(sw_ctx_load)?;
        let sw_method_init = validate_method_init(sw_method_init)?;
        Ok(Self {
            sw_nonctx,
            sw_bundle_init,
            sw_ctx_load,
            sw_method_init,
            sw_veid_bundle_init,
        })
    }

    /// Parses and validates all GR init lists from a decoded Pascal netlist before any MMIO.
    pub fn parse(netlist_bytes: &'a [u8]) -> Result<Self, NetlistError> {
        let nl = Netlist::parse(netlist_bytes, NETLIST_LIMITS).map_err(NetlistError::Parse)?;
        let sw_nonctx = validate_nonctx(
            nl.get(REGION_SW_NONCTX)
                .ok_or(NetlistError::MissingRegion(REGION_SW_NONCTX))?
                .bytes,
        )?;
        let sw_veid_bundle_init = validate_veid_bundle_init(
            nl.get(REGION_SW_VEID_BUNDLE_INIT)
                .map_or(&[][..], |r| r.bytes),
        )?;
        let sw_bundle_init = validate_bundle_init(
            nl.get(REGION_SW_BUNDLE_INIT)
                .ok_or(NetlistError::MissingRegion(REGION_SW_BUNDLE_INIT))?
                .bytes,
        )?;
        let sw_ctx_load = validate_ctx_load(
            nl.get(REGION_SW_CTX_LOAD)
                .ok_or(NetlistError::MissingRegion(REGION_SW_CTX_LOAD))?
                .bytes,
        )?;
        let sw_method_init = validate_method_init(
            nl.get(REGION_SW_METHOD_INIT)
                .ok_or(NetlistError::MissingRegion(REGION_SW_METHOD_INIT))?
                .bytes,
        )?;
        Ok(Self {
            sw_nonctx,
            sw_bundle_init,
            sw_ctx_load,
            sw_method_init,
            sw_veid_bundle_init,
        })
    }
}

/// Builds Pascal [`GlobalCtxBuffers`] for a `gr_global_buffers::Family` using stock pre-InitLocked
/// maximum TPC sizing.
pub const fn global_ctx_buffers_for_family(
    family: &Family,
    bundle_cb_va: u64,
    pagepool_va: u64,
    attrib_cb_va: u64,
) -> Option<GlobalCtxBuffers> {
    let (Some(bundle), Some(max_tpcs)) = (
        gr_global_buffers::bundle_cb(family),
        gr_global_buffers::tpcs_before_init(&family.chip),
    ) else {
        return None;
    };
    let Some(attrib) = gr_global_buffers::attribute_cb(family, max_tpcs, family.chip.id_14) else {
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

/// Builds GP104 [`GlobalCtxBuffers`] using stock `GP104_FAMILY` sizes (`0x3000`, `0x627400`).
pub const fn global_ctx_buffers(
    bundle_cb_va: u64,
    pagepool_va: u64,
    attrib_cb_va: u64,
) -> Option<GlobalCtxBuffers> {
    global_ctx_buffers_for_family(&GP104_FAMILY, bundle_cb_va, pagepool_va, attrib_cb_va)
}

/// Builds GP106 [`GlobalCtxBuffers`] using stock `GP106_FAMILY` sizes (`0x3000`, `0x207c00`).
pub const fn gp106_global_ctx_buffers(
    bundle_cb_va: u64,
    pagepool_va: u64,
    attrib_cb_va: u64,
) -> Option<GlobalCtxBuffers> {
    global_ctx_buffers_for_family(&GP106_FAMILY, bundle_cb_va, pagepool_va, attrib_cb_va)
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
