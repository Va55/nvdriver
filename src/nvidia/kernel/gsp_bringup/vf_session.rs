//! Foundation types, VMMU/region/channel-memory layout helpers, and VF client/channel/runlist
//! state-machine primitives for per-VF GA10x GSP-RM sessions (`1280-C1`, `1280-C2`).
//!
//! Nothing calls this module in production at this layer; follow-up `1280-C*` slices
//! wire the session container, VMMU provisioning/retirement, guest RM escapes,
//! and VFIO-PCI mediator entry points on top of these primitives.

#![cfg_attr(not(test), allow(dead_code))]

use crate::ga10x::is_ga10x_ambiguous_staged;
use crate::ga10x_gsp::{EBUSY, ENOMEM, ETIMEDOUT};
use core::sync::atomic::{AtomicU32, Ordering};
use nv_rs_abi::NvStatus;
use nv_rs_core::{
    gpu::{
        registers::RegisterIo,
        sriov_vgpu::{Gfid, VmmuGeometry, MAX_VF_VMMU_GFIDS},
    },
    le::idx::{put_u32 as wr32, put_u64 as wr64, u32 as rd32, u64 as rd64},
    rmapi::status,
};

pub(crate) const PF_CHIDS: u32 = 128;
pub(crate) const VF_CLIENTS_PER_GFID: usize = 16;
pub(crate) const VF_CHANNELS_PER_GFID: usize = 64;
pub(crate) const VF_CHIDS: u32 = 256;
pub(crate) const VF_CHANNEL_INSTANCE_BYTES: u64 = 0x1000;
pub(crate) const VF_CHANNEL_USERD_BYTES: u64 = 0x200;
pub(crate) const VF_DOORBELL_CHID_MASK: u32 = 0xfff;
pub(crate) const PLUGIN_HEAP_BYTES: u64 = 0x400_0000;
pub(crate) const VF_TEMPORARY_VAS_HANDLE: u32 = 0x7f00_0001;
pub(crate) const SET_PAGE_DIRECTORY_FLAGS_ALL_CHANNELS: u32 = 1 << 3;
pub(crate) const VF_RESERVATION_NEW: u32 = 0;
pub(crate) const VF_RESERVATION_SCRUBBING: u32 = 1;
pub(crate) const VF_RESERVATION_OWNED: u32 = 2;
pub(crate) const VF_RESERVATION_RETIRED: u32 = 3;

#[repr(transparent)]
pub(crate) struct VfReservation(AtomicU32);

impl VfReservation {
    pub(crate) fn state(&self) -> u32 {
        self.0.load(Ordering::Acquire)
    }

    pub(crate) fn set_state(&self, state: u32) {
        self.0.store(state, Ordering::Release);
    }

    pub(crate) fn released(&self) -> bool {
        matches!(self.state(), VF_RESERVATION_NEW | VF_RESERVATION_RETIRED)
    }
}

#[cfg(test)]
impl VfReservation {
    pub(crate) const fn new_for_test(state: u32) -> Self {
        Self(AtomicU32::new(state))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct GspVaSpace {
    pub(crate) client: u32,
    pub(crate) handle: u32,
    pub(crate) pde3: u64,
}

pub(crate) fn record_vas(spaces: &mut [GspVaSpace], client: u32, handle: u32, pde3: u64) -> bool {
    if client == 0 {
        return false;
    }
    let Some(i) = spaces
        .iter()
        .position(|s| s.client == client && s.handle == handle)
        .or_else(|| spaces.iter().position(|s| s.client == 0))
    else {
        return false;
    };
    spaces[i] = GspVaSpace {
        client,
        handle,
        pde3,
    };
    true
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct VfChannelBacking {
    pub(crate) gpa: u64,
    pub(crate) spa: u64,
    pub(crate) bytes: u64,
}

fn checked_spa_range(base: u64, limit: u64, offset: u64, bytes: u64) -> Option<u64> {
    if offset.checked_add(bytes)? > limit {
        return None;
    }
    let spa = base.checked_add(offset)?;
    spa.checked_add(bytes)?;
    Some(spa)
}

impl VfChannelBacking {
    pub(crate) const EMPTY: Self = Self {
        gpa: 0,
        spa: 0,
        bytes: 0,
    };

    pub(crate) fn address(self, offset: u64, bytes: u64) -> Option<u64> {
        checked_spa_range(self.spa, self.bytes, offset, bytes)
    }

    pub(crate) fn guest_address(self) -> Option<u64> {
        (self.bytes != 0).then_some(self.gpa)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StaleMark {
    pub(crate) function: u32,
    pub(crate) seq: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum RmObjectLifetime { Live, AllocUnconfirmed, FreeUnconfirmed }

impl RmObjectLifetime {
    pub(crate) fn after_alloc(reply: Result<u32, (i32, bool)>) -> Option<Self> {
        match reply {
            Ok(0) => Some(Self::Live),
            reply if is_ga10x_ambiguous_staged(reply) => Some(Self::AllocUnconfirmed),
            _ => None,
        }
    }

    pub(crate) fn observe_free(&mut self, ambiguous: bool) -> bool {
        let may_be_absent = *self != Self::Live;
        if ambiguous { *self = Self::FreeUnconfirmed; }
        may_be_absent
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct VfPageDirectoryHold {
    pub(crate) client: u32,
    pub(crate) device: u32,
    pub(crate) vaspace: u32,
    pub(crate) all_channels: bool,
    pub(crate) ch_id: u32,
    pub(crate) late_reply: Option<StaleMark>,
    pub(crate) free_pending: bool,
}

impl VfPageDirectoryHold {
    pub(crate) const fn covered_by(
        &self, client: u32, device: u32, vaspace: u32, all_channels: bool, ch_id: u32,
    ) -> bool {
        client != 0 && device != 0 && vaspace != 0
            && self.client == client && self.device == device && self.vaspace == vaspace
            && (all_channels || (!self.all_channels && self.ch_id == ch_id))
    }
}

fn complete_pending(pending: &mut bool, run: impl FnOnce() -> Result<(), i32>) -> Result<(), i32> {
    if *pending {
        run()?;
        *pending = false;
    }
    Ok(())
}

pub(crate) struct VfVmmuSlot {
    pub(crate) geometry: VmmuGeometry,
    pub(crate) base: u64,
    pub(crate) bytes: u64,
    pub(crate) heap: u64,
    pub(crate) reservation: Option<&'static VfReservation>,
    pub(crate) scrub_flush_pending: bool,
    pub(crate) vmmu_started: bool,
    pub(crate) ready: bool,
    pub(crate) pdb_flush_pending: bool,
    pub(crate) control_publication: Option<(u32, u32)>,
    pub(crate) control_publication_invalid_address: bool,
    pub(crate) page_directory_hold: Option<VfPageDirectoryHold>,
}

impl VfVmmuSlot {
    pub(crate) const fn empty(geometry: VmmuGeometry) -> Self {
        Self {
            geometry,
            base: 0,
            bytes: 0,
            heap: 0,
            reservation: None,
            scrub_flush_pending: false,
            vmmu_started: false,
            ready: false,
            pdb_flush_pending: false,
            control_publication: None,
            control_publication_invalid_address: false,
            page_directory_hold: None,
        }
    }

    pub(crate) fn set_control_publication(&mut self, publication: Option<(u32, u32)>) {
        self.control_publication = publication;
        self.control_publication_invalid_address = false;
    }

    pub(crate) fn spa(&self, gpa: u64, bytes: u64) -> Option<u64> {
        if !self.ready || bytes == 0 {
            return None;
        }
        checked_spa_range(self.base, self.bytes, gpa, bytes)
    }

    /// The VF's TLB is tagged by the PDB address its instance blocks hold, a GPA, as when the
    /// guest writes `NV_VIRTUAL_FUNCTION_PRIV_MMU_INVALIDATE_PDB` itself. `0` invalidates every
    /// PDB of the GFID.
    pub(crate) fn invalidate_pdb(&self, pdb_gpa: u64, reg_val: u32) -> Result<u64, NvStatus> {
        const ALL_PDB: u32 = 1 << 1;
        match (
            reg_val & ALL_PDB != 0 || pdb_gpa == 0,
            self.spa(pdb_gpa, 0x1000),
        ) {
            (true, _) => Ok(0),
            (false, Some(_)) => Ok(pdb_gpa),
            (false, None) => Err(status::INVALID_ADDRESS),
        }
    }

    pub(crate) fn channel_backing(
        &self,
        gpa: u64,
        bytes: u64,
        block_bytes: u64,
    ) -> Option<VfChannelBacking> {
        if block_bytes == 0 || bytes < block_bytes || !gpa.is_multiple_of(block_bytes) {
            return None;
        }
        Some(VfChannelBacking {
            gpa,
            spa: self.spa(gpa, bytes)?,
            bytes,
        })
    }

    pub(crate) fn scrubbing(&self) -> bool {
        self.reservation
            .is_some_and(|r| r.state() == VF_RESERVATION_SCRUBBING)
    }

    pub(crate) fn finish_retirement(&mut self) {
        let reservation = self.reservation;
        *self = Self::empty(self.geometry);
        if let Some(reservation) = reservation {
            reservation.set_state(VF_RESERVATION_RETIRED);
        }
    }

    pub(crate) fn complete_scrub_flush(
        &mut self,
        flush: impl FnOnce() -> Result<(), i32>,
    ) -> Result<(), i32> {
        complete_pending(&mut self.scrub_flush_pending, flush)
    }

    pub(crate) fn complete_pdb_flush(
        &mut self,
        publish: impl FnOnce() -> Result<(), i32>,
    ) -> Result<(), i32> {
        complete_pending(&mut self.pdb_flush_pending, publish)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct VfChildObject {
    pub(crate) parent: u32,
    pub(crate) handle: u32,
    pub(crate) lifetime: RmObjectLifetime,
}

impl VfChildObject {
    pub(crate) const EMPTY: Self = Self { parent: 0, handle: 0, lifetime: RmObjectLifetime::Live };

    pub(crate) fn after_alloc(parent: u32, handle: u32, reply: Result<u32, (i32, bool)>) -> Self {
        if parent == 0 || handle == 0 { return Self::EMPTY; }
        match RmObjectLifetime::after_alloc(reply) {
            Some(lifetime) => Self { parent, handle, lifetime },
            None => Self::EMPTY,
        }
    }

    pub(crate) fn tracked(&self) -> bool { self.handle != 0 }

    pub(crate) fn matches(&self, object: u32) -> bool { self.tracked() && self.handle == object }

    pub(crate) fn clear_if_covered(&mut self, root: bool, object: u32) {
        if root || (object != 0 && (self.handle == object || self.parent == object)) {
            *self = Self::EMPTY;
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct VfClient {
    pub(crate) handle: u32,
    pub(crate) guest: u32,
    pub(crate) device: u32,
    pub(crate) gfid: Gfid,
    pub(crate) root_lifetime: RmObjectLifetime,
    pub(crate) device_lifetime: RmObjectLifetime,
    pub(crate) pending_device: VfChildObject,
    pub(crate) temporary_vas: VfChildObject,
}

impl VfClient {
    pub(crate) const EMPTY: Self = Self {
        handle: 0, guest: 0, device: 0, gfid: Gfid::new(1).unwrap(),
        root_lifetime: RmObjectLifetime::Live, device_lifetime: RmObjectLifetime::Live,
        pending_device: VfChildObject::EMPTY, temporary_vas: VfChildObject::EMPTY,
    };

    pub(crate) fn is_active(&self) -> bool {
        self.handle != 0 && self.root_lifetime == RmObjectLifetime::Live
            && self.device_lifetime == RmObjectLifetime::Live && !self.pending_device.tracked()
    }

    pub(crate) fn check_device_alloc(&self, handle: u32) -> Result<(), NvStatus> {
        if self.handle == 0 { return Err(status::INVALID_CLIENT); }
        if handle == 0 { return Err(status::INVALID_OBJECT_HANDLE); }
        if handle == self.device { return Err(status::INSERT_DUPLICATE_NAME); }
        if self.device != 0 || self.pending_device.tracked() {
            return Err(status::INSUFFICIENT_RESOURCES);
        }
        Ok(())
    }

    pub(crate) fn record_device_alloc(
        &mut self, parent: u32, handle: u32, reply: Result<u32, (i32, bool)>,
    ) -> NvStatus {
        if self.handle == 0 { return status::INVALID_CLIENT; }
        if handle == 0 { return status::INVALID_OBJECT_HANDLE; }
        let st = rm_status(reply.map_err(|(err, _)| err));
        if st == NvStatus::OK {
            self.device = handle;
            self.device_lifetime = RmObjectLifetime::Live;
            self.pending_device = VfChildObject::EMPTY;
        } else {
            self.pending_device = VfChildObject::after_alloc(parent, handle, reply);
        }
        st
    }

    pub(crate) fn record_temporary_vas_alloc(
        &mut self, parent: u32, reply: Result<u32, (i32, bool)>,
    ) -> Result<u32, NvStatus> {
        if self.handle == 0 { return Err(status::INVALID_CLIENT); }
        if parent == 0 { return Err(status::INVALID_OBJECT_PARENT); }
        if self.temporary_vas.tracked() { return Err(status::INSUFFICIENT_RESOURCES); }
        let handle = VF_TEMPORARY_VAS_HANDLE;
        self.temporary_vas = VfChildObject::after_alloc(parent, handle, reply);
        let st = rm_status(reply.map_err(|(err, _)| err));
        if st == NvStatus::OK { Ok(handle) } else { Err(st) }
    }

    pub(crate) fn owns_channel(&self, object: u32, ch: &VfChannel) -> bool {
        self.handle != 0 && object != 0 && ch.client == self.handle
            && (object == self.handle || (self.device != 0 && object == self.device)
                || ch.handle == object || ch.parent == object)
    }

    pub(crate) fn free_status(
        &mut self, object: u32, reply: Result<u32, (i32, bool)>, channel_retry: bool,
    ) -> NvStatus {
        if self.handle == 0 { return status::INVALID_CLIENT; }
        if object == 0 { return status::INVALID_OBJECT_HANDLE; }
        let (root, device) = (object == self.handle, self.device != 0 && object == self.device);
        let ambiguous = is_ga10x_ambiguous_staged(reply);
        let retry = if root {
            self.root_lifetime.observe_free(ambiguous)
        } else if device {
            self.device_lifetime.observe_free(ambiguous)
        } else if self.pending_device.matches(object) {
            self.pending_device.lifetime.observe_free(ambiguous)
        } else if self.temporary_vas.matches(object) {
            self.temporary_vas.lifetime.observe_free(ambiguous)
        } else {
            channel_retry
        };
        let st = rm_status(reply.map_err(|(err, _)| err));
        if st == NvStatus::OK
            || (retry && (st == status::INVALID_OBJECT_HANDLE || (root && st == status::INVALID_CLIENT)))
        {
            if root {
                *self = Self::EMPTY;
            } else {
                if device {
                    self.device = 0;
                    self.device_lifetime = RmObjectLifetime::Live;
                }
                self.pending_device.clear_if_covered(false, object);
                self.temporary_vas.clear_if_covered(false, object);
            }
            return NvStatus::OK;
        }
        st
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum VfChannelPhase { Allocated, Retiring }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UserdUpdate { Followed, Unconfirmed, AwaitingReply(StaleMark) }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum UserdHold { Open, Unconfirmed { written: bool }, Disabled }

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct PendingPdbWrite { pub(crate) addr: u64, pub(crate) value: u64, pub(crate) active: bool }

impl PendingPdbWrite {
    pub(crate) const NONE: Self = Self { addr: 0, value: 0, active: false };
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct VfChannel {
    pub(crate) client: u32,
    pub(crate) handle: u32,
    pub(crate) parent: u32,
    pub(crate) gfid: Gfid,
    pub(crate) chid: u32,
    pub(crate) guest_chid: u32,
    pub(crate) runlist: u32,
    pub(crate) instance: VfChannelBacking,
    pub(crate) userd: VfChannelBacking,
    pub(crate) userd_lost: bool,
    pub(crate) userd_update: UserdUpdate,
    pub(crate) userd_hold: UserdHold,
    pub(crate) owned_method: u64,
    pub(crate) owned_method_bytes: u64,
    pub(crate) phase: VfChannelPhase,
    pub(crate) lifetime: RmObjectLifetime,
}

impl VfChannel {
    pub(crate) const EMPTY: Self = Self {
        client: 0, handle: 0, parent: 0, gfid: Gfid::new(1).unwrap(), chid: 0, guest_chid: 0,
        runlist: 0, instance: VfChannelBacking::EMPTY, userd: VfChannelBacking::EMPTY,
        userd_lost: false, userd_update: UserdUpdate::Followed, userd_hold: UserdHold::Open,
        owned_method: 0, owned_method_bytes: 0, phase: VfChannelPhase::Allocated,
        lifetime: RmObjectLifetime::Live,
    };

    pub(crate) fn work_submit_token(&self) -> u32 {
        ((self.runlist & 0x7f) << 16) | (self.guest_chid & VF_DOORBELL_CHID_MASK)
    }

    pub(crate) fn check_live(&self, tsg_free_pending: bool) -> Result<(), NvStatus> {
        if self.client == 0 || self.handle == 0
            || self.lifetime != RmObjectLifetime::Live || tsg_free_pending
        {
            return Err(status::INVALID_STATE);
        }
        Ok(())
    }
}

#[repr(transparent)]
pub(crate) struct VfChannels([VfChannel; VF_CHANNELS_PER_GFID * (MAX_VF_VMMU_GFIDS - 1)]);

impl VfChannels {
    pub(crate) const EMPTY: Self =
        Self([VfChannel::EMPTY; VF_CHANNELS_PER_GFID * (MAX_VF_VMMU_GFIDS - 1)]);

    pub(crate) fn partition(gfid: Gfid) -> core::ops::Range<usize> {
        let first = (gfid.get() as usize).saturating_sub(1).saturating_mul(VF_CHANNELS_PER_GFID);
        first..first.saturating_add(VF_CHANNELS_PER_GFID)
    }

    pub(crate) fn of(&self, gfid: Gfid) -> &[VfChannel] { &self.0[Self::partition(gfid)] }
    pub(crate) fn of_mut(&mut self, gfid: Gfid) -> &mut [VfChannel] { &mut self.0[Self::partition(gfid)] }
    pub(crate) fn get(&self, index: usize) -> Option<&VfChannel> { self.0.get(index) }
    pub(crate) fn get_mut(&mut self, index: usize) -> Option<&mut VfChannel> { self.0.get_mut(index) }

    pub(crate) fn free_slot(&self, gfid: Gfid) -> Option<usize> {
        let range = Self::partition(gfid);
        let rel = self.0[range.clone()].iter().position(|ch| ch.client == 0 && ch.handle == 0)?;
        range.start.checked_add(rel)
    }
}

impl core::ops::Index<usize> for VfChannels {
    type Output = VfChannel;
    fn index(&self, index: usize) -> &VfChannel { &self.0[index] }
}

impl core::ops::IndexMut<usize> for VfChannels {
    fn index_mut(&mut self, index: usize) -> &mut VfChannel { &mut self.0[index] }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct VfRunlist {
    pub(crate) pri: u32,
    pub(crate) chram: u32,
    pub(crate) config: u32,
    pub(crate) config_reg: u32,
    pub(crate) configured_gfids: u32,
    pub(crate) pending: bool,
}

impl VfRunlist {
    pub(crate) const EMPTY: Self = Self {
        pri: 0, chram: 0, config: 0, config_reg: 0, configured_gfids: 0, pending: false,
    };

    pub(crate) fn restore_gfid(
        &mut self, io: &mut impl RegisterIo, gfid: Gfid, restore_pf: bool,
    ) -> Result<(), NvStatus> {
        let bit = 1u32.checked_shl(gfid.get()).ok_or(status::INVALID_ARGUMENT)?;
        if restore_pf && self.configured_gfids & !bit != 0 {
            return Err(status::INVALID_STATE);
        }
        if self.configured_gfids & bit != 0 {
            if self.config_reg == 0 { return Err(status::INVALID_STATE); }
            let reg = gfid.get().checked_mul(4)
                .and_then(|off| self.config_reg.checked_add(off))
                .ok_or(status::INVALID_ADDRESS)?;
            io.write32(reg, 0)?;
            self.configured_gfids &= !bit;
        }
        if restore_pf && self.config_reg != 0 {
            io.write32(self.config_reg, self.config)?;
            self.config_reg = 0;
        }
        Ok(())
    }

    pub(crate) fn complete_patch(&mut self, submit: impl FnOnce() -> Result<(), i32>) -> Result<(), i32> {
        complete_pending(&mut self.pending, submit)
    }
}

pub(crate) fn gfid_chid_start(gfid: Gfid) -> u32 {
    PF_CHIDS + (gfid.get() - 1) * VF_CHIDS
}

/// The VF whose CHID range holds `chid`; the PF's own CHIDs belong to none.
pub(crate) fn gfid_for_chid(chid: u32) -> Option<Gfid> {
    Gfid::new(chid.checked_sub(PF_CHIDS)? / VF_CHIDS + 1)
}

pub(crate) fn vf_framebuffer_namespaces_disjoint(base: u64, bytes: u64) -> bool {
    base >= bytes
}

/// The top of user video memory a VF takes, `(base, bytes, plugin heap)`, segment-aligned.
/// The plugin heap below it must stay inside user video memory (`client_base` and up: below
/// lie the internal pool and the RM heap), so the VF's framebuffer does too.
pub(crate) fn vf_carve(
    seg: u64,
    vram_bytes: u64,
    client_base: u64,
    client_last: u64,
    heap_base: u64,
) -> Option<(u64, u64, u64)> {
    if vram_bytes == 0 || !seg.is_power_of_two() {
        return None;
    }
    let bytes = vram_bytes.div_ceil(seg).checked_mul(seg)?;
    let base = client_last.checked_add(1)?.checked_sub(bytes)? & !(seg - 1);
    let heap = base.checked_sub(PLUGIN_HEAP_BYTES)? & !(seg - 1);
    let heap_floor = heap_base.checked_add(0x20_0000)?;
    let inside = vf_framebuffer_namespaces_disjoint(base, bytes)
        && heap >= 0x1000_0000
        && heap >= client_base
        && heap > heap_floor;
    inside.then_some((base, bytes, heap))
}

#[inline(never)]
pub(crate) fn scrub_vf_framebuffer(
    base: u64,
    bytes: u64,
    mut zero: impl FnMut(u64, u64) -> bool,
) -> bool {
    const WINDOW_BYTES: u64 = 0x1_0000;
    if base.checked_add(bytes).is_none() {
        return false;
    }
    (0..bytes)
        .step_by(WINDOW_BYTES as usize)
        .all(|offset| zero(base + offset, (bytes - offset).min(WINDOW_BYTES)))
}

pub(crate) fn rm_status(rc: Result<u32, i32>) -> NvStatus {
    match rc {
        Ok(s) => NvStatus(s),
        Err(ENOMEM) => status::NO_MEMORY,
        Err(ETIMEDOUT) => status::TIMEOUT,
        Err(EBUSY) => status::BUSY_RETRY,
        Err(_) => status::INVALID_STATE,
    }
}

/// Validates `NV0080_CTRL_DMA_SET_PAGE_DIRECTORY_PARAMS` (`0x0080_1813`) for a VF:
/// when `flags.aperture == VIDMEM (0)`, verifies the guest-physical PDB address lies within
/// the VF's VMMU partition (`slot.spa`), while keeping the GPA intact because hardware VMMU
/// translates `NV_RAMIN_PAGE_DIR_BASE` (`inst+0x200`) for GFID!=0 channels.
pub(crate) fn validate_set_page_directory(slot: &VfVmmuSlot, params: &[u8]) -> Result<(), NvStatus> {
    if params.len() < 32 {
        return Err(status::INVALID_PARAM_STRUCT);
    }
    let aperture = rd32(params, 0x0c) & 0x3;
    if aperture == 0 {
        let gpa = rd64(params, 0x00);
        slot.spa(gpa, 0x1000).ok_or(status::INVALID_ADDRESS)?;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ChannelDescPlacement {
    Skip,
    Framebuffer,
    Virtual,
}

/// Where a guest channel descriptor (instance, USERD, RAMFC, method buffer, error notifiers, in
/// `NV_CHANNEL_ALLOC_PARAMS` order) lives. A full SR-IOV guest names its method buffer by its
/// BAR2 VA (`kernel_channel.c` `_kchannelSendChannelAllocRpc`), which passes to GSP-RM unchanged.
pub(crate) fn channel_desc_placement(
    index: usize,
    bytes: u64,
    aperture: u32,
) -> Result<ChannelDescPlacement, NvStatus> {
    const ADDR_FBMEM: u32 = 2;
    const ADDR_VIRTUAL: u32 = 4;
    const MTHDBUF: usize = 3;
    match (index, aperture) {
        _ if bytes == 0 => Ok(ChannelDescPlacement::Skip),
        (_, ADDR_FBMEM) => Ok(ChannelDescPlacement::Framebuffer),
        (MTHDBUF, ADDR_VIRTUAL) => Ok(ChannelDescPlacement::Virtual),
        (4.., _) => Ok(ChannelDescPlacement::Skip),
        _ => Err(NvStatus::NOT_SUPPORTED),
    }
}

pub(crate) fn write_channel_memdesc(
    p: &mut [u8],
    off: usize,
    spa: u64,
    bytes: u64,
    aperture: u32,
    cache: u32,
) {
    wr64(p, off, spa);
    wr64(p, off + 8, bytes);
    wr32(p, off + 16, aperture);
    wr32(p, off + 20, cache);
}

#[cfg(test)]
mod tests {
    use super::*;
    use nv_rs_core::gpu::{
        chip_arch::ArchFamily, registers::RegisterIo, sriov_vgpu::MAX_VF_VMMU_GFIDS,
    };

    const G1: Gfid = Gfid::new(1).unwrap();
    const G2: Gfid = Gfid::new(2).unwrap();

    fn ready_slot() -> VfVmmuSlot {
        struct GeometryRegisters;

        impl RegisterIo for GeometryRegisters {
            fn read32(&mut self, _: u32) -> Result<u32, NvStatus> {
                Ok((512 << 22) | 1)
            }

            fn write32(&mut self, _: u32, _: u32) -> Result<(), NvStatus> {
                unreachable!()
            }
        }

        let geometry = VmmuGeometry::read(&mut GeometryRegisters, ArchFamily::Ampere).unwrap();
        VfVmmuSlot {
            base: 0x1000_0000,
            bytes: 0x2000,
            ready: true,
            ..VfVmmuSlot::empty(geometry)
        }
    }

    #[test]
    fn channel_descriptors_and_accesses_fit_at_the_vf_boundary() {
        let slot = ready_slot();
        for (block_bytes, last_offset) in [
            (VF_CHANNEL_INSTANCE_BYTES, 0x690),
            (VF_CHANNEL_USERD_BYTES, 0x88),
        ] {
            let at_end = slot.bytes - block_bytes;
            let backing = slot.channel_backing(at_end, block_bytes, block_bytes).unwrap();
            assert_eq!(backing.guest_address(), Some(at_end));
            assert_eq!(backing.address(last_offset, 8), Some(slot.base + at_end + last_offset));
            assert_eq!(backing.address(block_bytes - 8, 8), Some(slot.base + slot.bytes - 8));
            assert_eq!(backing.address(block_bytes - 7, 8), None);
            assert_eq!(backing.address(u64::MAX, 8), None);
            assert!(slot.channel_backing(0, block_bytes, 0).is_none());
            assert!(slot.channel_backing(8, block_bytes, block_bytes).is_none());
            assert!(slot.channel_backing(at_end, block_bytes - 1, block_bytes).is_none());
            assert!(slot.channel_backing(at_end + 8, block_bytes, block_bytes).is_none());
            assert!(slot.channel_backing(at_end, block_bytes + 8, block_bytes).is_none());
        }
        assert_eq!(VfChannelBacking::EMPTY.guest_address(), None);
        assert_eq!(VfChannelBacking::EMPTY.address(0, 8), None);
        let hi = VfChannelBacking { gpa: 0, spa: u64::MAX - 4, bytes: 16 };
        assert_eq!((hi.address(0, 8), hi.address(8, 4)), (None, None));
    }

    #[test]
    fn chid_mapping_and_framebuffer_carve_enforce_bounds() {
        assert_eq!(gfid_for_chid(PF_CHIDS - 1), None);
        assert_eq!(gfid_for_chid(gfid_chid_start(G1)), Some(G1));
        assert_eq!(gfid_for_chid(gfid_chid_start(G2) - 1), Some(G1));
        assert_eq!(gfid_for_chid(gfid_chid_start(G2)), Some(G2));
        assert_eq!(gfid_for_chid(PF_CHIDS + (MAX_VF_VMMU_GFIDS as u32 - 1) * VF_CHIDS), None);

        assert!(vf_framebuffer_namespaces_disjoint(0x2000, 0x2000));
        assert!(!vf_framebuffer_namespaces_disjoint(0x1000, 0x2000));

        let seg = 0x1000_0000;
        let (base, bytes, heap) =
            vf_carve(seg, 0x3800_0000, 0x2000_0000, 0x1_ffff_ffff, 0x0100_0000).unwrap();
        assert_eq!((base, bytes, heap), (0x1_c000_0000, 0x4000_0000, 0x1_b000_0000));
        assert!(vf_carve(seg, 0x1_e000_0000, 0x2000_0000, 0x1_ffff_ffff, 0x0100_0000).is_none());
        assert!(vf_carve(0, 0x3800_0000, 0x2000_0000, 0x1_ffff_ffff, 0x0100_0000).is_none());
        assert!(vf_carve(0x3000_0000, 0x3800_0000, 0x2000_0000, 0x1_ffff_ffff, 0x0100_0000).is_none());
        assert!(vf_carve(seg, 0, 0x2000_0000, 0x1_ffff_ffff, 0x0100_0000).is_none());
        assert!(vf_carve(seg, 0x3800_0000, 0x2000_0000, u64::MAX, 0x0100_0000).is_none());
        assert!(vf_carve(seg, 0x3800_0000, 0x2000_0000, 0x1_ffff_ffff, u64::MAX - 0x10_0000).is_none());
    }

    #[test]
    fn slot_flushes_pdb_invalidation_and_retirement_state() {
        static RES: VfReservation = VfReservation::new_for_test(VF_RESERVATION_SCRUBBING);
        let mut slot = VfVmmuSlot {
            heap: 0x0c00_0000,
            reservation: Some(&RES),
            scrub_flush_pending: true,
            vmmu_started: true,
            pdb_flush_pending: true,
            control_publication_invalid_address: true,
            ..ready_slot()
        };
        assert_eq!(slot.heap, 0x0c00_0000);
        assert!(slot.vmmu_started && slot.scrubbing() && !RES.released());
        slot.set_control_publication(Some((1, 2)));
        assert_eq!(slot.control_publication, Some((1, 2)));
        assert!(!slot.control_publication_invalid_address);

        assert_eq!(slot.invalidate_pdb(0, 0), Ok(0));
        assert_eq!(slot.invalidate_pdb(0x1000, 0), Ok(0x1000));
        assert_eq!(slot.invalidate_pdb(0x1800, 0), Err(status::INVALID_ADDRESS));
        assert_eq!(slot.invalidate_pdb(0x3000, 0), Err(status::INVALID_ADDRESS));
        assert_eq!(slot.invalidate_pdb(0x3000, 1 << 1), Ok(0));

        assert_eq!(slot.complete_pdb_flush(|| Err(ETIMEDOUT)), Err(ETIMEDOUT));
        assert!(slot.pdb_flush_pending);
        assert_eq!(slot.complete_pdb_flush(|| Ok(())), Ok(()));
        assert!(!slot.pdb_flush_pending);
        assert_eq!(slot.complete_scrub_flush(|| Ok(())), Ok(()));
        assert!(!slot.scrub_flush_pending);

        RES.set_state(VF_RESERVATION_OWNED);
        assert!(!slot.scrubbing() && !RES.released());
        slot.finish_retirement();
        assert!(!slot.ready && slot.bytes == 0 && slot.reservation.is_none());
        assert!(RES.released());
    }

    #[test]
    fn set_page_directory_channel_placement_memdesc_scrub_and_vas() {
        let slot = VfVmmuSlot { base: 0x4000_0000, bytes: 0x8000_0000, ..ready_slot() };
        let mut vid = [0u8; 32];
        wr64(&mut vid, 0x00, 0x0012_3000);
        wr32(&mut vid, 0x0c, 0);
        assert_eq!(validate_set_page_directory(&slot, &vid), Ok(()));
        assert_eq!(validate_set_page_directory(&slot, &vid[..16]), Err(status::INVALID_PARAM_STRUCT));
        wr64(&mut vid, 0x00, 0x9000_0000);
        assert_eq!(validate_set_page_directory(&slot, &vid), Err(status::INVALID_ADDRESS));
        wr32(&mut vid, 0x0c, 1);
        assert_eq!(validate_set_page_directory(&slot, &vid), Ok(()));

        use ChannelDescPlacement::*;
        assert_eq!(channel_desc_placement(3, 0x1000, 4), Ok(Virtual));
        assert_eq!(channel_desc_placement(3, 0x1000, 2), Ok(Framebuffer));
        assert_eq!(channel_desc_placement(3, 0, 4), Ok(Skip));
        assert_eq!(channel_desc_placement(0, 0x1000, 4), Err(NvStatus::NOT_SUPPORTED));
        assert_eq!(channel_desc_placement(4, 0x1000, 1), Ok(Skip));

        let mut buf = [0u8; 24];
        write_channel_memdesc(&mut buf, 0, 0x1234, 0x1000, 2, 1);
        assert_eq!((rd64(&buf, 0), rd64(&buf, 8), rd32(&buf, 16), rd32(&buf, 20)), (0x1234, 0x1000, 2, 1));

        assert_eq!(rm_status(Ok(0)), NvStatus::OK);
        assert_eq!(rm_status(Err(ENOMEM)), status::NO_MEMORY);
        assert_eq!(rm_status(Err(ETIMEDOUT)), status::TIMEOUT);
        assert_eq!(rm_status(Err(EBUSY)), status::BUSY_RETRY);
        assert_eq!(rm_status(Err(-1)), status::INVALID_STATE);

        let (mut seen, mut windows, mut stop_calls, mut overflow_calls) = ([(0u64, 0u64); 3], 0usize, 0usize, 0usize);
        assert!(scrub_vf_framebuffer(0x1000_0000, 0x2_4000, |a, n| { seen[windows] = (a, n); windows += 1; true }));
        assert_eq!(seen, [(0x1000_0000, 0x1_0000), (0x1001_0000, 0x1_0000), (0x1002_0000, 0x4000)]);
        assert!(!scrub_vf_framebuffer(0x1000_0000, 0x2_4000, |_, _| { stop_calls += 1; stop_calls < 2 }));
        assert_eq!(stop_calls, 2);
        assert!(!scrub_vf_framebuffer(u64::MAX - 0x1000, 0x2_0000, |_, _| { overflow_calls += 1; true }));
        assert_eq!(overflow_calls, 0);

        let mut spaces = [GspVaSpace { client: 0, handle: 0, pde3: 0 }; 2];
        assert!(!record_vas(&mut spaces, 0, 2, 0xabcd));
        assert!(record_vas(&mut spaces, 1, 2, 0xabcd) && record_vas(&mut spaces, 1, 2, 0xef01));
        assert!(record_vas(&mut spaces, 2, 3, 0x1111) && !record_vas(&mut spaces, 3, 4, 0x2222));
        assert_eq!((spaces[0].pde3, spaces[1].client), (0xef01, 2));
    }

    #[test]
    fn page_directory_hold_coverage_and_sentinels() {
        let mark = StaleMark { function: 0x12, seq: 7 };
        let per_ch = VfPageDirectoryHold {
            client: 10, device: 20, vaspace: 30, all_channels: false, ch_id: 5,
            late_reply: Some(mark), free_pending: false,
        };
        assert_eq!(SET_PAGE_DIRECTORY_FLAGS_ALL_CHANNELS, 1 << 3);
        assert!(per_ch.covered_by(10, 20, 30, false, 5) && !per_ch.covered_by(10, 20, 30, false, 6));
        assert!(per_ch.covered_by(10, 20, 30, true, 99));
        assert!(!per_ch.covered_by(0, 20, 30, true, 5) && !per_ch.covered_by(10, 0, 30, true, 5));
        assert!(!per_ch.covered_by(10, 20, 0, true, 5));
        let mut slot = VfVmmuSlot { page_directory_hold: Some(VfPageDirectoryHold { all_channels: true, ..per_ch }), ..ready_slot() };
        let all_ch = slot.page_directory_hold.as_ref().unwrap();
        assert!(!all_ch.covered_by(10, 20, 30, false, 5) && all_ch.covered_by(10, 20, 30, true, 0));
        slot.finish_retirement();
        assert!(slot.page_directory_hold.is_none());
    }

    #[test]
    fn vf_client_and_child_object_lifecycle_and_sentinels() {
        assert_eq!(VF_CLIENTS_PER_GFID, 16);
        assert!(!VfChildObject::after_alloc(0, 1, Ok(0)).tracked());
        assert!(!VfChildObject::after_alloc(1, 0, Ok(0)).tracked());
        let mut child = VfChildObject::after_alloc(10, 20, Err((ETIMEDOUT, true)));
        assert_eq!(child.lifetime, RmObjectLifetime::AllocUnconfirmed);
        assert!(child.matches(20) && !child.matches(0));
        child.clear_if_covered(false, 0);
        assert!(child.tracked());
        child.clear_if_covered(false, 10);
        assert!(!child.tracked());

        let mut c = VfClient::EMPTY;
        assert!(!c.is_active() && c.check_device_alloc(0x80) == Err(status::INVALID_CLIENT));
        assert_eq!(c.record_device_alloc(1, 0x80, Ok(0)), status::INVALID_CLIENT);
        assert_eq!(c.record_temporary_vas_alloc(1, Ok(0)), Err(status::INVALID_CLIENT));
        assert_eq!(c.free_status(1, Ok(0), false), status::INVALID_CLIENT);

        c.handle = 0x100;
        assert!(c.is_active() && c.check_device_alloc(0) == Err(status::INVALID_OBJECT_HANDLE));
        assert_eq!(c.record_device_alloc(0x100, 0, Ok(0)), status::INVALID_OBJECT_HANDLE);
        assert_eq!(c.record_device_alloc(0x100, 0x80, Err((ETIMEDOUT, true))), status::TIMEOUT);
        assert!(!c.is_active() && c.pending_device.matches(0x80));
        assert_eq!(c.check_device_alloc(0x81), Err(status::INSUFFICIENT_RESOURCES));
        assert_eq!(c.free_status(0x80, Ok(status::INVALID_OBJECT_HANDLE.0), false), NvStatus::OK);
        assert!(c.is_active() && !c.pending_device.tracked());

        assert_eq!(c.check_device_alloc(0x80), Ok(()));
        assert_eq!(c.record_device_alloc(0x100, 0x80, Ok(0)), NvStatus::OK);
        assert_eq!(c.check_device_alloc(0x80), Err(status::INSERT_DUPLICATE_NAME));
        assert_eq!(c.record_temporary_vas_alloc(0, Ok(0)), Err(status::INVALID_OBJECT_PARENT));
        assert_eq!(c.record_temporary_vas_alloc(0x80, Ok(0)), Ok(VF_TEMPORARY_VAS_HANDLE));

        let ch = VfChannel { client: 0x100, handle: 0x300, parent: 0x200, ..VfChannel::EMPTY };
        assert!(c.owns_channel(0x100, &ch) && c.owns_channel(0x80, &ch));
        assert!(c.owns_channel(0x200, &ch) && c.owns_channel(0x300, &ch));
        assert!(!c.owns_channel(0, &ch) && !c.owns_channel(0x999, &ch));

        assert_eq!(c.free_status(0, Ok(0), false), status::INVALID_OBJECT_HANDLE);
        assert_eq!(c.free_status(0x100, Err((ETIMEDOUT, true)), false), status::TIMEOUT);
        assert_eq!(c.root_lifetime, RmObjectLifetime::FreeUnconfirmed);
        assert_eq!(c.free_status(0x100, Ok(status::INVALID_CLIENT.0), false), NvStatus::OK);
        assert!(!c.temporary_vas.tracked());
    }

    #[test]
    fn vf_client_successful_frees_reset_state_and_temporary_vas_guard() {
        let mut c = VfClient::EMPTY;
        c.handle = 0x100;
        assert_eq!(c.record_device_alloc(0x100, 0x80, Ok(0)), NvStatus::OK);
        assert_eq!(c.record_temporary_vas_alloc(0x80, Ok(0)), Ok(VF_TEMPORARY_VAS_HANDLE));
        assert_eq!(c.record_temporary_vas_alloc(0x80, Ok(0)), Err(status::INSUFFICIENT_RESOURCES));
        assert!(c.temporary_vas.matches(VF_TEMPORARY_VAS_HANDLE));

        assert_eq!(c.free_status(0x80, Ok(0), false), NvStatus::OK);
        assert_eq!((c.device, c.device_lifetime), (0, RmObjectLifetime::Live));
        assert!(!c.temporary_vas.tracked() && c.is_active());
        assert_eq!(c.check_device_alloc(0x81), Ok(()));

        assert_eq!(c.record_device_alloc(0x100, 0x81, Ok(0)), NvStatus::OK);
        assert_eq!(c.free_status(0x100, Ok(0), false), NvStatus::OK);
        assert_eq!(c, VfClient::EMPTY);
        assert!(!c.is_active());
        assert_eq!(c.check_device_alloc(0x81), Err(status::INVALID_CLIENT));
    }

    #[test]
    fn vf_channels_partitions_tokens_live_and_capacity() {
        let mut chs = VfChannels::EMPTY;
        assert_eq!(VfChannels::partition(G1), 0..VF_CHANNELS_PER_GFID);
        assert_eq!(VfChannels::partition(G2), VF_CHANNELS_PER_GFID..2 * VF_CHANNELS_PER_GFID);
        assert_eq!((chs.free_slot(G1), chs.free_slot(G2)), (Some(0), Some(VF_CHANNELS_PER_GFID)));
        assert!(chs.get(VF_CHANNELS_PER_GFID * (MAX_VF_VMMU_GFIDS - 1)).is_none());

        for (i, ch) in chs.of_mut(G1).iter_mut().enumerate() {
            (ch.client, ch.handle) = (0x100, 0x200 + i as u32);
        }
        assert_eq!((chs.free_slot(G1), chs.of(G1).len()), (None, VF_CHANNELS_PER_GFID));
        assert_eq!(chs.free_slot(G2), Some(VF_CHANNELS_PER_GFID));

        let ch = chs.get_mut(0).unwrap();
        (ch.runlist, ch.guest_chid) = (0x85, 0x1abc);
        ch.phase = VfChannelPhase::Retiring;
        ch.userd_update = UserdUpdate::Unconfirmed;
        ch.userd_update = UserdUpdate::AwaitingReply(StaleMark { function: 1, seq: 2 });
        ch.userd_hold = UserdHold::Unconfirmed { written: true };
        ch.userd_hold = UserdHold::Disabled;
        assert_eq!(chs[0].work_submit_token(), (0x05 << 16) | 0x0abc);
        assert_eq!((chs[0].check_live(false), chs[0].check_live(true)), (Ok(()), Err(status::INVALID_STATE)));
        chs[0].lifetime = RmObjectLifetime::FreeUnconfirmed;
        assert_eq!(chs[0].check_live(false), Err(status::INVALID_STATE));
        assert_eq!(VfChannel::EMPTY.check_live(false), Err(status::INVALID_STATE));
        assert!(!PendingPdbWrite::NONE.active);
    }

    #[test]
    fn vf_runlist_restore_gfid_and_complete_patch() {
        struct LogIo { writes: [(u32, u32); 4], len: usize, fail_on: Option<usize> }
        impl RegisterIo for LogIo {
            fn read32(&mut self, _: u32) -> Result<u32, NvStatus> { unreachable!() }
            fn write32(&mut self, reg: u32, val: u32) -> Result<(), NvStatus> {
                if self.fail_on == Some(self.len) { return Err(status::INVALID_STATE); }
                self.writes[self.len] = (reg, val);
                self.len += 1;
                Ok(())
            }
        }
        let mut io = LogIo { writes: [(0, 0); 4], len: 0, fail_on: Some(0) };
        let mut rl = VfRunlist {
            config: 0xdead_beef, config_reg: 0x3000,
            configured_gfids: (1 << G1.get()) | (1 << G2.get()), pending: true, ..VfRunlist::EMPTY
        };
        assert_eq!(rl.restore_gfid(&mut io, G1, false), Err(status::INVALID_STATE));
        assert_eq!(rl.configured_gfids, (1 << G1.get()) | (1 << G2.get()));
        io.fail_on = None;
        assert_eq!(rl.restore_gfid(&mut io, G1, false), Ok(()));
        assert_eq!((rl.configured_gfids, rl.config_reg), (1 << G2.get(), 0x3000));
        assert_eq!(rl.restore_gfid(&mut io, G2, true), Ok(()));
        assert_eq!((rl.configured_gfids, rl.config_reg), (0, 0));
        assert_eq!(&io.writes[..io.len], &[(0x3004, 0), (0x3008, 0), (0x3000, 0xdead_beef)]);

        let mut pf = VfRunlist {
            config: 0xbeef, config_reg: 0x3000,
            configured_gfids: (1 << G1.get()) | (1 << G2.get()), ..VfRunlist::EMPTY
        };
        assert_eq!(pf.restore_gfid(&mut io, G1, true), Err(status::INVALID_STATE));
        assert_eq!((pf.configured_gfids, pf.config_reg, io.len), ((1 << G1.get()) | (1 << G2.get()), 0x3000, 3));
        let mut bad = VfRunlist { config_reg: 0, configured_gfids: 1 << G1.get(), ..VfRunlist::EMPTY };
        assert_eq!(bad.restore_gfid(&mut io, G1, false), Err(status::INVALID_STATE));
        let mut ovf = VfRunlist { config_reg: u32::MAX, configured_gfids: 1 << G1.get(), ..VfRunlist::EMPTY };
        assert_eq!(ovf.restore_gfid(&mut io, G1, false), Err(status::INVALID_ADDRESS));
        assert_eq!(rl.complete_patch(|| Err(ETIMEDOUT)), Err(ETIMEDOUT));
        assert!(rl.pending && rl.complete_patch(|| Ok(())).is_ok() && !rl.pending);
    }
}
