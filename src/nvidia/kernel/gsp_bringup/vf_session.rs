//! Foundation types, VMMU/region/channel-memory layout helpers, VF client/channel/runlist
//! state-machine primitives, [`VfSession`] / runlist programming, and guest escape translation
//! and root/PD/context/PDE helpers for per-VF GA10x GSP-RM sessions (`1280-C1`..`1280-C4b`).
//!
//! Nothing calls this module in production at this layer; follow-up `1280-C*` slices
//! wire VMMU provisioning/retirement, guest RM escapes, and VFIO-PCI mediator entry
//! points on top of these primitives.

#![cfg_attr(not(test), allow(dead_code))]

use super::GspPciHost;
use crate::ga10x::{self, Ga10xGpu, is_ga10x_ambiguous_staged};
use crate::ga10x_gsp::{EBUSY, EIO, ENOMEM, ETIMEDOUT, Regs};
#[cfg(not(test))]
use crate::gsp_quarantine::NodeLockGuard;
use crate::ga10x_mem::{self, Ga10xMem};
use crate::rmapi_node;
use core::ffi::c_void;
use core::sync::atomic::{AtomicU32, Ordering};
use nv_rs_abi::NvStatus;
use nv_rs_core::{
    gpu::{
        bar0_poll::is_pri_fault_word,
        chip_arch::ArchFamily,
        gsp_rpc::func,
        kchan::copy_engine_nv2080_type,
        registers::RegisterIo,
        sriov_vgpu::{Gfid, PerGfid, VmmuGeometry, VmmuOwnership, MAX_VF_VMMU_GFIDS},
        vf_client_fields::{self, ClientFields},
    },
    le::{get as le_get, idx::{copy, put_u32 as wr32, put_u64 as wr64, u16 as rd16, u32 as rd32, u64 as rd64, zero}},
    rmapi::{r620_translate::CMD_BINARY_API_108, status},
    vgpu_mediator::{
        CTRL_CMD_DMA_SET_PAGE_DIRECTORY, CTRL_CMD_DMA_UNSET_PAGE_DIRECTORY,
        CTRL_CMD_GPU_INITIALIZE_CTX, CTRL_CMD_GPU_PROMOTE_CTX,
    },
};

pub(crate) const PF_CHIDS: u32 = 128;
pub(crate) const VF_CLIENTS_PER_GFID: usize = 16;
pub(crate) const VF_CHANNELS_PER_GFID: usize = 64;
pub(crate) const VF_CHIDS: u32 = 256;
pub(crate) const VF_CHANNEL_INSTANCE_BYTES: u64 = 0x1000;
pub(crate) const VF_CHANNEL_USERD_BYTES: u64 = 0x200;
pub(crate) const VF_DOORBELL_CHID_MASK: u32 = 0xfff;
pub(crate) const GA100_RUNLIST_CFG: u32 = 0x280;
pub(crate) const GA10X_RUNLIST_CFG: u32 = 0x300;
pub(crate) const VF_INVALIDATE_GFID: u32 = 0x0010_0e68;
pub(crate) const PLUGIN_HEAP_BYTES: u64 = 0x400_0000;
pub(crate) const COPY_PDES_BYTES: usize = 184;
pub(crate) const VF_TEMPORARY_VAS_HANDLE: u32 = 0x7f00_0001;
pub(crate) const SET_PAGE_DIRECTORY_FLAGS_ALL_CHANNELS: u32 = 1 << 3;
pub(crate) const GR_ENGINES: usize = 8;
pub(crate) const GET_GLOBAL_SM_ORDER: u32 = 0x2080_0a22;
pub(crate) const STATIC_KGR_GET_FLOORSWEEPING_MASKS: u32 = 0x2080_0a26;
pub(crate) const STATIC_KGR_GET_INFO: u32 = 0x2080_0a2a;
pub(crate) const GR_INFO_GUEST_BYTES: usize = 0xfc0;
pub(crate) const SM_ORDER_580_ENTRIES: usize = 240;
pub(crate) const SM_ORDER_580_ENTRY_BYTES: usize = 18;
pub(crate) const SM_ORDER_580_STRIDE: usize = SM_ORDER_580_ENTRIES * SM_ORDER_580_ENTRY_BYTES + 4;
pub(crate) const SM_ORDER_GUEST_ENTRY_BYTES: usize = 20;
pub(crate) const SM_ORDER_GUEST_STRIDE: usize = 512 * SM_ORDER_GUEST_ENTRY_BYTES + 4;
pub(crate) const SM_ORDER_GUEST_BYTES: usize = GR_ENGINES * SM_ORDER_GUEST_STRIDE;
/// Guest device-info entry (`engineData[18]` + 36-byte tail shared across firmware layouts).
pub(crate) const DEVICE_INFO_GUEST_ENTRY: usize = 108;
pub(crate) const DEVICE_INFO_TAIL: usize = 36;
/// The guest's `NV2080_CTRL_INTERNAL_STATIC_GR_FLOORSWEEPING_MASKS`: 64 GPCs, no gfx fields.
pub(crate) const FLOORSWEEPING_GUEST_STRIDE: usize = 1416;
pub(crate) const VF_RESERVATION_NEW: u32 = 0;
pub(crate) const VF_RESERVATION_SCRUBBING: u32 = 1;
pub(crate) const VF_RESERVATION_OWNED: u32 = 2;
pub(crate) const VF_RESERVATION_RETIRED: u32 = 3;
/// `NV_CHRAM_CHANNEL`: `ENABLE` (bit 1), and the `UPDATE` values that clear or set it (ga100 `dev_runlist.h`).
pub(crate) const CHRAM_ENABLE: u32 = 1 << 1;
pub(crate) const CHRAM_UPDATE_ENABLE_CHANNEL: u32 = 0x2;
pub(crate) const CHRAM_UPDATE_DISABLE_CHANNEL: u32 = 0x3;
pub(crate) const VGPU_STATIC_DATA_BYTES: usize = 77_500;
pub(crate) const VGPU_GR_STATIC_INFO_BYTES: usize = 134_512;

/// The channel RAM of a runlist, where a channel is enabled for scheduling.
pub(crate) trait ChannelRam {
    fn read(&self, reg: u32) -> Result<u32, i32>;
    fn write(&self, reg: u32, value: u32) -> Result<(), i32>;
}

impl ChannelRam for Regs {
    fn read(&self, reg: u32) -> Result<u32, i32> { self.rd_checked(reg) }
    fn write(&self, reg: u32, value: u32) -> Result<(), i32> { self.wr_checked(reg, value) }
}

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

    pub(crate) const fn owned_for_test() -> Self {
        Self(AtomicU32::new(VF_RESERVATION_OWNED))
    }

    pub(crate) const fn scrubbing_for_test() -> Self {
        Self(AtomicU32::new(VF_RESERVATION_SCRUBBING))
    }

    pub(crate) fn own_for_test(&self) {
        self.set_state(VF_RESERVATION_OWNED);
    }

    pub(crate) fn released_for_test(&self) -> bool {
        self.released()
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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

pub(crate) struct VfSession {
    pub(crate) slots: PerGfid<VfVmmuSlot>,
    pub(crate) vmmu_ownership: VmmuOwnership,
    pub(crate) clients: [VfClient; VF_CLIENTS_PER_GFID * (MAX_VF_VMMU_GFIDS - 1)],
    pub(crate) channels: VfChannels,
    /// Interrupted 64-bit PDB rewrites indexed parallel to `channels.0`, kept out of `VfChannel`
    /// so `VfChannel` stays small enough to copy without LLVM emitting `memcpy`.
    pub(crate) pending_pdb_writes:
        [PendingPdbWrite; VF_CHANNELS_PER_GFID * (MAX_VF_VMMU_GFIDS - 1)],
    pub(crate) va_spaces: [GspVaSpace; 32],
    pub(crate) device_default_vas: [GspVaSpace; 32],
    pub(crate) runlists: [VfRunlist; 16],
    pub(crate) pf_video_last: u64,
    pub(crate) stall_logs: u8,
}

impl VfSession {
    pub(crate) fn owns_client_handle(&self, client: u32) -> bool {
        client != 0 && self.clients.iter().any(|c| c.handle == client)
    }

    #[cfg(test)]
    pub(crate) fn test_seed_client_handle(&mut self, client: u32) {
        self.clients[0].handle = client;
    }

    #[cfg(test)]
    pub(crate) fn reserve_for_test(&mut self, gfid: Gfid, reservation: &'static VfReservation) {
        self.slots[gfid].reservation = Some(reservation);
        self.slots[gfid].ready = !self.slots[gfid].scrubbing();
    }

    pub(crate) fn record_runlist(&mut self, runlist: u32, pri: u32, chram: u32) {
        if pri != 0 && let Some(r) = self.runlists.get_mut(runlist as usize) {
            if r.pri != pri && (r.configured_gfids != 0 || r.config_reg != 0) {
                return;
            }
            let added = r.pri == 0;
            (r.pri, r.chram) = (pri, chram);
            if added {
                for (_, slot) in self.slots.iter_mut() { slot.ready = false; }
            }
        }
    }

    pub(crate) fn pf_chid_limit(&self) -> usize {
        if self.slots.iter().any(|(_, slot)| slot.bytes != 0) { PF_CHIDS as usize } else { usize::MAX }
    }

    pub(crate) fn slot(&self, gfid: Gfid) -> Option<&VfVmmuSlot> {
        Some(&self.slots[gfid]).filter(|slot| slot.ready)
    }

    pub(crate) fn cancel_scrubs(&self) {
        for (_, slot) in self.slots.iter().filter(|(_, slot)| slot.scrubbing()) {
            if let Some(res) = slot.reservation { res.set_state(VF_RESERVATION_OWNED); }
        }
    }

    pub(crate) fn start_retiring(&mut self, gfid: Gfid) -> Option<&VfVmmuSlot> {
        let slot = Some(&mut self.slots[gfid]).filter(|s| s.bytes != 0 && !s.scrubbing())?;
        slot.ready = false;
        Some(slot)
    }

    pub(crate) fn client_partition(gfid: Gfid) -> core::ops::Range<usize> {
        let first = (gfid.get() as usize).saturating_sub(1).saturating_mul(VF_CLIENTS_PER_GFID);
        first..first.saturating_add(VF_CLIENTS_PER_GFID)
    }

    pub(crate) fn client(&self, gfid: Gfid, client: u32) -> Option<usize> {
        self.clients.iter().position(|c| c.handle != 0 && c.handle == client && c.gfid == gfid)
    }

    pub(crate) fn firmware_client(&self, gfid: Gfid, guest: u32) -> Result<u32, NvStatus> {
        if guest == 0 { return Err(status::INVALID_CLIENT); }
        self.clients.iter().find(|c| c.handle != 0 && c.gfid == gfid && c.guest == guest)
            .map(|c| c.handle).ok_or(status::INVALID_CLIENT)
    }

    pub(crate) fn guest_client(&self, gfid: Gfid, handle: u32) -> u32 {
        self.client(gfid, handle).map_or(0, |i| self.clients[i].guest)
    }

    pub(crate) fn active_client(&self, gfid: Gfid, client: u32) -> Result<usize, NvStatus> {
        let index = self.client(gfid, client).ok_or(status::INVALID_CLIENT)?;
        if !self.clients[index].is_active() { return Err(status::INVALID_STATE); }
        Ok(index)
    }

    pub(crate) fn record_client_alloc(
        &mut self, index: usize, gfid: Gfid, guest: u32, handle: u32, reply: Result<u32, (i32, bool)>,
    ) -> Result<usize, NvStatus> {
        if guest == 0 || handle == 0 { return Err(status::INVALID_CLIENT); }
        if !Self::client_partition(gfid).contains(&index) { return Err(status::INVALID_ARGUMENT); }
        let st = rm_status(reply.map_err(|(err, _)| err));
        if let Some(root_lifetime) = RmObjectLifetime::after_alloc(reply) {
            if self.clients.iter().enumerate().any(|(i, c)| {
                i != index && c.handle != 0 && (c.handle == handle || (c.gfid == gfid && c.guest == guest))
            }) {
                return Err(status::INVALID_STATE);
            }
            let slot = self.clients.get_mut(index).ok_or(status::INVALID_ARGUMENT)?;
            let retry_same = slot.handle == handle
                && slot.guest == guest
                && slot.root_lifetime == RmObjectLifetime::AllocUnconfirmed;
            if slot.handle != 0 && !retry_same {
                return Err(status::INVALID_STATE);
            }
            *slot = VfClient { handle, guest, gfid, root_lifetime, ..VfClient::EMPTY };
        }
        if st == NvStatus::OK { Ok(index) } else { Err(st) }
    }

    pub(crate) fn release_clients(&mut self, mut release: impl FnMut(u32)) {
        for client in self.clients.iter_mut().filter(|c| c.handle != 0) {
            release(client.handle);
            *client = VfClient::EMPTY;
        }
    }

    pub(crate) fn runlists_for_free(&self, client: &VfClient, object: u32) -> u32 {
        self.channels.of(client.gfid).iter().filter(|ch| client.owns_channel(object, ch))
            .fold(0, |mask, ch| mask | 1u32.checked_shl(ch.runlist).unwrap_or(0))
    }

    pub(crate) fn confirm_free(
        &mut self, index: usize, object: u32, reply: Result<u32, (i32, bool)>,
    ) -> NvStatus {
        let Some(owner) = self.clients.get(index) else { return status::INVALID_CLIENT; };
        let owner_gfid = owner.gfid;
        let mut channel_retry = false;
        let mut owned_mask = 0u64;
        let ambiguous = is_ga10x_ambiguous_staged(reply);
        if object != 0 && owner.handle != 0 {
            for (i, ch) in self.channels.of_mut(owner_gfid).iter_mut().enumerate() {
                if owner.owns_channel(object, ch) {
                    owned_mask |= 1u64 << i;
                    channel_retry |= ch.lifetime.observe_free(ambiguous);
                }
            }
        }
        let st = self.clients[index].free_status(object, reply, channel_retry);
        if st == NvStatus::OK && owned_mask != 0 {
            for (i, ch) in self.channels.of_mut(owner_gfid).iter_mut().enumerate() {
                if owned_mask & (1u64 << i) != 0 {
                    ch.phase = VfChannelPhase::Retiring;
                }
            }
        }
        st
    }

    /// A free channel record in `gfid`'s own partition; a retiring or unconfirmed one keeps its record.
    pub(crate) fn free_channel_slot(&self, gfid: Gfid) -> Result<usize, NvStatus> {
        self.channels.free_slot(gfid).ok_or(status::NO_FREE_FIFOS)
    }

    /// Records a channel allocation outcome. Frees `ch.owned_method` only when `reply`
    /// guarantees GSP-RM did not create the channel (`RmObjectLifetime::after_alloc(reply)` is
    /// `None`); otherwise any rejection leaves buffer ownership with the caller until the RM
    /// channel is freed.
    pub(crate) fn record_channel_alloc(
        &mut self, slot: usize, mut ch: VfChannel, reply: Result<u32, (i32, bool)>,
        free_method: impl FnOnce(u64, u64),
    ) -> Result<(), NvStatus> {
        let st = rm_status(reply.map_err(|(e, _)| e));
        let Some(lifetime) = RmObjectLifetime::after_alloc(reply) else {
            if ch.owned_method != 0 { free_method(ch.owned_method, ch.owned_method_bytes); }
            return Err(st);
        };
        if ch.client == 0 || ch.handle == 0 || !VfChannels::partition(ch.gfid).contains(&slot) {
            return Err(status::INVALID_ARGUMENT);
        }
        if lifetime == RmObjectLifetime::Live
            && self.channel_for_doorbell(ch.gfid, ch.runlist, ch.guest_chid).is_some()
        {
            return Err(status::INVALID_STATE);
        }
        let Some(dst) = self.channels.get_mut(slot) else {
            return Err(status::INVALID_ARGUMENT);
        };
        if dst.client != 0 {
            return Err(status::INVALID_STATE);
        }
        ch.lifetime = lifetime;
        ch.phase = if lifetime == RmObjectLifetime::Live {
            VfChannelPhase::Allocated
        } else {
            VfChannelPhase::Retiring
        };
        *dst = ch;
        self.pending_pdb_writes[slot] = PendingPdbWrite::NONE;
        if st == NvStatus::OK { Ok(()) } else { Err(st) }
    }

    pub(crate) fn channel_for_token(&self, gfid: Gfid, token: u32) -> Option<&VfChannel> {
        self.slot(gfid)?;
        let ch = self.channel_for_doorbell(gfid, (token >> 16) & 0x7f, token & VF_DOORBELL_CHID_MASK)?;
        self.active_client(gfid, ch.client).ok()?;
        Some(ch)
    }

    /// A VF's channels live only in its own partition, so a doorbell looks at live records there alone.
    pub(crate) fn channel_for_doorbell(&self, gfid: Gfid, runlist: u32, chid: u32) -> Option<&VfChannel> {
        self.channels.of(gfid).iter().find(|ch| {
            ch.client != 0
                && ch.phase == VfChannelPhase::Allocated
                && ch.lifetime == RmObjectLifetime::Live
                && ch.runlist == runlist
                && ch.guest_chid == chid
        })
    }

    /// A VF is ready once its VMMU segments, the PF TLB and every runlist's ChID range for it are in hardware.
    pub(crate) fn publish_vmmu(
        &mut self, io: &mut impl RegisterIo, gfid: Gfid,
        flush: impl FnOnce() -> Result<(), i32>, invalidate: impl FnOnce() -> Result<(), i32>,
    ) -> bool {
        self.slots[gfid].ready = false;
        let (geometry, base, bytes) = (self.slots[gfid].geometry, self.slots[gfid].base, self.slots[gfid].bytes);
        if self.slots[gfid].complete_scrub_flush(flush).is_err() { return false; }
        self.slots[gfid].vmmu_started = true;
        if geometry.program(io, &mut self.vmmu_ownership, gfid, base, bytes).is_err()
            || invalidate().is_err()
            || self.runlists.iter_mut().filter(|r| r.pri != 0).any(|r| program_runlist_gfid(io, r, gfid).is_err())
        {
            return false;
        }
        self.slots[gfid].ready = true;
        true
    }

    pub(crate) fn has_reservations(&self) -> bool {
        self.slots.iter().any(|(_, slot)| slot.reservation.is_some())
    }

    /// True when every active VF reservation is still uncommitted (`!slot.ready`, covering both
    /// provisional `SCRUBBING` slots and failed first-VF provisions awaiting retirement).
    pub(crate) fn has_only_provisional_reservations(&self) -> bool {
        let mut uncommitted = false;
        for (_, slot) in self.slots.iter() {
            if slot.reservation.is_some() {
                if slot.ready { return false; }
                uncommitted = true;
            }
        }
        uncommitted
    }

    pub(crate) fn channel_index(&self, gfid: Gfid, client: u32, handle: u32) -> Option<usize> {
        if client == 0 || handle == 0 { return None; }
        VfChannels::partition(gfid).find(|&i| self.channels[i].client == client && self.channels[i].handle == handle)
    }

    pub(crate) fn channel(&self, gfid: Gfid, client: u32, handle: u32) -> Option<VfChannel> {
        self.channel_index(gfid, client, handle).map(|i| self.channels[i])
    }

    /// Records the USERD GSP-RM accepted for a channel (or `None` if unfollowable) and holds it disabled on change.
    pub(crate) fn follow_userd(
        &mut self, ram: &impl ChannelRam, gfid: Gfid, client: u32, handle: u32, userd: Option<VfChannelBacking>,
    ) -> Option<VfChannel> {
        let i = self.channel_index(gfid, client, handle)?;
        let ch = &mut self.channels[i];
        let moved = userd.is_none_or(|userd| userd != ch.userd);
        match userd { Some(userd) => ch.userd = userd, None => ch.userd_lost = true }
        ch.userd_update = UserdUpdate::Followed;
        if moved { self.disable_unfollowed_channel(ram, gfid, client, handle); }
        Some(self.channels[i])
    }

    fn chram_reg(&self, ch: VfChannel) -> Option<u32> {
        let chram = self.runlists.get(ch.runlist as usize).map_or(0, |r| r.chram);
        (chram != 0).then(|| ch.chid.checked_mul(4).and_then(|o| chram.checked_add(o))).flatten()
    }

    /// Disables an enabled channel in channel RAM and reads back; failures leave `Unconfirmed`.
    pub(crate) fn disable_unfollowed_channel(&mut self, ram: &impl ChannelRam, gfid: Gfid, client: u32, handle: u32) {
        let Some(i) = self.channel_index(gfid, client, handle) else { return };
        let ch = self.channels[i];
        if ch.userd_hold == UserdHold::Disabled { return; }
        let mut written = ch.userd_hold == UserdHold::Unconfirmed { written: true };
        let hold = self.chram_reg(ch).ok_or(EIO).and_then(|reg| hold_channel(ram, reg, &mut written));
        self.channels[i].userd_hold = hold.unwrap_or(UserdHold::Unconfirmed { written });
    }

    /// Re-enables a channel disabled while its USERD was unfollowed and reads the enable back.
    /// Invalidates `Disabled` to `Unconfirmed { written: true }` before writing so an ambiguous
    /// write or readback failure is reconciled on later USERD moves, hold checks, or enable retries.
    pub(crate) fn enable_followed_channel(&mut self, ram: &impl ChannelRam, gfid: Gfid, client: u32, handle: u32) -> Result<(), i32> {
        let Some(i) = self.channel_index(gfid, client, handle) else { return Ok(()) };
        let ch = self.channels[i];
        if ch.userd_lost { return Err(EIO); }
        if !matches!(ch.userd_hold, UserdHold::Disabled | UserdHold::Unconfirmed { written: true }) {
            return Ok(());
        }
        let reg = self.chram_reg(ch).ok_or(EIO)?;
        self.channels[i].userd_hold = UserdHold::Unconfirmed { written: true };
        ram.write(reg, CHRAM_UPDATE_ENABLE_CHANNEL)?;
        let state = ram.read(reg)?;
        if state == u32::MAX || state & CHRAM_ENABLE == 0 { return Err(EIO); }
        self.channels[i].userd_hold = UserdHold::Open;
        Ok(())
    }
}

/// Disables an enabled channel and reads back; `written` tracks whether a disable was issued.
pub(crate) fn hold_channel(ram: &impl ChannelRam, reg: u32, written: &mut bool) -> Result<UserdHold, i32> {
    let state = ram.read(reg)?;
    if state == u32::MAX { return Err(EIO); }
    if state & CHRAM_ENABLE != 0 {
        *written = true;
        ram.write(reg, CHRAM_UPDATE_DISABLE_CHANNEL)?;
        let after = ram.read(reg)?;
        if after == u32::MAX || after & CHRAM_ENABLE != 0 { return Err(EIO); }
    }
    Ok(if *written { UserdHold::Disabled } else { UserdHold::Open })
}

/// Retries every unconfirmed channel hold on `runlist` and returns whether all are now confirmed.
pub(crate) fn confirm_runlist_holds(vf: &mut VfSession, ram: &impl ChannelRam, runlist: u32) -> bool {
    let unconfirmed = |ch: &VfChannel| {
        ch.client != 0 && ch.runlist == runlist && matches!(ch.userd_hold, UserdHold::Unconfirmed { .. })
    };
    for i in 0..vf.channels.0.len() {
        let ch = vf.channels.0[i];
        if unconfirmed(&ch) { vf.disable_unfollowed_channel(ram, ch.gfid, ch.client, ch.handle); }
    }
    !vf.channels.0.iter().any(unconfirmed)
}

/// Reads `BASE_LO`/`BASE_HI`/`SUBMIT`, rejecting overflow, MMIO errors, and `u32::MAX` readbacks.
pub(crate) fn read_runlist_submit(ram: &impl ChannelRam, pri: u32) -> Result<(u32, u32, u32), i32> {
    let rd = |off| ram.read(pri.checked_add(off).ok_or(EIO)?).map_err(|_| EIO);
    let (lo, hi, submit) = (rd(0x80)?, rd(0x84)?, rd(0x88)?);
    if lo == u32::MAX || hi == u32::MAX || submit == u32::MAX { return Err(EIO); }
    Ok((lo, hi, submit))
}

/// Rejects an all-ones (`u32::MAX`) runlist entry word readback as `EIO`.
pub(crate) fn check_runlist_word(word: Result<u32, i32>) -> Result<u32, i32> {
    match word { Ok(u32::MAX) => Err(EIO), other => other }
}

pub(crate) fn runlist_capacity(cfg: u32) -> u32 {
    if cfg & 0x1fff == 0 { 2048 } else { (cfg & 0x1fff) + 1 }
}

pub(crate) fn runlist_config(io: &mut impl RegisterIo, runlist: &VfRunlist) -> Result<(u32, u32), NvStatus> {
    if runlist.config_reg != 0 { return Ok((runlist.config_reg, runlist.config)); }
    let ga100 = runlist.pri.checked_add(GA100_RUNLIST_CFG).ok_or(status::INVALID_ADDRESS)?;
    let ga10x = runlist.pri.checked_add(GA10X_RUNLIST_CFG).ok_or(status::INVALID_ADDRESS)?;
    let (cfg100, cfg10x) = (io.read32(ga100)?, io.read32(ga10x)?);
    let (fault100, fault10x) = (is_pri_fault_word(cfg100), is_pri_fault_word(cfg10x));
    if !fault100 && cfg100 & (1 << 31) != 0 && (fault10x || cfg10x & (1 << 31) == 0) {
        Ok((ga100, cfg100))
    } else if !fault10x {
        Ok((ga10x, cfg10x))
    } else {
        Err(status::INVALID_STATE)
    }
}

pub(crate) fn program_runlist_gfid(io: &mut impl RegisterIo, runlist: &mut VfRunlist, gfid: Gfid) -> Result<(), NvStatus> {
    if runlist.pri == 0 && runlist.config_reg == 0 { return Err(status::INVALID_STATE); }
    let (reg, cfg) = runlist_config(io, runlist)?;
    let start = gfid_chid_start(gfid);
    let avail = runlist_capacity(cfg).checked_sub(start).filter(|&n| n != 0).ok_or(status::INSUFFICIENT_RESOURCES)?;
    let count = VF_CHIDS.min(avail);
    let gfid_reg = gfid.get().checked_mul(4).and_then(|o| reg.checked_add(o)).ok_or(status::INVALID_ADDRESS)?;
    let bit = 1u32.checked_shl(gfid.get()).ok_or(status::INVALID_ARGUMENT)?;
    if runlist.config_reg == 0 {
        io.write32(reg, 0x8000_0000 | (PF_CHIDS - 1))?;
        (runlist.config_reg, runlist.config) = (reg, cfg);
    }
    io.write32(gfid_reg, 0x8000_0000 | (start << 16) | (count - 1))?;
    runlist.configured_gfids |= bit;
    Ok(())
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

/// A guest's escape parameter block with bounds-checked accesses (`INVALID_PARAM_STRUCT` on short blocks).
pub(crate) struct VfParams<'a>(pub(crate) &'a mut [u8]);

impl VfParams<'_> {
    pub(crate) fn field(&self, off: usize, len: usize) -> Result<&[u8], NvStatus> {
        off.checked_add(len).and_then(|end| self.0.get(off..end)).ok_or(status::INVALID_PARAM_STRUCT)
    }
    pub(crate) fn u32(&self, off: usize) -> Result<u32, NvStatus> { self.field(off, 4).map(|b| rd32(b, 0)) }
    pub(crate) fn u64(&self, off: usize) -> Result<u64, NvStatus> { self.field(off, 8).map(|b| rd64(b, 0)) }
    pub(crate) fn put_u32(&mut self, off: usize, value: u32) -> Result<(), NvStatus> {
        self.field(off, 4)?; wr32(self.0, off, value); Ok(())
    }
    pub(crate) fn put_u64(&mut self, off: usize, value: u64) -> Result<(), NvStatus> {
        self.field(off, 8)?; wr64(self.0, off, value); Ok(())
    }
    pub(crate) fn bytes(&mut self) -> &mut [u8] { self.0 }
}

/// Guest handles carried in an escape's top-level block, resolved to firmware handles before
/// any write, applied for the GSP-RM call, and restored for the reply.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct GuestTop { fields: [(usize, u32, u32); 4], count: usize }

impl GuestTop {
    pub(crate) fn resolve(vf: &VfSession, gfid: Gfid, escape: u32, top: &[u8]) -> Result<Self, NvStatus> {
        let mut this = Self { fields: [(0, 0, 0); 4], count: 0 };
        let mut stage = |off, guest, client| { this.fields[this.count] = (off, guest, client); this.count += 1; };
        let top_u32 = |off| le_get::u32(top, off).ok_or(status::INVALID_PARAM_STRUCT);
        let guest = top_u32(0)?;
        let client = vf.firmware_client(gfid, guest)?;
        stage(0, guest, client);
        let handles: &[usize] = match escape { 0x29 | 0x2b => &[4, 8], 0x2a | 0x34 => &[4], _ => &[] };
        for &off in handles {
            if names_client(top_u32(off)?, guest, client)? { stage(off, guest, client); }
        }
        if escape == 0x34 {
            let source = top_u32(12)?;
            let source_client = vf.firmware_client(gfid, source)?;
            stage(12, source, source_client);
            if names_client(top_u32(16)?, source, source_client)? { stage(16, source, source_client); }
        }
        Ok(this)
    }

    pub(crate) fn apply(&self, top: &mut [u8]) -> Result<(), NvStatus> { self.write(top, false) }
    pub(crate) fn restore(&self, top: &mut [u8]) -> Result<(), NvStatus> { self.write(top, true) }

    fn write(&self, top: &mut [u8], restore: bool) -> Result<(), NvStatus> {
        let staged = &self.fields[..self.count];
        if staged.iter().any(|&(off, _, _)| off.checked_add(4).is_none_or(|end| end > top.len())) {
            return Err(status::INVALID_PARAM_STRUCT);
        }
        for &(off, guest, client) in staged { wr32(top, off, if restore { guest } else { client }); }
        Ok(())
    }
}

/// Whether `handle` names the guest client `guest`; colliding with `client` is rejected.
pub(crate) fn names_client(handle: u32, guest: u32, client: u32) -> Result<bool, NvStatus> {
    if guest == 0 || client == 0 { Err(status::INVALID_CLIENT) }
    else if handle == guest { Ok(true) }
    else if handle == client { Err(status::INVALID_OBJECT_HANDLE) }
    else { Ok(false) }
}

/// A new object takes neither its guest client handle nor the firmware handle it stands for.
pub(crate) fn check_new_object_name(object: u32, guest: u32, client: u32) -> Result<(), NvStatus> {
    if names_client(object, guest, client)? { Err(status::INSERT_DUPLICATE_NAME) } else { Ok(()) }
}

pub(crate) fn embedded_client_fields(escape: u32, top: &[u8]) -> ClientFields {
    match escape {
        0x2a => le_get::u32(top, 8).map_or(ClientFields::EMPTY, vf_client_fields::control_fields),
        0x2b => le_get::u32(top, 12).map_or(ClientFields::EMPTY, vf_client_fields::alloc_fields),
        _ => ClientFields::EMPTY,
    }
}

pub(crate) fn allocates_root(top: &[u8]) -> bool { matches!(le_get::u32(top, 12), Some(0 | 1 | 0x41)) }

/// Matches 580 `serverAllocClient` (`rm.rs:233-246`, `server.rs:2352`): requires a non-zero
/// `hClient` (`+0`) and normalizes `hObjectNew` (`+8`) to `hClient`, ignoring the caller's
/// requested `hObjectNew` value so reply restoration returns `hObjectNew == hClient`.
pub(crate) fn check_root_shape(top: &mut [u8]) -> Result<(), NvStatus> {
    if top.len() < 12 { return Err(status::INVALID_PARAM_STRUCT); }
    let client = rd32(top, 0);
    if client == 0 { return Err(status::INVALID_CLIENT); }
    wr32(top, 8, client);
    Ok(())
}

/// 580 `serverAllocClient` ordering: duplicate client handle is `INSERT_DUPLICATE_NAME`,
/// then any non-zero `hObjectParent` is `OBJECT_NOT_FOUND`.
pub(crate) fn check_new_root(vf: &VfSession, gfid: Gfid, top: &[u8]) -> Result<(), NvStatus> {
    let guest = le_get::u32(top, 0).ok_or(status::INVALID_PARAM_STRUCT)?;
    let parent = le_get::u32(top, 4).ok_or(status::INVALID_PARAM_STRUCT)?;
    if vf.firmware_client(gfid, guest).is_ok() { Err(status::INSERT_DUPLICATE_NAME) }
    else if parent != 0 { Err(status::OBJECT_NOT_FOUND) }
    else { Ok(()) }
}

pub(crate) fn is_confirming_page_directory_control(
    vf: &VfSession, gfid: Gfid, escape: u32, top: &[u8], params: &[u8],
) -> bool {
    if escape != 0x2a { return false; }
    let Some(hold) = vf.slots[gfid].page_directory_hold.as_ref() else { return false; };
    let (Some(guest), Some(device), Some(cmd)) =
        (le_get::u32(top, 0), le_get::u32(top, 4), le_get::u32(top, 8)) else { return false; };
    let Ok(client) = vf.firmware_client(gfid, guest) else { return false; };
    let (vaspace, all_channels, ch_id) = match cmd {
        CTRL_CMD_DMA_SET_PAGE_DIRECTORY if params.len() >= 32 => {
            let all_channels = (rd32(params, 0x0c) & SET_PAGE_DIRECTORY_FLAGS_ALL_CHANNELS) != 0;
            (rd32(params, 0x10), all_channels, if all_channels { 0 } else { rd32(params, 0x14) })
        }
        CTRL_CMD_DMA_UNSET_PAGE_DIRECTORY if params.len() >= 8 => (rd32(params, 0x00), true, 0),
        _ => return false,
    };
    hold.covered_by(client, device, vaspace, all_channels, ch_id)
}

pub(crate) const fn is_gpfifo_class(class: u32) -> bool {
    nv_rs_core::rmapi::r620_translate::is_channel_alloc_class(class)
        || matches!(class, 0xc76f | 0xcb6f)
}

/// The mediator converts no embedded pointer, so a VF control goes to GSP-RM only as a block
/// without one, and no GPFIFO channel is allocated through the generic escape.
pub(crate) fn admit_vf_escape_for_abi(
    abi: super::GspAbiVersion,
    escape: u32,
    top: &[u8],
) -> Result<(), NvStatus> {
    let refused = match escape {
        0x2a => !nv_rs_core::gpu::gsp_pointer_controls::vf_forwards_flat(
            abi,
            le_get::u32(top, 8).ok_or(NvStatus::INVALID_ARGUMENT)?,
        ),
        0x2b => is_gpfifo_class(le_get::u32(top, 12).ok_or(NvStatus::INVALID_ARGUMENT)?),
        _ => false,
    };
    if refused { Err(NvStatus::NOT_SUPPORTED) } else { Ok(()) }
}

/// Not called by any production path yet: the VF escape forwarder in a later `1280-C*` slice calls it.
pub(crate) fn admit_vf_escape(gpu: &Ga10xGpu, escape: u32, top: &[u8]) -> Result<(), NvStatus> {
    let abi = if gpu.gmc() { super::GspAbiVersion::R620 } else { super::GspAbiVersion::R580 };
    admit_vf_escape_for_abi(abi, escape, top)
}

/// Adapts R620-resized tail-extended alloc params (`0xa06c` 32->20, `0x9067` 16->12) to R580 GSP-RM.
pub(crate) fn vf_alloc_params_for_firmware<'a>(gmc: bool, class: u32, p: &'a mut [u8]) -> &'a mut [u8] {
    if gmc { return p; }
    match (class, p.len()) { (0xa06c, 32) => &mut p[..20], (0x9067, 16) => &mut p[..12], _ => p }
}

/// Answers mediated vGPU VF license queries (`0x2081_0108`, `0x2081_0109` state = 2) when PF
/// GSP-RM reports unlicensed/unsupported on consumer hardware.
pub(crate) fn vf_answer_license_control(cmd: u32, st: NvStatus, params: &mut [u8]) -> NvStatus {
    const CMD_BINAPI_LICENSE_STATE: u32 = 0x2081_0109;
    const VF_LICENSE_STATE_LICENSED: u32 = 2;
    if cmd == CMD_BINARY_API_108 && st == NvStatus::OK && !params.is_empty() && params[0] == 0 {
        // stock divergence SD-5295b: stock clears `params[0]` to 0 when unlicensed; force 1 so
        // mediated VF clients on consumer GPUs proceed.
        params[0] = 1;
        return NvStatus::OK;
    }
    if cmd == CMD_BINAPI_LICENSE_STATE && params.len() >= 176 {
        if st == NvStatus::OK && rd32(params, 0) == VF_LICENSE_STATE_LICENSED { return NvStatus::OK; }
        // stock divergence SD-5295: stock reports NOT_SUPPORTED/unlicensed here; we force the state to
        // LICENSED and return OK so mediated VF clients on consumer GPUs proceed.
        if st == NvStatus::OK || st == NvStatus::NOT_SUPPORTED {
            if st == NvStatus::NOT_SUPPORTED { zero(params); }
            wr32(params, 0, VF_LICENSE_STATE_LICENSED);
            return NvStatus::OK;
        }
    }
    st
}

/// The VF USERD block a RAMFC USERD names: video memory (target 0), its address in bits 39:9.
pub(crate) fn ramfc_userd(slot: &VfVmmuSlot, ramfc: u64) -> Option<VfChannelBacking> {
    let gpa = (ramfc & 0xff_ffff_fe00).checked_sub(slot.base).filter(|_| ramfc & 3 == 0)?;
    slot.channel_backing(gpa, VF_CHANNEL_USERD_BYTES, VF_CHANNEL_USERD_BYTES)
}

fn fbmem_spa(
    slot: &VfVmmuSlot, p: &VfParams, off: usize, bytes: u64, framebuffer: bool,
) -> Result<Option<u64>, NvStatus> {
    if bytes == 0 || !framebuffer { return Ok(None); }
    slot.spa(p.u64(off)?, bytes).map(Some).ok_or(status::INVALID_ADDRESS)
}

pub(crate) fn translate_fbmem(
    slot: &VfVmmuSlot, p: &mut VfParams, off: usize, bytes: u64, framebuffer: bool,
) -> Result<(), NvStatus> {
    if let Some(spa) = fbmem_spa(slot, p, off, bytes, framebuffer)? { p.put_u64(off, spa)?; }
    Ok(())
}

/// Two passes over `offs`: validate every entry (`entry` reads `(bytes, framebuffer)`), then write
/// back the translated SPAs, so a failing later entry leaves earlier entries unmodified.
fn translate_fbmem_entries(
    slot: &VfVmmuSlot, p: &mut VfParams,
    offs: impl Iterator<Item = usize> + Clone,
    entry: impl Fn(&VfParams, usize) -> Result<(u64, bool), NvStatus>,
) -> Result<(), NvStatus> {
    for write in [false, true] {
        for off in offs.clone() {
            let (bytes, framebuffer) = entry(&*p, off)?;
            if write { translate_fbmem(slot, p, off, bytes, framebuffer)?; }
            else { fbmem_spa(slot, p, off, bytes, framebuffer)?; }
        }
    }
    Ok(())
}

pub(crate) fn translate_context_control(
    slot: &VfVmmuSlot, cmd: u32, p: &mut VfParams,
) -> Result<(), NvStatus> {
    match cmd {
        CTRL_CMD_GPU_INITIALIZE_CTX => {
            let (bytes, attr) = (p.u64(0x30)?, p.u32(0x20)?);
            translate_fbmem(slot, p, 0x18, bytes, attr & 3 == 0)
        }
        CTRL_CMD_GPU_PROMOTE_CTX => {
            let count = p.u32(0x28)? as usize;
            if count > 16 { return Err(status::INVALID_PARAM_STRUCT); }
            translate_fbmem_entries(
                slot, p, (0..count).map(|i| 0x30 + i * 32),
                |q, off| Ok((q.u64(off + 16)?, q.u32(off + 24)? & 3 == 0)),
            )
        }
        _ => Err(status::INVALID_PARAM_STRUCT),
    }
}

/// Validates a guest zombie subcontext PDB: non-zero size, and inside the VF framebuffer if FBMEM.
pub(crate) fn check_vf_zombie_subctx_pdb(slot: &VfVmmuSlot, p: &VfParams) -> Result<(), NvStatus> {
    let (base, bytes, aperture) = (p.u64(0)?, p.u64(8)?, p.u32(0x10)?);
    if bytes == 0 { return Err(NvStatus::INVALID_ARGUMENT); }
    if aperture == 2 { slot.spa(base, bytes).ok_or(status::INVALID_ADDRESS)?; }
    Ok(())
}

pub(crate) fn translate_reserved_pdes(
    slot: &VfVmmuSlot, block: &mut [u8; COPY_PDES_BYTES],
) -> Result<(), NvStatus> {
    let levels = rd32(block, 0x20) as usize;
    if levels > 6 { return Err(status::INVALID_PARAM_STRUCT); }
    let mut p = VfParams(block);
    translate_fbmem_entries(
        slot, &mut p, (0..levels).map(|i| 0x28 + i * 24),
        |q, off| Ok((q.u64(off + 8)?, q.u32(off + 16)? == 1)),
    )
}

/// `NV2080_ENGINE_TYPE_COPY(ce_idx)` for `ce_idx < 20`; every caller stays in that range.
pub(crate) fn ce_engine_type(ce_idx: usize) -> usize {
    let engine = u32::try_from(ce_idx).ok().and_then(copy_engine_nv2080_type);
    debug_assert!(engine.is_some(), "copy engine index {ce_idx} out of range");
    engine.map_or(0, |t| t as usize)
}

/// Clears copy engines stubbed out by GSP-RM (`NV2080_CTRL_CMD_CE_UPDATE_CLASS_DB`, no PCE assigned)
/// from the guest's `VGPU_STATIC_DATA.engineList` bitmask so guest RM / UVM never allocate channels
/// on an unmapped LCE (matching `kceUpdateClassDB_KERNEL` + `gpuUpdateEngineTable`).
pub(crate) fn mask_stubbed_ces(eng_mask: &mut [u64; 4], ce_stubbed: u32) {
    for i in 0..20usize {
        if ce_stubbed & (1u32 << i) != 0 {
            let engine = ce_engine_type(i);
            eng_mask[engine >> 6] &= !(1u64 << (engine & 63));
        }
    }
}

pub(crate) fn encode_vf_ce_caps(reply: &[u8], ce_stubbed: u32, sd: &mut [u8]) {
    if reply.len() < 0x88 || sd.len() < 0xbf94 { return; }
    copy(&mut sd[0xbf10..0xbf90], &reply[..0x80]);
    let present = rd64(reply, 0x80) & !u64::from(ce_stubbed);
    wr32(sd, 0xbf10 + 0x80, present as u32);
    zero(&mut sd[0xaf30..0xaf30 + 20 * 8]);
    for i in 0..20 {
        if present & (1 << i) != 0 {
            let off = 0xaf30 + i * 8;
            wr32(sd, off, ce_engine_type(i) as u32);
            copy(&mut sd[off + 4..off + 6], &reply[i * 2..i * 2 + 2]);
        }
    }
}

/// The GPC count of a firmware's per-engine floorsweeping block, from its stride. The fields are
/// gpcMask, tpcMask[G], tpcCount[G], physGpcMask, mmuPerGpc[G], tpcToPesMap[32], numPesPerGpc[G],
/// zcullMask[G], then on 620 physGfxGpcMask and numGfxTpc (620 `ctrl2080internal.h`): 376 bytes
/// is the R580 table's 12 GPCs (3008 / 8), 1424 the 620 SDK's 64. Any other layout is unknown.
pub(crate) fn floorsweeping_gpcs(stride: usize) -> Option<usize> {
    match stride { 376 => Some(12), 1424 => Some(64), _ => None }
}

/// Re-lays one engine's floorsweeping block from `gpcs` GPCs to the guest's 64, zero-filling.
pub(crate) fn encode_floorsweeping(src: &[u8], gpcs: usize, dst: &mut [u8]) {
    const TPC_PER_GPC: usize = 32;
    let Some(dst) = dst.get_mut(..FLOORSWEEPING_GUEST_STRIDE) else {
        return;
    };
    zero(dst);
    if gpcs == 0 || gpcs > 64 || src.len() < (34 + 5 * gpcs) * 4 {
        return;
    }
    let (mut from, mut to) = (0, 0);
    for (count, guest) in [(1, 1), (gpcs, 64), (gpcs, 64), (1, 1), (gpcs, 64), (TPC_PER_GPC, TPC_PER_GPC), (gpcs, 64), (gpcs, 64)] {
        copy(&mut dst[to..to + count * 4], &src[from..from + count * 4]);
        from += count * 4;
        to += guest * 4;
    }
}

/// How a guest static-data layout relates to the firmware's reply when the active firmware declares another size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StaticLayout {
    /// The same layout on every firmware; any other size is refused.
    Same,
    /// The guest layout appends fields to the firmware's; the guest's extra bytes stay zero
    /// (`MC_GET_STATIC_INTR_TABLE`'s `disabledGinMessage`, `MC_GET_INTR_CATEGORY_SUBTREE_MAP`'s eighth category).
    Prefix,
    /// One block per GR engine, the guest's block extending the firmware's (`STATIC_KGR_GET_PPC_MASKS`: R580
    /// `_nv041042rm` sends 0x200 bytes and keeps 0x40 per engine, 16 GPC masks; 620 has 64).
    PerEngine,
}

/// Queries a static control at the size the active firmware declares (`firmware`) and lays the reply out in `out`,
/// the guest's layout.
pub(crate) fn query_static_layout(
    firmware: Option<usize>, layout: StaticLayout, out: &mut [u8],
    query: impl FnOnce(&mut [u8]) -> NvStatus,
) -> NvStatus {
    let Some(size) = firmware else { return NvStatus::NOT_SUPPORTED; };
    if size == 0 || out.is_empty() { return NvStatus::NOT_SUPPORTED; }
    if layout == StaticLayout::PerEngine && (size % GR_ENGINES != 0 || out.len() % GR_ENGINES != 0) {
        return NvStatus::NOT_SUPPORTED;
    }
    if size == out.len() { return query(out); }
    let converts = match layout {
        StaticLayout::Same => false,
        StaticLayout::Prefix | StaticLayout::PerEngine => size < out.len(),
    };
    if !converts { return NvStatus::NOT_SUPPORTED; }
    let (from, to) = match layout {
        StaticLayout::PerEngine => (size / GR_ENGINES, out.len() / GR_ENGINES),
        _ => (size, out.len()),
    };
    if from == 0 || to == 0 { return NvStatus::NOT_SUPPORTED; }
    let Ok(mut reply) = ga10x_mem::params(size) else { return status::NO_MEMORY; };
    let reply = &mut reply.get()[..size];
    let st = query(reply);
    if st != NvStatus::OK { return st; }
    for (src, dst) in reply.chunks_exact(from).zip(out.chunks_exact_mut(to)) {
        copy(&mut dst[..from], src);
        zero(&mut dst[from..]);
    }
    NvStatus::OK
}

/// What stock `kgraphicsLoadStaticInfo` (`_nv041042rm`) does when GSP-RM fails a GR static control.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GrStatic { Required, Optional }

/// Populates GR static info and direct GR static controls, failing only where stock's GR load fails
/// or when firmware omits/cannot convert the control size.
pub(crate) fn populate_vf_direct_gr_static(
    gr: &mut [u8], gr_info: &mut [u8],
    firmware_size: impl Fn(u32) -> Option<usize>,
    mut query: impl FnMut(u32, &mut [u8]) -> NvStatus,
) -> Result<(), NvStatus> {
    use {GrStatic::*, StaticLayout::*};
    const _: () = assert!(GR_INFO_GUEST_BYTES % GR_ENGINES == 0);
    const DIRECT: [(usize, usize, u32, StaticLayout, GrStatic); 10] = [
        (0x14fe0, 0x00060, 0x2080_0a2e, Same, Optional), (0x15040, 0x00800, 0x2080_0a30, PerEngine, Optional),
        (0x15840, 0x00680, 0x2080_0a32, Same, Required), (0x15ec0, 0x00048, 0x2080_0a34, Same, Optional),
        (0x15f08, 0x03fe0, 0x2080_0b03, Same, Optional), (0x1cb28, 0x00140, 0x2080_0a2c, Same, Optional),
        (0x1cc68, 0x00020, 0x2080_0a3d, Same, Required), (0x1cc88, 0x00100, 0x2080_0a3f, Same, Optional),
        (0x1cd88, 0x00008, 0x2080_0a48, Same, Required), (0x1cd90, 0x03fe0, 0x2080_0b05, Same, Optional),
    ];
    if gr.len() < 0x1cd90 + 0x03fe0 || gr_info.is_empty() || gr_info.len() > GR_INFO_GUEST_BYTES || gr_info.len() % GR_ENGINES != 0 {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    let info = &mut gr[..GR_INFO_GUEST_BYTES];
    if query(STATIC_KGR_GET_INFO, gr_info) == NvStatus::OK {
        for (src, dst) in gr_info.chunks_exact(gr_info.len() / GR_ENGINES).zip(info.chunks_exact_mut(GR_INFO_GUEST_BYTES / GR_ENGINES)) {
            copy(&mut dst[..src.len()], src);
            zero(&mut dst[src.len()..]);
        }
    } else { zero(info); }
    for (off, size, cmd, layout, rule) in DIRECT {
        let (section, mut answered) = (&mut gr[off..off + size], None);
        let st = query_static_layout(firmware_size(cmd), layout, section, |out| *answered.insert(query(cmd, out)));
        match (st, answered, rule) {
            (NvStatus::OK, ..) => {}
            (_, Some(_), Optional) => zero(section),
            _ => return Err(st),
        }
    }
    Ok(())
}

pub(crate) fn encode_vf_sm_order(reply: &[u8], out: &mut [u8]) {
    let Some(out) = out.get_mut(..SM_ORDER_GUEST_BYTES) else { return };
    zero(out);
    if reply.len() == SM_ORDER_GUEST_BYTES { copy(out, reply); return; }
    if reply.len() != GR_ENGINES * SM_ORDER_580_STRIDE { return; }
    let (src_counts, dst_counts) = (SM_ORDER_580_STRIDE - 4, SM_ORDER_GUEST_STRIDE - 4);
    for (src, dst) in reply.chunks_exact(SM_ORDER_580_STRIDE).zip(out.chunks_exact_mut(SM_ORDER_GUEST_STRIDE)) {
        for (sm, guest) in src[..src_counts].chunks_exact(SM_ORDER_580_ENTRY_BYTES).zip(dst[..dst_counts].chunks_exact_mut(SM_ORDER_GUEST_ENTRY_BYTES)) {
            // v2F_00 inserts zeroed virtualDpcId (+10..+12) after virtualGpcId.
            copy(&mut guest[..10], &sm[..10]);
            copy(&mut guest[12..], &sm[10..]);
        }
        copy(&mut dst[dst_counts..], &src[src_counts..]);
    }
}

/// Re-lays FIFO device-info pages (`0x2080_1112`) into `VGPU_FIFO_GET_DEVICE_INFO_TABLE_v30_01`
/// (`0x1de0 + page * 3468`), updating `eng_mask` and the deduplicated notifier table (`0x1584`).
pub(crate) fn copy_vf_fifo_device_info(
    sd: &mut [u8], p: &mut [u8], stride: usize, eng_mask: &mut [u64; 4],
    mut query: impl FnMut(&mut [u8]) -> NvStatus,
) -> Result<usize, NvStatus> {
    if stride < DEVICE_INFO_TAIL + 36 || stride > DEVICE_INFO_GUEST_ENTRY || p.len() < 12 + 32 * stride || sd.len() < 0x1de0 + 8 * 3468 {
        return Err(status::INVALID_PARAM_STRUCT);
    }
    zero(&mut sd[0x1584..0x1584 + 256 * 8]);
    zero(&mut sd[0x1de0..0x1de0 + 8 * 3468]);
    let (head, mut notif_count) = (stride - DEVICE_INFO_TAIL, 0usize);
    for iter in 0..8 {
        let (base_idx, dst) = ((iter * 32) as u32, 0x1de0 + iter * 3468);
        zero(p); wr32(p, 0, base_idx);
        let st = query(p);
        if st != NvStatus::OK { return Err(st); }
        let (num_entries, more) = ((rd32(p, 4) as usize).min(32), p[8]);
        wr32(sd, dst, base_idx);
        for e in 0..num_entries {
            let (src, entry) = (12 + e * stride, dst + 4 + e * DEVICE_INFO_GUEST_ENTRY);
            copy(&mut sd[entry..entry + head], &p[src..src + head]);
            copy(&mut sd[entry + DEVICE_INFO_GUEST_ENTRY - DEVICE_INFO_TAIL..entry + DEVICE_INFO_GUEST_ENTRY], &p[src + head..src + stride]);
            let engine = nv_rs_core::gpu::ga10x_gsp::rm_to_nv2080_engine_type(rd32(p, src + 8)).unwrap_or(0);
            let mc = rd32(p, src + 32);
            wr32(sd, entry + 8, engine);
            if engine != 0 {
                eng_mask[(engine as usize) >> 6] |= 1u64 << (engine & 63);
                if notif_count < 256 && (0..notif_count).all(|i| rd32(sd, 0x1584 + i * 8) != engine) {
                    wr32(sd, 0x1584 + notif_count * 8, engine);
                    wr32(sd, 0x1588 + notif_count * 8, mc);
                    notif_count += 1;
                }
            }
        }
        wr32(sd, dst + 0xd84, num_entries as u32); sd[dst + 0xd88] = more;
        if more == 0 { return Ok(notif_count); }
        if num_entries == 0 { return Err(status::INVALID_STATE); }
    }
    Err(status::INVALID_STATE)
}

/// Encodes `0x2080_0a5c` static interrupt and subtree tables into guest `VGPU_STATIC_DATA`
/// (`0xbca0..0xbea8`, `0x12648..0x12688`) and resolves `notif_count` notifier `mc_eng` tags at
/// `0x1584..0x1584 + notif_count * 8` to non-stall vectors.
pub(crate) fn encode_vf_intr_tables(
    table: &[u8], sd: &mut [u8], notif_count: usize,
) -> Option<(u32, u32, u32, u32, u32)> {
    if table.len() < nv_rs_core::gpu::ga10x_gsp::INTR_KERNEL_TABLE_BYTES_580
        || sd.len() < 0x12688 || notif_count > 256
    {
        return None;
    }
    zero(&mut sd[0xbca0..0xbca0 + 0x208]);
    let subtree = &table[0x808..table.len().min(0x848)];
    let dst = &mut sd[0x12648..0x12688];
    copy(&mut dst[..subtree.len()], subtree);
    zero(&mut dst[subtree.len()..]);
    let table_len = (rd32(table, 0) as usize).min(128);
    let (mut static_cnt, mut has_doorbell, mut max_static_vec, mut max_notif_vec) =
        (0usize, false, 0u32, 0u32);
    let write_static = |sd: &mut [u8], idx: usize, ty: u32, mask: u32, v: u32| {
        let off = 0xbca0 + 4 + idx * 16;
        wr32(sd, off, ty); wr32(sd, off + 4, mask); wr32(sd, off + 8, v); wr32(sd, off + 12, v);
    };
    for i in 0..table_len {
        let eoff = 4 + i * 16;
        let eng_idx = rd16(table, eoff);
        let (pmc_mask, vec_stall, vec_nonstall) =
            (rd32(table, eoff + 4), rd32(table, eoff + 8), rd32(table, eoff + 12));
        let intr_type = match eng_idx {
            61 => 1, 63 => 2, 64 => 3, 59 => 4, 62 => 5, 60 => 6, 1 => 7, 73 => 8,
            160..=167 => 9 + u32::from(eng_idx - 160),
            _ => 0,
        };
        if intr_type != 0 && static_cnt < 32 {
            let v = if vec_stall < 256 { vec_stall } else if vec_nonstall < 256 { vec_nonstall } else { u32::MAX };
            if v < 256 && v > max_static_vec { max_static_vec = v; }
            if intr_type == 8 { has_doorbell = true; }
            write_static(sd, static_cnt, intr_type, pmc_mask, v);
            static_cnt += 1;
        }
    }
    if !has_doorbell && static_cnt < 32 {
        write_static(sd, static_cnt, 8, u32::MAX, 129);
        static_cnt += 1;
    }
    wr32(sd, 0xbca0, static_cnt as u32);
    let safe_gin = table.get(0x848..0x84c).map_or(255, |gin| rd32(gin, 0).min(255));
    wr32(sd, 0xbca0 + 0x204, safe_gin);
    for k in 0..notif_count {
        let off = 0x1588 + k * 8;
        let mc_eng = rd32(sd, off);
        let mut found = u32::MAX;
        for i in 0..table_len {
            let eoff = 4 + i * 16;
            if u32::from(rd16(table, eoff)) == mc_eng {
                let vec_nonstall = rd32(table, eoff + 12);
                if vec_nonstall < 256 { found = vec_nonstall; }
                break;
            }
        }
        if found < 256 && found > max_notif_vec { max_notif_vec = found; }
        wr32(sd, off, found);
    }
    Some((static_cnt as u32, table_len as u32, max_static_vec, safe_gin, max_notif_vec))
}

/// Rejects an unavailable-device all-ones readback on either 32-bit half of a 64-bit PDB entry
/// so an unreadable instance-block word can never be mistaken for an entry needing no rewrite.
pub(crate) fn check_pdb_entry(entry: Result<u64, i32>) -> Result<u64, i32> {
    match entry {
        Ok(v) if (v as u32) == u32::MAX || ((v >> 32) as u32) == u32::MAX => Err(EIO),
        other => other,
    }
}

/// Rewrites in-window VRAM PDB SPAs (`0x200` and subcontexts `0x2a0 + sc * 16`) to VF GPAs,
/// replaying any interrupted `pending_write` first and preserving it on write failure.
pub(crate) fn patch_vf_pdb_entries(
    slot_base: u64, slot_bytes: u64, instance: VfChannelBacking,
    pdb_flush_pending: &mut bool, pending_write: &mut PendingPdbWrite,
    mut read_entry: impl FnMut(u64) -> Result<u64, i32>,
    mut write_entry: impl FnMut(u64, u64) -> Result<(), i32>,
) -> Result<(), i32> {
    if pending_write.active {
        *pdb_flush_pending = true;
        write_entry(pending_write.addr, pending_write.value)?;
        *pending_write = PendingPdbWrite::NONE;
    }
    for off in core::iter::once(0x200).chain((0..64).map(|sc| 0x2a0 + sc * 16)) {
        let Some(addr) = instance.address(off, 8) else { return Ok(()); };
        let entry = check_pdb_entry(read_entry(addr))?;
        let spa = entry & 0xff_ffff_f000;
        if entry & 3 == 0
            && let Some(gpa) = spa.checked_sub(slot_base).filter(|&gpa| gpa < slot_bytes)
        {
            let patched = (entry & !0xff_ffff_f000) | gpa;
            *pdb_flush_pending = true;
            *pending_write = PendingPdbWrite { addr, value: patched, active: true };
            write_entry(addr, patched)?;
            *pending_write = PendingPdbWrite::NONE;
        }
    }
    Ok(())
}

unsafe extern "C" {
    fn nv_rs_gsp_log(pci: *mut c_void, stage: u32, a: u32, b: u32);
}

pub(crate) fn pf(gpu_id: u32) -> Option<&'static mut Ga10xGpu> {
    ga10x::get(gpu_id).filter(|gpu| gpu.boot_id().arch_family() == Some(ArchFamily::Ampere))
}

pub(crate) fn has_vf_session_for(gpu_id: u32) -> bool {
    #[cfg(not(test))]
    let _lock = NodeLockGuard::acquire();
    pf(gpu_id).is_some()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VfProvision {
    Ready,
    Rejected,
    Retiring,
}

pub(crate) fn matches_reservation(
    vf: &VfSession,
    gfid: Gfid,
    reservation: &VfReservation,
) -> bool {
    vf.slots[gfid]
        .reservation
        .is_some_and(|owner| core::ptr::eq(owner, reservation))
}

/// Confirms that all VFs on this PF have been reset, releasing their firmware clients and
/// finishing retirement of every reserved slot.
///
/// # Safety
/// The caller must hold `NodeLockGuard` (serializing RM API node access) for the duration of
/// this call; this function does not acquire the non-recursive RM API node mutex itself.
pub(crate) unsafe fn confirm_pf_vfs_reset(vf: &mut VfSession) {
    vf.release_clients(|handle| {
        // SAFETY: Caller guarantees `NodeLockGuard` is held, serializing RM API node access.
        unsafe { rmapi_node::release_vf_firmware_client(handle) };
    });
    for (_, slot) in vf.slots.iter_mut() {
        if slot.reservation.is_some() {
            slot.finish_retirement();
        }
    }
}

pub(super) fn bar0(pci: *mut c_void) -> GspPciHost<'static> {
    GspPciHost { pci, reg_save_area: [0; 8], queue: None }
}

pub(crate) fn publish_video_last(gpu: &mut Ga10xGpu, last: u64) {
    gpu.mem.client_last = last;
    let bar1_end = if !gpu.dyn_bar1.is_active()
        && gpu.mem.bar1_mapped != 0
        && gpu.mem.bar1_mapped < gpu.mem.info.fb_length
    {
        gpu.mem.bar1_mapped
    } else {
        0
    };
    // SAFETY: Caller holds `NodeLockGuard`, serializing `rmapi_node` GPU facts updates.
    unsafe {
        rmapi_node::update_ga10x_video_region(gpu.gpu_id, gpu.mem.client_base, last, bar1_end)
    };
}

pub(crate) fn trace(gpu: &Ga10xGpu, stage: u32, a: u32, b: u32) {
    // SAFETY: `gpu.pci` is either a live `nv_rs_pci` handle or null (guarded in `nv_rs_gsp_log`).
    unsafe { nv_rs_gsp_log(gpu.pci, stage, a, b) };
}

pub(crate) fn log_vgpu_gsp_trace(gpu_id: u32, stage: u32, a: u32, b: u32) {
    #[cfg(not(test))]
    let _lock = NodeLockGuard::acquire();
    if let Some(gpu) = pf(gpu_id) {
        trace(gpu, stage, a, b);
    }
}

#[inline(never)]
pub(crate) fn forward_pf_control(
    gpu: &mut Ga10xGpu, client: u32, object: u32, cmd: u32, out: &mut [u8],
) -> NvStatus {
    match gpu.rm_control_with_copyback(client, object, cmd, out) {
        Ok((0, true)) => NvStatus::OK,
        Ok((0, false)) => status::INVALID_STATE,
        Ok((st, _)) => NvStatus(st),
        Err(e) => rm_status(Err(e)),
    }
}

pub(crate) fn firmware_abi(gpu: &Ga10xGpu) -> nv_rs_core::rmapi::abi::Abi {
    if gpu.gmc() { nv_rs_core::rmapi::abi::Abi::Gmc } else { nv_rs_core::rmapi::abi::Abi::R580 }
}

/// The parameter size the firmware ABI's control table declares for `cmd`.
pub(crate) fn firmware_param_size(abi: nv_rs_core::rmapi::abi::Abi, cmd: u32) -> Option<usize> {
    nv_rs_core::rmapi::server::control_info_in(abi, cmd).map(|info| info.param_size as usize)
}

pub(crate) fn query_pf_ctrl_into(
    gpu: &mut Ga10xGpu, client: u32, object: u32, cmd: u32, out: &mut [u8],
) -> NvStatus {
    zero(out);
    forward_pf_control(gpu, client, object, cmd, out)
}

#[inline(never)]
pub(crate) fn populate_vgpu_intr_tables_from_kernel(
    gpu: &mut Ga10xGpu, client: u32, subdev: u32, sd: &mut [u8], notif_count: usize,
) {
    if sd.len() < 0x12688 || notif_count > 256 {
        return;
    }
    let len = nv_rs_core::gpu::ga10x_gsp::intr_kernel_table_param_size(gpu.gmc());
    let mut p = ga10x_mem::params(len).ok();
    let mut max_notif_vec = 0u32;
    let table_info = p.as_mut().map(|p| p.get()).and_then(|table| {
        let answered = query_pf_ctrl_into(gpu, client, subdev, 0x2080_0a5c, table) == NvStatus::OK;
        answered.then(|| encode_vf_intr_tables(table, sd, notif_count)).flatten()
    });
    if let Some((static_cnt, table_len, max_static_vec, safe_gin, max_notif)) = table_info {
        max_notif_vec = max_notif;
        trace(gpu, 91, (static_cnt << 16) | table_len, (max_static_vec << 16) | safe_gin);
    } else {
        let abi = firmware_abi(gpu);
        for (cmd, out) in [(0x2080_170e, 0xbca0..0xbca0 + 0x208), (0x2080_170f, 0x12648..0x12688)] {
            let dst = &mut sd[out];
            if query_static_layout(firmware_param_size(abi, cmd), StaticLayout::Prefix, dst, |r| {
                query_pf_ctrl_into(gpu, client, subdev, cmd, r)
            }) != NvStatus::OK
            {
                zero(dst);
            }
        }
        for k in 0..notif_count {
            wr32(sd, 0x1580 + 4 + k * 8 + 4, u32::MAX);
        }
    }
    trace(gpu, 90, rd32(sd, 0x1de0 + 0xd84), (notif_count as u32) | ((max_notif_vec & 0xffff) << 16));
}

/// Pure scalar/slice inputs for the deterministic blocks of `GET_STATIC_DATA`.
pub(crate) struct VgpuStaticDataFields<'a> {
    pub(crate) vram_bytes: u64,
    pub(crate) profile_name: &'a [u8; 64],
    pub(crate) fb_bus_width: u32,
    pub(crate) fbp_mask: u32,
    pub(crate) l2_cache_bytes: u32,
    pub(crate) uuid: Option<[u8; 16]>,
    /// Raw CE method-buffer size from `0x2080_2a08`; clamped to `>= 0x1000` and 4 KiB-aligned on write.
    pub(crate) method_buffer_raw: u32,
    pub(crate) fifo_caps: Option<[u8; 23]>,
    /// Engine bitmask already filtered through `mask_stubbed_ces`.
    pub(crate) eng_mask: [u64; 4],
    pub(crate) vmmu_segment_bytes: u64,
}

/// Populate the deterministic wire blocks of a `GET_STATIC_DATA` (`VGPU_STATIC_DATA_BYTES`) buffer.
#[inline(never)]
pub(crate) fn write_vgpu_static_data_fields(
    sd: &mut [u8],
    f: &VgpuStaticDataFields<'_>,
) -> bool {
    if sd.len() < VGPU_STATIC_DATA_BYTES {
        return false;
    }

    // NV2080_CTRL_GPU_GET_GID_INFO_PARAMS_v03_00 (off=0x1008, size=0x10c)
    wr32(sd, 0x1008, 0);
    wr32(sd, 0x1008 + 4, 0);
    if let Some(uuid) = f.uuid {
        wr32(sd, 0x1008 + 8, 16);
        copy(&mut sd[0x1008 + 12..0x1008 + 28], &uuid);
    }

    // NV2080_CTRL_CMD_FB_GET_FB_REGION_INFO_PARAMS_v2B_02 (off=0x1148, size=0x388)
    wr32(sd, 0x1148, 1);
    wr64(sd, 0x1148 + 8, 0);
    wr64(sd, 0x1148 + 16, f.vram_bytes.saturating_sub(1));
    wr64(sd, 0x1148 + 24, 0);
    wr32(sd, 0x1148 + 32, 0);
    sd[0x1148 + 36] = 1; // supportCompressed
    sd[0x1148 + 37] = 1; // supportISO
    sd[0x1148 + 38] = 0; // bProtected

    // VGPU_STATIC_DATA_v2E_0C (off=0x1c8, size=0x228)
    let sd_off = 0x1c8usize;
    wr64(sd, sd_off, 0); // fbTaxLength
    wr64(sd, sd_off + 0x08, f.vram_bytes);
    wr32(sd, sd_off + 0x10, f.fb_bus_width);
    wr64(sd, sd_off + 0x18, u64::from(f.fbp_mask));
    wr32(sd, sd_off + 0x20, f.fbp_mask);
    wr64(sd, sd_off + 0x28, 0x3f); // ltcMask
    wr32(sd, sd_off + 0x30, 12); // ltsCount
    wr32(sd, sd_off + 0x34, 0); // subProcessIsolation
    wr32(sd, sd_off + 0x38, f.l2_cache_bytes);
    sd[sd_off + 0x3c] = 0; // poisonFuseEnabled
    sd[sd_off + 0x3d] = 1; // guestManagedHwAlloc
    copy(&mut sd[sd_off + 0x3e..sd_off + 0x3e + 64], f.profile_name);
    for i in 0..64usize {
        sd[sd_off + 0x3e + 64 + i * 2] = f.profile_name[i];
        sd[sd_off + 0x3e + 64 + i * 2 + 1] = 0;
    }
    copy(&mut sd[sd_off + 0x3e + 192..sd_off + 0x3e + 256], f.profile_name);
    sd[sd_off + 0x13e] = 1; // bSplitVasBetweenServerClientRm
    wr64(sd, sd_off + 0x140, 0x2000_0000); // maxSupportedPageSize (512M)
    sd[sd_off + 0x148] = 0; // bFlaSupported
    sd[sd_off + 0x149] = 1; // bPerRunlistChannelRamEnabled
    sd[sd_off + 0x14a] = 0; // bAtsSupported
    sd[sd_off + 0x14b] = 1; // bPerSubCtxheaderSupported
    let method_bytes = f.method_buffer_raw.max(0x1000).saturating_add(0xfff) & !0xfff;
    wr32(sd, sd_off + 0x158, method_bytes);
    if let Some(caps) = f.fifo_caps {
        copy(&mut sd[sd_off + 0x160..sd_off + 0x160 + 23], &caps);
    }
    for i in 0..4usize {
        wr64(sd, sd_off + 0x1f8 + i * 8, f.eng_mask[i]);
    }
    wr32(sd, sd_off + 0x218, 1_800_000); // maxGpcClkFreqKHz
    wr32(sd, sd_off + 0x21c, 7_500_000); // maxDramClkFreqKHz
    wr32(sd, sd_off + 0x220, 1_500_000); // maxNvdClkFreqKHz

    // VGPU_STATIC_PROPERTIES_v29_03 (off=0x1dc0, size=0x20)
    wr32(sd, 0x1dc0 + 0x08, VF_CHANNELS_PER_GFID as u32); // channelCount
    wr64(sd, 0x1dd0, f.vmmu_segment_bytes);
    wr32(sd, 0x1dc0 + 0x18, 2); // firstAsyncCEIdx

    // VGPU_GET_LATENCY_BUFFER_SIZE_v27_02 (off=0xab40, 84 * 12 bytes = 1008)
    for eng in 0..84usize {
        let off = 0xab40 + eng * 12;
        wr32(sd, off, eng as u32);
        wr32(sd, off + 4, 1024); // gpEntries
        wr32(sd, off + 8, 4096); // pbEntries
    }

    // NVA080_CTRL_VGPU_GET_CONFIG_PARAMS_v21_0C (off=0xb438, size=0x48)
    wr32(sd, 0xb438 + 0x08, 1); // cudaEnabled
    let vgpu_caps =
        (1u32 << 1) | (1u32 << 7) | (1u32 << 11) | (1u32 << 12) | (1u32 << 16) | (1u32 << 23);
    wr32(sd, 0xb438 + 0x34, vgpu_caps);
    wr32(sd, 0xb438 + 0x38, 7680 * 4320); // maxPixels
    wr32(sd, 0xb438 + 0x3c, 0x3); // uvmEnabledFeatures

    // VGPU_DISPLAYLESS_INFO_v2D_00 (off=0x12e88, size=0x34)
    wr32(sd, 0x12e88, 1); // heads.numHeads
    wr32(sd, 0x12e88 + 0x0c, 3840); // maxHResolution
    wr32(sd, 0x12e88 + 0x10, 2160); // maxVResolution

    true
}

#[inline(never)]
pub(crate) fn populate_vgpu_static_blobs(
    gpu_id: u32,
    vram_bytes: u64,
    profile_name: &[u8; 64],
    fb_bus_width: u32,
    fbp_mask: u32,
    l2_cache_bytes: u32,
    sd: &mut [u8],
    gr: &mut [u8],
) -> bool {
    if sd.len() < VGPU_STATIC_DATA_BYTES || gr.len() < VGPU_GR_STATIC_INFO_BYTES {
        return false;
    }
    #[cfg(not(test))]
    let _lock = NodeLockGuard::acquire();
    let Some(gpu) = pf(gpu_id) else {
        return false;
    };
    let Ok(geometry) = VmmuGeometry::read(&mut bar0(gpu.pci), ArchFamily::Ampere) else {
        return false;
    };
    let info = &gpu.mem.info;
    let (client, dev, subdev, uuid) = (info.client, info.device, info.subdevice, info.uuid);
    if client == 0 || dev == 0 || subdev == 0 {
        return false;
    }

    zero(sd);
    zero(gr);

    // --- 1. GET_CONSOLIDATED_GR_STATIC_INFO (0x20d70 = 134,512 bytes) ---
    let sm_order_bytes =
        if gpu.gmc() { SM_ORDER_GUEST_BYTES } else { GR_ENGINES * SM_ORDER_580_STRIDE };
    let Ok((0, Some(reply))) =
        gpu.rm_control_in_scratch(client, subdev, GET_GLOBAL_SM_ORDER, sm_order_bytes, |_| Ok(()))
    else {
        return false;
    };
    encode_vf_sm_order(reply, &mut gr[0x00fc0..0x00fc0 + SM_ORDER_GUEST_BYTES]);

    let abi = firmware_abi(gpu);
    let Some(gr_info_size) = firmware_param_size(abi, STATIC_KGR_GET_INFO) else {
        return false;
    };
    let Ok(mut gr_info) = ga10x_mem::params(gr_info_size) else {
        return false;
    };
    if populate_vf_direct_gr_static(
        gr,
        gr_info.get(),
        |cmd| firmware_param_size(abi, cmd),
        |cmd, out| query_pf_ctrl_into(gpu, client, subdev, cmd, out),
    )
    .is_err()
    {
        return false;
    }
    // STATIC_KGR_GET_FLOORSWEEPING_MASKS at the active firmware's size, re-laid out per engine.
    {
        let Some(fs_size) = firmware_param_size(abi, STATIC_KGR_GET_FLOORSWEEPING_MASKS) else {
            return false;
        };
        let stride = fs_size / GR_ENGINES;
        let Some(gpcs) =
            (fs_size % GR_ENGINES == 0).then(|| floorsweeping_gpcs(stride)).flatten()
        else {
            return false;
        };
        let Ok(mut p) = ga10x_mem::params(fs_size) else {
            return false;
        };
        let p = p.get();
        if query_pf_ctrl_into(gpu, client, subdev, STATIC_KGR_GET_FLOORSWEEPING_MASKS, p)
            != NvStatus::OK
        {
            return false;
        }
        let guest = &mut gr[0x19ee8..0x19ee8 + GR_ENGINES * FLOORSWEEPING_GUEST_STRIDE];
        for (src, dst) in
            p.chunks_exact(stride).zip(guest.chunks_exact_mut(FLOORSWEEPING_GUEST_STRIDE))
        {
            encode_floorsweeping(src, gpcs, dst);
        }
    }

    // --- 2. GET_STATIC_DATA (0x12ebc = 77,500 bytes) ---
    // Direct PF subdevice controls whose SDK layout == 620.73.04 wire layout:
    for (cmd, range) in [
        (0x2080_0808, 0x1118..0x1118 + 0x30),   // BIOS_GET_SKU_INFO
        (0x2080_01b0, 0xbfc0..0xbfc0 + 0x504),  // GPU_GET_CONSTRUCTED_FALCON_INFO
        (0x2080_0a40, 0xc4d0..0xc4d0 + 0x6004), // INTERNAL_GET_DEVICE_INFO_TABLE
        (0x2080_0a1c, 0x124d8..0x124d8 + 0x28), // INTERNAL_MEMSYS_GET_STATIC_CONFIG
    ] {
        let _ = query_pf_ctrl_into(gpu, client, subdev, cmd, &mut sd[range]);
    }

    // CE_GET_ALL_CAPS (0x20802a0a) and the v2E_0A blob have caps at +0x00 and present at +0x80.
    let ce_stubbed = gpu.mem.ce_stubbed
        | if gpu.mem.ce_class_db {
            0
        } else {
            nv_rs_core::gpu::gsp_split_turing::LEGACY_SPLIT_STUBBED_CE_MASK
        };
    {
        let Ok(mut p) = ga10x_mem::params(136) else { return false };
        let p = p.get();
        if query_pf_ctrl_into(gpu, client, subdev, 0x2080_2a0a, p) == NvStatus::OK {
            encode_vf_ce_caps(p, ce_stubbed, sd);
        }
    }

    // VGPU_FIFO_GET_DEVICE_INFO_TABLE_v30_01 (off=0x1de0, 8 * 3468 bytes) + engineList bitmask.
    let mut eng_mask = [0u64; 4];
    let stride = if gpu.gmc() {
        nv_rs_core::gpu::gsp_gmc::rm_layout::device_info_entry_bytes()
    } else {
        100
    };
    let Ok(mut entries) = ga10x_mem::params(12 + 32 * stride) else {
        return false;
    };
    let query = |p: &mut [u8]| forward_pf_control(gpu, client, subdev, 0x2080_1112, p);
    let Ok(notif_count) =
        copy_vf_fifo_device_info(sd, entries.get(), stride, &mut eng_mask, query)
    else {
        return false;
    };
    if notif_count > 0 {
        wr32(sd, 0x1580, notif_count as u32);
    }
    populate_vgpu_intr_tables_from_kernel(gpu, client, subdev, sd, notif_count);

    let mut method = [0u8; 4];
    let _ = query_pf_ctrl_into(gpu, client, subdev, 0x2080_2a08, &mut method);
    let mut caps = [0u8; 48];
    let fifo_caps =
        (query_pf_ctrl_into(gpu, client, dev, 0x0080_1109, &mut caps) == NvStatus::OK).then(|| {
            let mut out = [0u8; 23];
            copy(&mut out, &caps[..23]);
            out
        });
    mask_stubbed_ces(&mut eng_mask, ce_stubbed);
    let fields = VgpuStaticDataFields {
        vram_bytes,
        profile_name,
        fb_bus_width,
        fbp_mask,
        l2_cache_bytes,
        uuid,
        method_buffer_raw: rd32(&method, 0),
        fifo_caps,
        eng_mask,
        vmmu_segment_bytes: geometry.segment_bytes(),
    };
    if !write_vgpu_static_data_fields(sd, &fields) {
        return false;
    }

    // VGPU_FB_GET_LTC_INFO_FOR_FBP_v2D_03 (off=0xb160, 24 * 12 bytes = 288):
    // SDK 0x20801328 is 20 bytes; wire v2D_03 uses the first 12 bytes (fbpIndex, ltcMask, ltcCount).
    for fbp in 0..24u32 {
        let mut ltc_sdk = [0u8; 20];
        wr32(&mut ltc_sdk, 0, fbp);
        if forward_pf_control(gpu, client, subdev, 0x2080_1328, &mut ltc_sdk) == NvStatus::OK {
            let off = 0xb160 + (fbp as usize) * 12;
            copy(&mut sd[off..off + 12], &ltc_sdk[..12]);
        } else {
            break;
        }
    }

    true
}

fn invalidate_tlb(mem: &Ga10xMem, pdb: u64) -> Result<(), i32> {
    const MMU_INVALIDATE: u32 = 0x0010_0cbc;
    let wait = || {
        if crate::ga10x_gsp::poll_busy(100_000, || mem.regs.rd(MMU_INVALIDATE) & (1 << 31) == 0) {
            Ok(())
        } else {
            Err(ETIMEDOUT)
        }
    };
    wait()?;
    if pdb == 0 {
        mem.regs.wr_checked(MMU_INVALIDATE, 0x8000_00c3)?;
    } else {
        mem.regs.wr_checked(0x0010_0cb8, (((pdb >> 12) as u32) & 0x0fff_ffff) << 4)?;
        mem.regs.wr_checked(0x0010_0cec, ((pdb >> 40) & 0xf_ffff) as u32)?;
        mem.regs.wr_checked(MMU_INVALIDATE, 0x8000_00c1)?;
    }
    wait()?;
    mem.tlb_invalidate(pdb)
}

pub(crate) fn vf_tlb_invalidate(mem: &Ga10xMem, gfid: Gfid, pdb: u64) -> Result<(), i32> {
    // Arm the PF PRI MMU GFID selector for the 0x100cbc invalidate; clear it on every path.
    // A selector-clear failure takes precedence over an invalidate error because leaving
    // `VF_INVALIDATE_GFID` armed would misroute subsequent PF invalidations.
    let armed = mem.regs.wr_checked(VF_INVALIDATE_GFID, gfid.get() << 26);
    let result = armed.and_then(|()| invalidate_tlb(mem, pdb));
    mem.regs.wr_checked(VF_INVALIDATE_GFID, 0).and(result)
}

fn idle_channels_payload_len(payload: &[u8]) -> Result<(usize, usize), NvStatus> {
    if payload.len() < 12 {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let count = rd32(payload, 8) as usize;
    if count > (payload.len() - 12) / 12 {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    Ok((count, 12 + count * 12))
}

fn rewrite_idle_channels_payload(
    vf: &VfSession, gfid: Gfid, payload: &[u8], out: &mut [u8],
) -> Result<usize, NvStatus> {
    if vf.slot(gfid).is_none() {
        return Err(status::INVALID_STATE);
    }
    let (count, total) = idle_channels_payload_len(payload)?;
    if out.len() < total {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    copy(&mut out[..total], &payload[..total]);
    for off in (0..count).map(|i| 12 + i * 12) {
        let client = vf.firmware_client(gfid, rd32(out, off))?;
        vf.active_client(gfid, client)?;
        wr32(out, off, client);
    }
    Ok(total)
}

#[inline(never)]
pub(crate) fn vf_idle_channels_gsp(gpu_id: u32, gfid: Gfid, payload: &[u8]) -> Option<NvStatus> {
    #[cfg(not(test))]
    let _lock = NodeLockGuard::acquire();
    let gpu = pf(gpu_id)?;
    if gpu.vf.slot(gfid).is_none() {
        return Some(status::INVALID_STATE);
    }
    let total = match idle_channels_payload_len(payload) {
        Ok((_, total)) => total,
        Err(st) => return Some(st),
    };
    let (p, vf) = match gpu.scratch_with_vf(total) {
        Ok(request) => request,
        Err(e) => return Some(rm_status(Err(e))),
    };
    if let Err(st) = rewrite_idle_channels_payload(vf, gfid, &payload[..total], p) {
        return Some(st);
    }
    Some(rm_status(gpu.rpc_scratch(func::IDLE_CHANNELS, total).map(|(st, _)| st)))
}

// stock divergence SD-5452: while a page-directory hold is active, invalidate every PDB (PDB 0)
// instead of the guest-requested PDB, so no translation cached under the held directory survives.
fn effective_invalidate_pdb(slot: &VfVmmuSlot, pdb_gpa: u64, reg_val: u32) -> Result<u64, NvStatus> {
    let pdb = slot.invalidate_pdb(pdb_gpa, reg_val)?;
    Ok(if slot.page_directory_hold.is_some() { 0 } else { pdb })
}

#[inline(never)]
pub(crate) fn vf_invalidate_tlb_gsp(
    gpu_id: u32, gfid: Gfid, pdb_gpa: u64, reg_val: u32,
) -> Option<NvStatus> {
    #[cfg(not(test))]
    let _lock = NodeLockGuard::acquire();
    let gpu = pf(gpu_id)?;
    let Some(slot) = gpu.vf.slot(gfid) else {
        return Some(status::INVALID_STATE);
    };
    let pdb = match effective_invalidate_pdb(slot, pdb_gpa, reg_val) {
        Ok(pdb) => pdb,
        Err(st) => return Some(st),
    };
    let st = vf_tlb_invalidate(&gpu.mem, gfid, pdb);
    trace(gpu, 67, pdb_gpa as u32, reg_val);
    Some(rm_status(st.map(|()| 0)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ga10x_gsp::fixture_gsp_regs;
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

    fn empty_session() -> std::boxed::Box<VfSession> {
        let geometry = ready_slot().geometry;
        std::boxed::Box::new(VfSession {
            slots: PerGfid::new(core::array::from_fn(|_| VfVmmuSlot::empty(geometry))),
            vmmu_ownership: VmmuOwnership::default(),
            clients: [VfClient::EMPTY; VF_CLIENTS_PER_GFID * (MAX_VF_VMMU_GFIDS - 1)],
            channels: VfChannels::EMPTY,
            pending_pdb_writes: [PendingPdbWrite::NONE;
                VF_CHANNELS_PER_GFID * (MAX_VF_VMMU_GFIDS - 1)],
            va_spaces: [GspVaSpace { client: 0, handle: 0, pde3: 0 }; 32],
            device_default_vas: [GspVaSpace { client: 0, handle: 0, pde3: 0 }; 32],
            runlists: [VfRunlist::EMPTY; 16],
            pf_video_last: 0,
            stall_logs: 0,
        })
    }

    #[test]
    fn vf_session_slots_reservations_scrubs_and_runlists() {
        static SCRUB: VfReservation = VfReservation::new_for_test(VF_RESERVATION_SCRUBBING);
        static READY: VfReservation = VfReservation::new_for_test(VF_RESERVATION_OWNED);
        let mut vf = empty_session();
        assert_eq!(vf.pf_chid_limit(), usize::MAX);
        assert!(!vf.has_reservations() && !vf.has_only_provisional_reservations());
        assert!(vf.slot(G1).is_none() && vf.start_retiring(G1).is_none());

        vf.record_runlist(0, 0, 0x10);
        vf.record_runlist(99, 0x1000, 0x20);
        vf.record_runlist(1, 0x2000, 0x30);
        assert_eq!((vf.runlists[0].pri, vf.runlists[1].pri, vf.runlists[1].chram), (0, 0x2000, 0x30));

        vf.slots[G1] = VfVmmuSlot { ready: false, reservation: Some(&SCRUB), ..ready_slot() };
        assert_eq!(vf.pf_chid_limit(), PF_CHIDS as usize);
        assert!(vf.has_reservations() && vf.has_only_provisional_reservations());
        assert!(vf.slot(G1).is_none() && vf.start_retiring(G1).is_none());

        vf.cancel_scrubs();
        assert_eq!(SCRUB.state(), VF_RESERVATION_OWNED);
        assert_eq!(vf.start_retiring(G1).unwrap().bytes, ready_slot().bytes);

        vf.slots[G2] = VfVmmuSlot { reservation: Some(&READY), ..ready_slot() };
        assert!(vf.slot(G2).is_some() && vf.has_reservations() && !vf.has_only_provisional_reservations());
        assert!(!vf.start_retiring(G2).unwrap().ready);
        assert!(vf.slot(G2).is_none() && vf.has_only_provisional_reservations());
        assert!(record_vas(&mut vf.va_spaces, 1, 2, 0x1000) && record_vas(&mut vf.device_default_vas, 1, 3, 0x2000));
        assert_eq!((vf.va_spaces[0].pde3, vf.device_default_vas[0].pde3, vf.pf_video_last, vf.stall_logs), (0x1000, 0x2000, 0, 0));
    }

    #[test]
    fn vf_session_clients_channels_free_and_doorbells() {
        let mut vf = empty_session();
        assert_eq!(VfSession::client_partition(G1), 0..VF_CLIENTS_PER_GFID);
        assert_eq!(VfSession::client_partition(G2), VF_CLIENTS_PER_GFID..2 * VF_CLIENTS_PER_GFID);
        assert!(!vf.owns_client_handle(0) && !vf.owns_client_handle(0x100));
        assert_eq!(vf.record_client_alloc(0, G1, 0, 0x100, Ok(0)), Err(status::INVALID_CLIENT));
        assert_eq!(vf.record_client_alloc(0, G1, 1, 0, Ok(0)), Err(status::INVALID_CLIENT));
        assert_eq!(vf.record_client_alloc(999, G1, 1, 0x100, Ok(0)), Err(status::INVALID_ARGUMENT));
        assert_eq!(vf.record_client_alloc(VF_CLIENTS_PER_GFID, G1, 1, 0x100, Ok(0)), Err(status::INVALID_ARGUMENT));
        assert_eq!(vf.record_client_alloc(0, G1, 1, 0x100, Ok(status::NO_MEMORY.0)), Err(status::NO_MEMORY));
        assert!(!vf.owns_client_handle(0x100));

        assert_eq!(vf.record_client_alloc(0, G1, 7, 0x100, Err((ETIMEDOUT, true))), Err(status::TIMEOUT));
        assert_eq!(vf.active_client(G1, 0x100), Err(status::INVALID_STATE));
        assert_eq!(vf.record_client_alloc(0, G1, 8, 0x100, Ok(0)), Err(status::INVALID_STATE));
        assert_eq!(vf.record_client_alloc(0, G1, 7, 0x100, Ok(0)), Ok(0));
        assert_eq!(vf.record_client_alloc(0, G1, 7, 0x100, Ok(0)), Err(status::INVALID_STATE));
        assert_eq!(vf.record_client_alloc(0, G1, 8, 0x101, Ok(0)), Err(status::INVALID_STATE));
        assert_eq!(vf.record_client_alloc(1, G1, 7, 0x101, Ok(0)), Err(status::INVALID_STATE));
        assert_eq!(vf.record_client_alloc(1, G1, 8, 0x100, Ok(0)), Err(status::INVALID_STATE));
        assert!(vf.owns_client_handle(0x100) && !vf.owns_client_handle(0x101) && vf.active_client(G1, 0x100) == Ok(0));
        assert_eq!((vf.firmware_client(G1, 7), vf.firmware_client(G1, 0)), (Ok(0x100), Err(status::INVALID_CLIENT)));
        assert_eq!((vf.guest_client(G1, 0x100), vf.guest_client(G2, 0x100)), (7, 0));

        let slot = vf.free_channel_slot(G1).unwrap();
        let mut freed = None;
        let mk_ch = |handle, rl, chid, method| VfChannel {
            client: 0x100, handle, gfid: G1, runlist: rl, guest_chid: chid,
            owned_method: method, owned_method_bytes: 0x1000, ..VfChannel::EMPTY
        };
        assert_eq!(
            vf.record_channel_alloc(VF_CHANNELS_PER_GFID, mk_ch(1, 1, 2, 0x5000), Ok(0), |a, n| freed = Some((a, n))),
            Err(status::INVALID_ARGUMENT)
        );
        assert_eq!(freed, None);
        assert_eq!(
            vf.record_channel_alloc(slot, mk_ch(0, 1, 2, 0x5500), Ok(0), |a, n| freed = Some((a, n))),
            Err(status::INVALID_ARGUMENT)
        );
        assert_eq!(freed, None);
        assert_eq!(
            vf.record_channel_alloc(slot, mk_ch(1, 1, 2, 0x6000), Err((ETIMEDOUT, false)), |a, n| freed = Some((a, n))),
            Err(status::TIMEOUT)
        );
        assert_eq!(freed, Some((0x6000, 0x1000)));
        assert_eq!(
            vf.record_channel_alloc(slot, mk_ch(2, 1, 3, 0x7000), Err((ETIMEDOUT, true)), |_, _| panic!("must retain")),
            Err(status::TIMEOUT)
        );
        assert_eq!((vf.channels[slot].phase, vf.channels[slot].lifetime), (VfChannelPhase::Retiring, RmObjectLifetime::AllocUnconfirmed));
        freed = None;
        assert_eq!(
            vf.record_channel_alloc(slot, mk_ch(3, 1, 4, 0x8000), Ok(0), |a, n| freed = Some((a, n))),
            Err(status::INVALID_STATE)
        );
        assert_eq!((freed, vf.channels[slot].handle), (None, 2));
        let slot2 = vf.free_channel_slot(G1).unwrap();
        assert_ne!(slot2, slot);
        assert_eq!(vf.record_channel_alloc(slot2, mk_ch(3, 1, 4, 0x8000), Ok(0), |_, _| panic!("must retain")), Ok(()));

        let tok = vf.channels[slot2].work_submit_token();
        assert!(vf.channel_for_token(G1, tok).is_none());
        vf.slots[G1] = ready_slot();
        assert_eq!(vf.channel_for_token(G1, tok).unwrap().handle, 3);
        assert!(vf.channel_for_token(G2, tok).is_none());
        assert_eq!(vf.runlists_for_free(&vf.clients[0], 3), 1 << 1);
        assert_eq!(vf.confirm_free(999, 0x100, Ok(0)), status::INVALID_CLIENT);
        assert_eq!(vf.confirm_free(0, 3, Err((ETIMEDOUT, true))), status::TIMEOUT);
        assert_eq!(vf.confirm_free(0, 3, Ok(status::INVALID_OBJECT_HANDLE.0)), NvStatus::OK);
        let slot3 = vf.free_channel_slot(G1).unwrap();
        let mut ch4 = mk_ch(4, 1, 5, 0x9000);
        ch4.parent = 0x40;
        assert_eq!(vf.record_channel_alloc(slot3, ch4, Ok(0), |_, _| panic!("must retain")), Ok(()));
        let tok3 = vf.channels[slot3].work_submit_token();
        assert_eq!(vf.channel_for_token(G1, tok3).unwrap().handle, 4);
        assert_eq!(vf.confirm_free(0, 0x40, Ok(0)), NvStatus::OK);
        assert!(vf.channel_for_token(G1, tok3).is_none());
        let slot4 = vf.free_channel_slot(G1).unwrap();
        assert_eq!(vf.record_channel_alloc(slot4, mk_ch(5, 1, 5, 0xa000), Ok(0), |_, _| panic!("must retain")), Ok(()));
        assert_eq!(vf.channel_for_token(G1, tok3).unwrap().handle, 5);
        let slot5 = vf.free_channel_slot(G1).unwrap();
        assert_eq!(vf.record_channel_alloc(slot5, mk_ch(6, 1, 5, 0xb000), Ok(0), |_, _| panic!("must retain")), Err(status::INVALID_STATE));
        assert_eq!(vf.confirm_free(0, 0x100, Err((ETIMEDOUT, true))), status::TIMEOUT);
        assert!(vf.channel_for_token(G1, tok).is_none());

        let mut released = 0u32;
        vf.release_clients(|h| released = h);
        assert_eq!((released, vf.owns_client_handle(0x100)), (0x100, false));
    }

    #[test]
    fn runlist_programming_and_publish_vmmu() {
        struct MockIo { cfg100: u32, cfg10x: u32, fail_write: Option<u32>, writes: Vec<(u32, u32)> }
        impl RegisterIo for MockIo {
            fn read32(&mut self, off: u32) -> Result<u32, NvStatus> {
                match off {
                    0x1280 => Ok(self.cfg100),
                    0x1300 => Ok(self.cfg10x),
                    _ => Ok((512 << 22) | 1),
                }
            }
            fn write32(&mut self, off: u32, val: u32) -> Result<(), NvStatus> {
                if self.fail_write == Some(off) { return Err(status::INVALID_STATE); }
                self.writes.push((off, val));
                Ok(())
            }
        }
        assert_eq!((runlist_capacity(0), runlist_capacity(0x8000_007f), runlist_capacity(0x1fff)), (2048, 128, 8192));

        let mut io = MockIo { cfg100: 0x8000_01ff, cfg10x: 0, fail_write: None, writes: Vec::new() };
        let mut rl = VfRunlist::EMPTY;
        assert_eq!(program_runlist_gfid(&mut io, &mut rl, G1), Err(status::INVALID_STATE));
        rl.pri = 0x1000;
        assert_eq!(runlist_config(&mut io, &rl), Ok((0x1280, 0x8000_01ff)));
        for fault in [u32::MAX, 0xbad0_0000] {
            io.cfg10x = fault;
            assert_eq!(runlist_config(&mut io, &rl), Ok((0x1280, 0x8000_01ff)));
        }
        io.cfg100 = 0;
        assert_eq!(runlist_config(&mut io, &rl), Err(status::INVALID_STATE));
        io.cfg10x = 0;
        io.cfg100 = 0x8000_007f;
        assert_eq!(program_runlist_gfid(&mut io, &mut rl, G1), Err(status::INSUFFICIENT_RESOURCES));
        assert_eq!((rl.config_reg, io.writes.len()), (0, 0));

        io.cfg100 = 0;
        io.fail_write = Some(0x1304);
        assert_eq!(program_runlist_gfid(&mut io, &mut rl, G1), Err(status::INVALID_STATE));
        assert_eq!((rl.config_reg, rl.configured_gfids), (0x1300, 0));
        assert_eq!(io.writes, vec![(0x1300, 0x8000_0000 | (PF_CHIDS - 1))]);
        io.fail_write = None;
        assert_eq!(program_runlist_gfid(&mut io, &mut rl, G1), Ok(()));
        assert_eq!(io.writes[1], (0x1304, 0x8000_0000 | (PF_CHIDS << 16) | (VF_CHIDS - 1)));
        assert_eq!(rl.restore_gfid(&mut io, G1, true), Ok(()));
        assert_eq!(rl.config_reg, 0);

        let geo = ready_slot().geometry;
        for inv in [Err(ETIMEDOUT), Ok(())] {
            let mut vf = empty_session();
            vf.slots[G1] = VfVmmuSlot {
                base: 4 * geo.segment_bytes(), bytes: geo.segment_bytes(),
                scrub_flush_pending: true, ready: false, ..ready_slot()
            };
            vf.record_runlist(0, 0x1000, 0);
            vf.runlists[0].config_reg = 0x1300;
            vf.record_runlist(0, 0x1800, 0);
            assert_eq!((vf.runlists[0].pri, vf.runlists[0].config_reg), (0x1000, 0x1300));
            vf.runlists[0].config_reg = 0;
            vf.record_runlist(0, 0x1800, 0);
            assert_eq!(vf.runlists[0].pri, 0x1800);
            vf.record_runlist(0, 0x1000, 0);
            let mut vio = MockIo { cfg100: 0, cfg10x: 0, fail_write: None, writes: Vec::new() };
            assert_eq!(vf.publish_vmmu(&mut vio, G1, || Err(ETIMEDOUT), || Ok(())), false);
            assert!(!vf.slots[G1].vmmu_started && vf.slots[G1].scrub_flush_pending);
            assert_eq!(vf.publish_vmmu(&mut vio, G1, || Ok(()), || inv), inv.is_ok());
            assert_eq!((vf.slots[G1].ready, vf.runlists[0].configured_gfids != 0), (inv.is_ok(), inv.is_ok()));
            if inv.is_ok() {
                vf.record_runlist(0, 0x3000, 0);
                assert_eq!(vf.runlists[0].pri, 0x1000);
                vf.record_runlist(1, 0x2000, 0);
                assert!(vf.slot(G1).is_none());
                vio.fail_write = Some(0x2304);
                assert!(!vf.publish_vmmu(&mut vio, G1, || Ok(()), || Ok(())));
                assert!(vf.slot(G1).is_none());
            }
        }
    }

    #[test]
    fn vf_params_and_guest_top_translation_enforce_bounds_and_collisions() {
        let mut raw = [0u8; 12];
        let mut p = VfParams(&mut raw);
        assert_eq!((p.put_u32(0, 0x1122_3344), p.put_u64(4, 0x0102_0304_0506_0708)), (Ok(()), Ok(())));
        assert_eq!((p.u32(0), p.u64(4), p.bytes().len()), (Ok(0x1122_3344), Ok(0x0102_0304_0506_0708), 12));
        for bad in [9, usize::MAX] {
            assert_eq!((p.u32(bad), p.put_u32(bad, 1)), (Err(status::INVALID_PARAM_STRUCT), Err(status::INVALID_PARAM_STRUCT)));
        }
        assert_eq!((p.u64(5), p.put_u64(usize::MAX, 1), p.field(12, 1)),
            (Err(status::INVALID_PARAM_STRUCT), Err(status::INVALID_PARAM_STRUCT), Err(status::INVALID_PARAM_STRUCT)));

        let mut vf = empty_session();
        assert_eq!((vf.record_client_alloc(0, G1, 0x10, 0x100, Ok(0)), vf.record_client_alloc(1, G1, 0x20, 0x200, Ok(0))), (Ok(0), Ok(1)));
        let mut top = [0u8; 20];
        let words = |b: &[u8]| [rd32(b, 0), rd32(b, 4), rd32(b, 8), rd32(b, 12), rd32(b, 16)];
        for (i, v) in [0x10, 0x10, 0x10, 0x20, 0x20].into_iter().enumerate() { wr32(&mut top, i * 4, v); }
        for (esc, short, expected) in [
            (0x29, 8, [0x100, 0x100, 0x100, 0x20, 0x20]), (0x2b, 8, [0x100, 0x100, 0x100, 0x20, 0x20]),
            (0x2a, 4, [0x100, 0x100, 0x10, 0x20, 0x20]), (0x34, 16, [0x100, 0x100, 0x10, 0x200, 0x200]),
            (0x99, 0, [0x100, 0x10, 0x10, 0x20, 0x20]),
        ] {
            assert_eq!(GuestTop::resolve(&vf, G1, esc, &top[..short]), Err(status::INVALID_PARAM_STRUCT));
            let gt = GuestTop::resolve(&vf, G1, esc, &top).unwrap();
            assert_eq!(gt.apply(&mut top), Ok(()));
            assert_eq!(words(&top), expected);
            assert_eq!(gt.restore(&mut top), Ok(()));
            assert_eq!(words(&top), [0x10, 0x10, 0x10, 0x20, 0x20]);
            if short > 0 {
                let mut trunc = top[..short].to_vec();
                assert_eq!((gt.apply(&mut trunc), gt.restore(&mut trunc)), (Err(status::INVALID_PARAM_STRUCT), Err(status::INVALID_PARAM_STRUCT)));
                assert_eq!(trunc, top[..short]);
            }
        }
        wr32(&mut top, 4, 0x100);
        assert_eq!(GuestTop::resolve(&vf, G1, 0x2a, &top), Err(status::INVALID_OBJECT_HANDLE));
        wr32(&mut top, 4, 0x77);
        wr32(&mut top, 16, 0x200);
        assert_eq!(GuestTop::resolve(&vf, G1, 0x34, &top), Err(status::INVALID_OBJECT_HANDLE));
        wr32(&mut top, 12, 0x99);
        assert_eq!(GuestTop::resolve(&vf, G1, 0x34, &top), Err(status::INVALID_CLIENT));
    }

    #[test]
    fn names_embedded_fields_root_checks_and_confirming_pd_control() {
        assert_eq!((names_client(0x10, 0x10, 0x100), names_client(0x55, 0x10, 0x100)), (Ok(true), Ok(false)));
        assert_eq!((names_client(0x100, 0x10, 0x100), names_client(0, 0, 0x100)), (Err(status::INVALID_OBJECT_HANDLE), Err(status::INVALID_CLIENT)));
        assert_eq!((check_new_object_name(0x10, 0x10, 0x100), check_new_object_name(0x100, 0x10, 0x100), check_new_object_name(0x55, 0x10, 0x100)),
            (Err(status::INSERT_DUPLICATE_NAME), Err(status::INVALID_OBJECT_HANDLE), Ok(())));

        let mut top = [0u8; 16];
        wr32(&mut top, 8, 0x2080_012b);
        wr32(&mut top, 12, 0x80);
        assert_eq!((embedded_client_fields(0x2a, &top), embedded_client_fields(0x2b, &top)),
            (vf_client_fields::control_fields(0x2080_012b), vf_client_fields::alloc_fields(0x80)));
        assert_eq!((embedded_client_fields(0x2a, &top[..8]), embedded_client_fields(0x2b, &top[..12]), embedded_client_fields(0x29, &top)),
            (ClientFields::EMPTY, ClientFields::EMPTY, ClientFields::EMPTY));

        let mut vf = empty_session();
        assert_eq!(vf.record_client_alloc(0, G1, 0x10, 0x100, Ok(0)), Ok(0));
        assert!(!allocates_root(&top) && !allocates_root(&top[..12]));
        for class in [0, 1, 0x41] {
            for (off, v) in [(0, 0x20), (4, 0), (8, 0), (12, class)] { wr32(&mut top, off, v); }
            assert!(allocates_root(&top));
            assert_eq!(check_root_shape(&mut top), Ok(()));
            assert_eq!(rd32(&top, 8), 0x20);
        }
        assert_eq!(check_root_shape(&mut top[..8]), Err(status::INVALID_PARAM_STRUCT));
        wr32(&mut top, 0, 0);
        assert_eq!(check_root_shape(&mut top), Err(status::INVALID_CLIENT));
        wr32(&mut top, 0, 0x20);
        assert_eq!((check_new_root(&vf, G1, &top), check_new_root(&vf, G1, &top[..4])), (Ok(()), Err(status::INVALID_PARAM_STRUCT)));
        wr32(&mut top, 4, 0x55);
        assert_eq!(check_new_root(&vf, G1, &top), Err(status::OBJECT_NOT_FOUND));
        wr32(&mut top, 0, 0x10);
        assert_eq!(check_new_root(&vf, G1, &top), Err(status::INSERT_DUPLICATE_NAME));

        let (mut ctrl, mut set_p, mut unset_p) = ([0u8; 12], [0u8; 32], [0u8; 8]);
        for (off, v) in [(0, 0x10), (4, 0x80), (8, CTRL_CMD_DMA_SET_PAGE_DIRECTORY)] { wr32(&mut ctrl, off, v); }
        wr32(&mut set_p, 0x10, 0x30); wr32(&mut set_p, 0x14, 5); wr32(&mut unset_p, 0x00, 0x30);
        assert!(!is_confirming_page_directory_control(&vf, G1, 0x2a, &ctrl, &set_p));
        vf.slots[G1].page_directory_hold = Some(VfPageDirectoryHold {
            client: 0x100, device: 0x80, vaspace: 0x30, all_channels: false, ch_id: 5, late_reply: None, free_pending: false,
        });
        assert!(is_confirming_page_directory_control(&vf, G1, 0x2a, &ctrl, &set_p));
        assert!(!is_confirming_page_directory_control(&vf, G1, 0x2b, &ctrl, &set_p)
            && !is_confirming_page_directory_control(&vf, G1, 0x2a, &ctrl[..8], &set_p)
            && !is_confirming_page_directory_control(&vf, G1, 0x2a, &ctrl, &set_p[..28]));
        wr32(&mut set_p, 0x14, 6);
        assert!(!is_confirming_page_directory_control(&vf, G1, 0x2a, &ctrl, &set_p));
        wr32(&mut set_p, 0x0c, SET_PAGE_DIRECTORY_FLAGS_ALL_CHANNELS);
        assert!(is_confirming_page_directory_control(&vf, G1, 0x2a, &ctrl, &set_p));
        wr32(&mut ctrl, 8, CTRL_CMD_DMA_UNSET_PAGE_DIRECTORY);
        assert!(is_confirming_page_directory_control(&vf, G1, 0x2a, &ctrl, &unset_p)
            && !is_confirming_page_directory_control(&vf, G1, 0x2a, &ctrl, &unset_p[..4]));
        wr32(&mut ctrl, 0, 0x99);
        assert!(!is_confirming_page_directory_control(&vf, G1, 0x2a, &ctrl, &unset_p));
    }

    #[test]
    fn alloc_sizing_license_control_and_ramfc_userd() {
        let (mut tsg, mut ctx, mut other) = ([0u8; 32], [0u8; 16], [0u8; 32]);
        assert_eq!((vf_alloc_params_for_firmware(false, 0xa06c, &mut tsg).len(), vf_alloc_params_for_firmware(true, 0xa06c, &mut tsg).len(), vf_alloc_params_for_firmware(false, 0xa06c, &mut tsg[..20]).len()), (20, 32, 20));
        assert_eq!((vf_alloc_params_for_firmware(false, 0x9067, &mut ctx).len(), vf_alloc_params_for_firmware(true, 0x9067, &mut ctx).len(), vf_alloc_params_for_firmware(false, 0x90f1, &mut other).len()), (12, 16, 32));

        const CMD_109: u32 = 0x2081_0109;
        let mut p108 = [0x5au8; 16];
        p108[0] = 0;
        assert_eq!(vf_answer_license_control(CMD_BINARY_API_108, NvStatus::OK, &mut p108), NvStatus::OK);
        assert!(p108[0] == 1 && p108[1..].iter().all(|&b| b == 0x5a));
        p108[0] = 0;
        assert_eq!((vf_answer_license_control(CMD_BINARY_API_108, NvStatus::OK, &mut []), vf_answer_license_control(CMD_BINARY_API_108, status::INVALID_CLIENT, &mut p108), p108[0]), (NvStatus::OK, status::INVALID_CLIENT, 0));

        let (mut lic, mut unsup, mut err) = ([0xabu8; 176], [0xefu8; 176], [0x33u8; 176]);
        for init in [2, 1] {
            wr32(&mut lic, 0, init);
            assert_eq!(vf_answer_license_control(CMD_109, NvStatus::OK, &mut lic), NvStatus::OK);
            assert!(rd32(&lic, 0) == 2 && lic[4..].iter().all(|&b| b == 0xab));
        }
        assert_eq!(vf_answer_license_control(CMD_109, NvStatus::NOT_SUPPORTED, &mut unsup), NvStatus::OK);
        assert!(rd32(&unsup, 0) == 2 && unsup[4..].iter().all(|&b| b == 0));
        assert_eq!((vf_answer_license_control(CMD_109, NvStatus::NOT_SUPPORTED, &mut err[..172]), vf_answer_license_control(CMD_109, status::INVALID_CLIENT, &mut err), err.iter().all(|&b| b == 0x33)), (NvStatus::NOT_SUPPORTED, status::INVALID_CLIENT, true));

        let slot = ready_slot();
        let gpa = slot.bytes - VF_CHANNEL_USERD_BYTES;
        assert_eq!(ramfc_userd(&slot, slot.base + gpa), Some(VfChannelBacking { gpa, spa: slot.base + gpa, bytes: VF_CHANNEL_USERD_BYTES }));
        for bad in [slot.base + gpa + 2, slot.base - 0x200, slot.base + slot.bytes] {
            assert!(ramfc_userd(&slot, bad).is_none());
        }
        assert!(ramfc_userd(&VfVmmuSlot { ready: false, ..ready_slot() }, slot.base).is_none());
    }

    #[test]
    fn context_zombie_pdb_and_reserved_pdes_are_atomic() {
        let slot = ready_slot();
        let mut raw = [0u8; 8];
        wr64(&mut raw, 0, 0x1000);
        assert_eq!(translate_fbmem(&slot, &mut VfParams(&mut raw[..4]), 0, 0x1000, true), Err(status::INVALID_PARAM_STRUCT));
        assert_eq!((translate_fbmem(&slot, &mut VfParams(&mut raw), 0, 0, true), translate_fbmem(&slot, &mut VfParams(&mut raw), 0, 0x1000, false), rd64(&raw, 0)), (Ok(()), Ok(()), 0x1000));
        assert_eq!((translate_fbmem(&slot, &mut VfParams(&mut raw), 0, 0x1000, true), rd64(&raw, 0)), (Ok(()), slot.base + 0x1000));

        let mut z = [0u8; 24];
        assert_eq!(check_vf_zombie_subctx_pdb(&slot, &VfParams(&mut z)), Err(NvStatus::INVALID_ARGUMENT));
        for (o, v) in [(0, 0x8_0000_0000), (8, 0x1000)] { wr64(&mut z, o, v); }
        wr32(&mut z, 0x10, 1);
        assert_eq!(check_vf_zombie_subctx_pdb(&slot, &VfParams(&mut z)), Ok(()));
        wr32(&mut z, 0x10, 2);
        assert_eq!(check_vf_zombie_subctx_pdb(&slot, &VfParams(&mut z)), Err(status::INVALID_ADDRESS));
        wr64(&mut z, 0, 0x1000);
        assert_eq!((check_vf_zombie_subctx_pdb(&slot, &VfParams(&mut z)), check_vf_zombie_subctx_pdb(&slot, &VfParams(&mut z[..16]))), (Ok(()), Err(status::INVALID_PARAM_STRUCT)));

        let mut init = [0u8; 0x38];
        wr32(&mut init, 0x20, 1);
        for (o, v) in [(0x18, 0x1234_5000), (0x30, 0x1000)] { wr64(&mut init, o, v); }
        assert_eq!((translate_context_control(&slot, 0, &mut VfParams(&mut init)), translate_context_control(&slot, CTRL_CMD_GPU_INITIALIZE_CTX, &mut VfParams(&mut init[..0x34]))), (Err(status::INVALID_PARAM_STRUCT), Err(status::INVALID_PARAM_STRUCT)));
        assert_eq!((translate_context_control(&slot, CTRL_CMD_GPU_INITIALIZE_CTX, &mut VfParams(&mut init)), rd64(&init, 0x18)), (Ok(()), 0x1234_5000));
        wr32(&mut init, 0x20, 4);
        wr64(&mut init, 0x18, 0);
        assert_eq!((translate_context_control(&slot, CTRL_CMD_GPU_INITIALIZE_CTX, &mut VfParams(&mut init)), rd64(&init, 0x18)), (Ok(()), slot.base));

        let mut promote = [0u8; 0x30 + 2 * 32];
        wr32(&mut promote, 0x28, 17);
        assert_eq!(translate_context_control(&slot, CTRL_CMD_GPU_PROMOTE_CTX, &mut VfParams(&mut promote)), Err(status::INVALID_PARAM_STRUCT));
        wr32(&mut promote, 0x28, 2);
        for (o, v) in [(0x30, 0x1000), (0x40, 0x1000), (0x50, slot.bytes), (0x60, 0x1000)] { wr64(&mut promote, o, v); }
        assert_eq!((translate_context_control(&slot, CTRL_CMD_GPU_PROMOTE_CTX, &mut VfParams(&mut promote[..0x50])), rd64(&promote, 0x30)), (Err(status::INVALID_PARAM_STRUCT), 0x1000));
        assert_eq!((translate_context_control(&slot, CTRL_CMD_GPU_PROMOTE_CTX, &mut VfParams(&mut promote)), rd64(&promote, 0x30)), (Err(status::INVALID_ADDRESS), 0x1000));
        wr32(&mut promote, 0x68, 2);
        assert_eq!((translate_context_control(&slot, CTRL_CMD_GPU_PROMOTE_CTX, &mut VfParams(&mut promote)), rd64(&promote, 0x30), rd64(&promote, 0x50)), (Ok(()), slot.base + 0x1000, slot.bytes));
        let mut max_p = [0u8; 0x30 + 16 * 32];
        wr32(&mut max_p, 0x28, 16);
        for i in 0..16 { wr64(&mut max_p, 0x30 + i * 32, 0x1000); wr64(&mut max_p, 0x30 + i * 32 + 16, 0x1000); }
        assert_eq!((translate_context_control(&slot, CTRL_CMD_GPU_PROMOTE_CTX, &mut VfParams(&mut max_p)), rd64(&max_p, 0x30 + 15 * 32)), (Ok(()), slot.base + 0x1000));

        let mut pdes = [0u8; COPY_PDES_BYTES];
        wr32(&mut pdes, 0x20, 7);
        assert_eq!(translate_reserved_pdes(&slot, &mut pdes), Err(status::INVALID_PARAM_STRUCT));
        wr32(&mut pdes, 0x20, 2);
        for (o, v) in [(0x28, 0x1000), (0x30, 0x1000), (0x40, slot.bytes), (0x48, 0x1000)] { wr64(&mut pdes, o, v); }
        for (o, v) in [(0x38, 1), (0x50, 1)] { wr32(&mut pdes, o, v); }
        assert_eq!((translate_reserved_pdes(&slot, &mut pdes), rd64(&pdes, 0x28)), (Err(status::INVALID_ADDRESS), 0x1000));
        wr32(&mut pdes, 0x50, 2);
        assert_eq!((translate_reserved_pdes(&slot, &mut pdes), rd64(&pdes, 0x28), rd64(&pdes, 0x40)), (Ok(()), slot.base + 0x1000, slot.bytes));
        let mut max_pdes = [0u8; COPY_PDES_BYTES];
        wr32(&mut max_pdes, 0x20, 6);
        for i in 0..6 { wr64(&mut max_pdes, 0x28 + i * 24, 0x1000); wr64(&mut max_pdes, 0x28 + i * 24 + 8, 0x1000); wr32(&mut max_pdes, 0x28 + i * 24 + 16, 1); }
        assert_eq!((translate_reserved_pdes(&slot, &mut max_pdes), rd64(&max_pdes, 0x28 + 5 * 24), rd32(&max_pdes, 0x20)), (Ok(()), slot.base + 0x1000, 6));
    }

    #[test]
    fn ce_engine_type_mask_and_caps_encode() {
        assert!((0..10).all(|i| ce_engine_type(i) == 0x09 + i) && (10..20).all(|i| ce_engine_type(i) == 0x34 + i - 10));
        let mut mask = [(1 << 1) | (1 << 0x09) | (1 << 0x0d) | (1 << 0x34) | (1 << 0x3d), 0xdead_beef_cafe_babe, 0, 0];
        mask_stubbed_ces(&mut mask, (1 << 4) | (1 << 10) | (1 << 19) | (1 << 20) | (1 << 31));
        assert_eq!((mask[0], mask[1]), ((1 << 1) | (1 << 0x09), 0xdead_beef_cafe_babe));

        let mut reply = [0u8; 0x88];
        wr32(&mut reply, 0, 0x0403_0201); wr32(&mut reply, 0x7c, 0x0807_0605);
        reply[8..10].copy_from_slice(&[0xaa, 0xbb]); reply[20..22].copy_from_slice(&[0x10, 0x20]);
        wr64(&mut reply, 0x80, (1 << 0) | (1 << 4) | (1 << 10) | (1 << 63));
        let mut sd = [0xa5u8; 0xbf95];
        encode_vf_ce_caps(&reply, 1 << 4, &mut sd);
        assert_eq!((rd32(&sd, 0xbf10), rd32(&sd, 0xbf8c), rd32(&sd, 0xbf90), sd[0xbf94]), (0x0403_0201, 0x0807_0605, (1 << 0) | (1 << 10), 0xa5));
        assert_eq!((&sd[0xaf30..0xaf38], &sd[0xaf38..0xaf40], &sd[0xaf50..0xaf58], &sd[0xaf80..0xaf88]), (&[9, 0, 0, 0, 1, 2, 0, 0][..], &[0; 8][..], &[0; 8][..], &[0x34, 0, 0, 0, 0x10, 0x20, 0, 0][..]));
        let mut guard = [0x5au8; 0xbf94];
        encode_vf_ce_caps(&reply[..0x87], 0, &mut guard);
        encode_vf_ce_caps(&reply, 0, &mut guard[..0xbf93]);
        assert!(guard.iter().all(|&b| b == 0x5a));
    }

    #[test]
    fn floorsweeping_gpcs_and_encode_relocate_and_guard() {
        assert_eq!((floorsweeping_gpcs(376), floorsweeping_gpcs(1424), floorsweeping_gpcs(1356)), (Some(12), Some(64), None));
        let mut r580 = [0u8; 376];
        for (i, w) in r580.chunks_exact_mut(4).enumerate() { w.copy_from_slice(&(i as u32 + 1).to_le_bytes()); }
        let mut guest = [0xffu8; FLOORSWEEPING_GUEST_STRIDE];
        encode_floorsweeping(&r580, 12, &mut guest);
        let w = |off| rd32(&guest, off);
        assert_eq!([w(0), w(4), w(48), w(52), w(260), w(516), w(520), w(776), w(900), w(904), w(1160), w(1204), w(1412)], [1, 2, 13, 0, 14, 26, 27, 39, 70, 71, 83, 94, 0]);
        let sdk = [7u8; 1424];
        let mut wide = [0xa5u8; 1424];
        encode_floorsweeping(&sdk, 64, &mut wide);
        assert_eq!((&wide[..FLOORSWEEPING_GUEST_STRIDE], &wide[FLOORSWEEPING_GUEST_STRIDE..]), (&sdk[..FLOORSWEEPING_GUEST_STRIDE], &[0xa5u8; 8][..]));
        for (src, gpcs) in [(&r580[..372], 12), (&r580[..], 0), (&sdk[..], 65)] {
            let mut dst = [0xeeu8; 1424];
            encode_floorsweeping(src, gpcs, &mut dst);
            assert!(dst[..FLOORSWEEPING_GUEST_STRIDE].iter().all(|&b| b == 0) && dst[FLOORSWEEPING_GUEST_STRIDE..].iter().all(|&b| b == 0xee));
        }
        let mut short = [0xeeu8; 64];
        encode_floorsweeping(&r580, 12, &mut short);
        assert!(short.iter().all(|&b| b == 0xee));
    }

    #[test]
    fn query_static_layout_converts_pads_and_guards() {
        let ask = |fw, layout, out: &mut [u8]| query_static_layout(fw, layout, out, |r| {
            for (i, b) in r.iter_mut().enumerate() { *b = (i as u8).wrapping_add(1); }
            NvStatus::OK
        });
        let mut ppc = [0x55u8; 0x800];
        assert_eq!(ask(Some(0x200), StaticLayout::PerEngine, &mut ppc), NvStatus::OK);
        for (e, blk) in ppc.chunks_exact(0x100).enumerate() {
            assert!(blk[..0x40].iter().enumerate().all(|(i, &b)| b == ((e * 0x40 + i) as u8).wrapping_add(1)) && blk[0x40..].iter().all(|&b| b == 0));
        }
        let mut small = [0x55u8; 16];
        assert_eq!((ask(Some(8), StaticLayout::Prefix, &mut small), small[0], small[7], &small[8..]), (NvStatus::OK, 1, 8, &[0u8; 8][..]));
        let mut same = [0x55u8; 0x60];
        assert_eq!((ask(Some(0x60), StaticLayout::Same, &mut same), same[0x5f]), (NvStatus::OK, 0x60));
        for (fw, layout, len) in [
            (None, StaticLayout::Same, 0x60), (Some(0x40), StaticLayout::Same, 0x60),
            (Some(0x80), StaticLayout::Prefix, 0x60), (Some(0x14), StaticLayout::PerEngine, 0x40),
            (Some(0x10), StaticLayout::PerEngine, 0x44), (Some(20), StaticLayout::PerEngine, 20),
            (Some(0), StaticLayout::Prefix, 0x60),
            (Some(0), StaticLayout::PerEngine, 0x60), (Some(0), StaticLayout::Same, 0),
        ] {
            assert_eq!(query_static_layout(fw, layout, &mut same[..len], |_| panic!("called")), NvStatus::NOT_SUPPORTED);
        }
        let mut untouched = [0x33u8; 0x40];
        assert_eq!(query_static_layout(Some(0x20), StaticLayout::Prefix, &mut untouched, |_| status::INVALID_ARGUMENT), status::INVALID_ARGUMENT);
        assert!(untouched.iter().all(|&b| b == 0x33));
    }

    #[test]
    fn populate_vf_direct_gr_static_expands_filters_and_guards() {
        let sizes = |cmd: u32| match cmd {
            0x2080_0a2e => Some(0x60), 0x2080_0a30 => Some(0x200), 0x2080_0a32 => Some(0x680),
            0x2080_0a34 => Some(0x48), 0x2080_0b03 | 0x2080_0b05 => Some(0x3fe0), 0x2080_0a2c => Some(0x140),
            0x2080_0a3d => Some(0x20), 0x2080_0a3f => Some(0x100), 0x2080_0a48 => Some(0x8), _ => None,
        };
        let (mut gr, mut info) = (vec![0x55u8; 0x20d74], vec![0u8; 0xe80]);
        assert_eq!(populate_vf_direct_gr_static(&mut gr, &mut info, sizes, |cmd, out| {
            if cmd == STATIC_KGR_GET_INFO { out[464..928].fill(0x42); } else { out.fill(0x77); }
            NvStatus::OK
        }), Ok(()));
        assert_eq!((&gr[504..968], &gr[968..1008], gr[0x15040], gr[0x15080], gr[0x20d70]), (&[0x42; 464][..], &[0; 40][..], 0x77, 0, 0x55));
        for (cmd, off, len) in [
            (STATIC_KGR_GET_INFO, 0, GR_INFO_GUEST_BYTES), (0x2080_0a2e, 0x14fe0, 0x60), (0x2080_0a30, 0x15040, 0x800),
            (0x2080_0a34, 0x15ec0, 0x48), (0x2080_0b03, 0x15f08, 0x3fe0), (0x2080_0a2c, 0x1cb28, 0x140),
            (0x2080_0a3f, 0x1cc88, 0x100), (0x2080_0b05, 0x1cd90, 0x3fe0),
        ] {
            gr.fill(0x55);
            assert_eq!(populate_vf_direct_gr_static(&mut gr, &mut info, sizes, |c, out| { out.fill(0x77); if c == cmd { status::INVALID_STATE } else { NvStatus::OK } }), Ok(()));
            assert!(gr[off..off + len].iter().all(|&b| b == 0) && gr[0x1cc68] == 0x77 && gr[0x20d70] == 0x55);
        }
        for cmd in [0x2080_0a32, 0x2080_0a3d, 0x2080_0a48] {
            assert_eq!(populate_vf_direct_gr_static(&mut gr, &mut info, sizes, |c, _| if c == cmd { status::INVALID_STATE } else { NvStatus::OK }), Err(status::INVALID_STATE));
        }
        for bad in [None, Some(0x40)] {
            assert_eq!(populate_vf_direct_gr_static(&mut gr, &mut info, |c| if c == 0x2080_0a2e { bad } else { sizes(c) }, |c, _| { assert_ne!(c, 0x2080_0a2e); NvStatus::OK }), Err(NvStatus::NOT_SUPPORTED));
        }
        let mut big = vec![0u8; GR_INFO_GUEST_BYTES + 8];
        for (gl, il) in [(0x20d6f, 0xe80), (0x20d70, 0), (0x20d70, GR_INFO_GUEST_BYTES + 8), (0x20d70, 0xe81)] {
            assert_eq!(populate_vf_direct_gr_static(&mut gr[..gl], &mut big[..il], sizes, |_, _| panic!("called")), Err(NvStatus::NOT_SUPPORTED));
        }
    }

    #[test]
    fn encode_vf_sm_order_copies_expands_and_guards() {
        let (mut r580, mut out) = (vec![0u8; GR_ENGINES * SM_ORDER_580_STRIDE], vec![0xa5u8; SM_ORDER_GUEST_BYTES + 4]);
        for e in 0..GR_ENGINES {
            let s = e * SM_ORDER_580_STRIDE;
            for (i, b) in r580[s..s + SM_ORDER_580_ENTRY_BYTES].iter_mut().enumerate() { *b = (e + i + 1) as u8; }
            wr32(&mut r580, s + SM_ORDER_580_STRIDE - 4, 0x10001 + e as u32);
        }
        encode_vf_sm_order(&r580, &mut out);
        for e in 0..GR_ENGINES {
            let (s, d) = (e * SM_ORDER_580_STRIDE, e * SM_ORDER_GUEST_STRIDE);
            assert_eq!((&out[d..d + 10], &out[d + 10..d + 12], &out[d + 12..d + 20]), (&r580[s..s + 10], &[0, 0][..], &r580[s + 10..s + 18]));
            assert!(out[d + SM_ORDER_580_ENTRIES * SM_ORDER_GUEST_ENTRY_BYTES..d + SM_ORDER_GUEST_STRIDE - 4].iter().all(|&b| b == 0));
            assert_eq!(rd32(&out, d + SM_ORDER_GUEST_STRIDE - 4), 0x10001 + e as u32);
        }
        let r620 = vec![0x3cu8; SM_ORDER_GUEST_BYTES];
        assert_eq!(&out[SM_ORDER_GUEST_BYTES..], &[0xa5; 4]);
        encode_vf_sm_order(&r620, &mut out);
        assert!(out[..SM_ORDER_GUEST_BYTES].iter().all(|&b| b == 0x3c) && &out[SM_ORDER_GUEST_BYTES..] == &[0xa5; 4]);
        encode_vf_sm_order(&r580[..r580.len() - 1], &mut out);
        assert!(out[..SM_ORDER_GUEST_BYTES].iter().all(|&b| b == 0) && &out[SM_ORDER_GUEST_BYTES..] == &[0xa5; 4]);
        let mut short = vec![0x5au8; SM_ORDER_GUEST_BYTES - 1];
        encode_vf_sm_order(&r620, &mut short);
        assert!(short.iter().all(|&b| b == 0x5a));
    }

    #[test]
    fn copy_vf_fifo_device_info_expands_dedups_and_guards() {
        let (mut sd, mut p, mut mask, mut page) = (vec![0xa5u8; 0x1de0 + 8 * 3468 + 4], vec![0u8; 12 + 32 * 100], [0u64; 4], 0usize);
        let res = copy_vf_fifo_device_info(&mut sd, &mut p, 100, &mut mask, |buf| {
            page += 1; buf[8] = u8::from(page == 1);
            if page == 1 {
                wr32(buf, 4, 3);
                for w in 0..25 { wr32(buf, 12 + w * 4, 0x100 + w as u32); }
                // RM 0x1d (NVDEC0) -> NV2080 0x13 (duplicated), RM 0x13 (COPY10) -> NV2080 0x34.
                wr32(buf, 12 + 8, 0x1d); wr32(buf, 12 + 32, 0x55);
                wr32(buf, 12 + 100 + 8, 0x1d); wr32(buf, 12 + 100 + 32, 0x66);
                wr32(buf, 12 + 200 + 8, 0x13); wr32(buf, 12 + 200 + 32, 0x77);
            } else {
                wr32(buf, 4, 2);
                wr32(buf, 12 + 8, 0); wr32(buf, 12 + 32, 0x99);
                wr32(buf, 12 + 100 + 8, 300); wr32(buf, 12 + 100 + 32, 0x88);
            }
            NvStatus::OK
        });
        assert_eq!((res, mask[0], rd32(&sd, 0x1584), rd32(&sd, 0x1588), rd32(&sd, 0x158c), rd32(&sd, 0x1590)), (Ok(2), (1 << 0x13) | (1 << 0x34), 0x13, 0x55, 0x34, 0x77));
        assert!(sd[0x1594..0x1584 + 256 * 8].iter().all(|&b| b == 0) && sd[0x1de0 + 2 * 3468..0x1de0 + 8 * 3468].iter().all(|&b| b == 0));
        assert_eq!((&sd[0x1d84..0x1de0], &sd[0x1de0 + 8 * 3468..]), (&[0xa5; 0x5c][..], &[0xa5; 4][..]));
        let (e0, e2, p2e1) = (0x1de0 + 4, 0x1de0 + 4 + 2 * 108, 0x1de0 + 3468 + 4 + 108);
        assert_eq!((rd32(&sd, e0), rd32(&sd, e0 + 8), rd32(&sd, e2 + 8), rd32(&sd, p2e1 + 8), rd32(&sd, e0 + 60), rd32(&sd, e0 + 64), rd32(&sd, e0 + 68), rd32(&sd, e0 + 72), rd32(&sd, e0 + 104)), (0x100, 0x13, 0x34, 0, 0x10f, 0, 0, 0x110, 0x118));
        assert_eq!((rd32(&sd, 0x1de0 + 0xd84), sd[0x1de0 + 0xd88], rd32(&sd, 0x1de0 + 3468), rd32(&sd, 0x1de0 + 3468 + 0xd84)), (3, 1, 32, 2));
        assert_eq!(copy_vf_fifo_device_info(&mut sd, &mut p, 100, &mut mask, |_| status::TIMEOUT), Err(status::TIMEOUT));
        assert_eq!(copy_vf_fifo_device_info(&mut sd, &mut p, 100, &mut mask, |b| { b[8] = 1; NvStatus::OK }), Err(status::INVALID_STATE));
        assert_eq!(copy_vf_fifo_device_info(&mut sd, &mut p, 100, &mut mask, |b| { wr32(b, 4, 1); b[8] = 1; NvStatus::OK }), Err(status::INVALID_STATE));
        for (sl, pl, st) in [(0x1de0 + 8 * 3468, 12 + 32 * 100, 71), (0x1de0 + 8 * 3468, 12 + 32 * 100, 109), (0x1de0 + 8 * 3468, 12 + 32 * 100 - 1, 100), (0x1de0 + 8 * 3468 - 1, 12 + 32 * 100, 100)] {
            assert_eq!(copy_vf_fifo_device_info(&mut sd[..sl], &mut p[..pl], st, &mut mask, |_| panic!("called")), Err(status::INVALID_PARAM_STRUCT));
        }
    }

    #[test]
    fn encode_vf_intr_tables_maps_synthesizes_resolves_and_guards() {
        let put_e = |t: &mut [u8], i: usize, eng: u16, mask: u32, vs: u32, vn: u32| {
            let o = 4 + i * 16;
            t[o..o + 2].copy_from_slice(&eng.to_le_bytes());
            wr32(t, o + 4, mask); wr32(t, o + 8, vs); wr32(t, o + 12, vn);
        };
        let (mut sd, mut t) = (vec![0xa5u8; 0x1268c], vec![0u8; 0x850]);
        t[0x808..0x848].fill(0x66);
        wr32(&mut t, 0x848, 300);
        wr32(&mut t, 0, 5);
        put_e(&mut t, 0, 61, 0x11, 20, 99);
        put_e(&mut t, 1, 63, 0x22, 300, 40);
        put_e(&mut t, 2, 167, 0x33, 300, 400);
        put_e(&mut t, 3, 999, 0x44, 10, 55);
        put_e(&mut t, 4, 1, 0x55, 70, 500);
        for (k, tag) in [999u32, 1, 777].into_iter().enumerate() { wr32(&mut sd, 0x1588 + k * 8, tag); }
        assert_eq!(encode_vf_intr_tables(&t[..0x840], &mut sd, 3), Some((5, 5, 70, 255, 55)));
        assert_eq!((rd32(&sd, 0xbca0), rd32(&sd, 0xbca0 + 0x204)), (5, 255));
        assert_eq!([rd32(&sd, 0xbca4), rd32(&sd, 0xbca8), rd32(&sd, 0xbcac), rd32(&sd, 0xbcb0)], [1, 0x11, 20, 20]);
        assert_eq!([rd32(&sd, 0xbcb4), rd32(&sd, 0xbcbc), rd32(&sd, 0xbcc4), rd32(&sd, 0xbccc)], [2, 40, 16, u32::MAX]);
        assert_eq!([rd32(&sd, 0xbce4), rd32(&sd, 0xbce8), rd32(&sd, 0xbcec), rd32(&sd, 0xbcf0)], [8, u32::MAX, 129, 129]);
        assert!(sd[0xbcf4..0xbca0 + 0x204].iter().all(|&b| b == 0));
        assert_eq!((rd32(&sd, 0x1588), rd32(&sd, 0x1590), rd32(&sd, 0x1598)), (55, u32::MAX, u32::MAX));
        assert_eq!((&sd[0x12648..0x12680], &sd[0x12680..0x12688], &sd[0x12688..]), (&[0x66; 56][..], &[0; 8][..], &[0xa5; 4][..]));
        assert_eq!((sd[0x159c], sd[0xbc9f], sd[0xbca0 + 0x208], sd[0x12647]), (0xa5, 0xa5, 0xa5, 0xa5));

        wr32(&mut t, 0, 2);
        put_e(&mut t, 0, 73, 0x77, 32, 42);
        put_e(&mut t, 1, 59, 0x88, 12, 13);
        wr32(&mut sd, 0x1588, 73);
        assert_eq!(encode_vf_intr_tables(&t, &mut sd, 1), Some((2, 2, 32, 255, 42)));
        assert_eq!((rd32(&sd, 0xbca0), rd32(&sd, 0xbca4), rd32(&sd, 0xbca8), rd32(&sd, 0xbcac), rd32(&sd, 0x1588)), (2, 8, 0x77, 32, 42));
        assert!(sd[0xbcc4..0xbca0 + 0x204].iter().all(|&b| b == 0) && &sd[0x12648..0x12688] == &[0x66; 64]);
        wr32(&mut t, 0x848, 37);
        wr32(&mut t, 0, 33);
        for i in 0..33 { put_e(&mut t, i, 60, i as u32, 10, 11); }
        assert_eq!(encode_vf_intr_tables(&t, &mut sd, 0), Some((32, 33, 10, 37, 0)));
        assert_eq!((rd32(&sd, 0xbca0), rd32(&sd, 0xbca0 + 0x204), rd32(&sd, 0xbca4 + 31 * 16)), (32, 37, 6));
        assert_eq!(encode_vf_intr_tables(&t[..0x83f], &mut sd, 0), None);
        assert_eq!(encode_vf_intr_tables(&t, &mut sd[..0x12687], 0), None);
        assert_eq!(encode_vf_intr_tables(&t, &mut sd, 257), None);
    }

    #[test]
    fn check_pdb_entry_and_patch_vf_pdb_entries_rewrite_and_replay() {
        assert_eq!((check_pdb_entry(Ok(u64::from(u32::MAX))), check_pdb_entry(Ok(u64::from(u32::MAX) << 32)), check_pdb_entry(Err(-19)), check_pdb_entry(Ok(0x1000))), (Err(EIO), Err(EIO), Err(-19), Ok(0x1000)));
        let (base, bytes) = (0x2_4000_0000u64, 0x0400_0000u64);
        let inst = VfChannelBacking { gpa: 0x2000, spa: base + 0x2000, bytes: 0x1000 };
        let (mut flush, mut pend, mut writes) = (false, PendingPdbWrite::NONE, Vec::new());
        assert_eq!(patch_vf_pdb_entries(base, bytes, inst, &mut flush, &mut pend, |a| {
            Ok(match a - inst.spa {
                0x200 => (base + 0x4000) | 0x4,
                0x2a0 => (base + 0x8000) | 0x8,
                0x2b0 => (base + 0x9000) | 0x2,
                0x2c0 => (base - 0x1000) | 0x4,
                0x2d0 => (base + bytes) | 0x4,
                _ => 0x0002_0002,
            })
        }, |a, v| { writes.push((a - inst.spa, v)); Ok(()) }), Ok(()));
        assert_eq!((flush, pend.active, writes), (true, false, vec![(0x200, 0x4004), (0x2a0, 0x8008)]));

        let (mut flush, mut pend) = (false, PendingPdbWrite::NONE);
        assert_eq!(patch_vf_pdb_entries(base, bytes, inst, &mut flush, &mut pend, |a| Ok(if a == inst.spa + 0x200 { u64::from(u32::MAX) } else { 0 }), |_, _| panic!("write")), Err(EIO));
        assert!(!flush && !pend.active);

        let short = VfChannelBacking { bytes: 0x2a0, ..inst };
        assert_eq!(patch_vf_pdb_entries(u64::MAX - 0x1000, 0x4000, short, &mut flush, &mut pend, |_| Ok(0x0002_0000), |_, _| panic!("write")), Ok(()));
        assert!(!flush && !pend.active);

        let (pdb_addr, mem) = (inst.spa + 0x200, core::cell::Cell::new((base + 0x1000) | 0x4));
        assert_eq!(patch_vf_pdb_entries(base, bytes, inst, &mut flush, &mut pend, |a| Ok(if a == pdb_addr { mem.get() } else { 0x0002_0002 }), |a, v| {
            mem.set((mem.get() & 0xffff_ffff_0000_0000) | u64::from(v as u32));
            assert_eq!((a, v), (pdb_addr, 0x1004));
            Err(EIO)
        }), Err(EIO));
        assert_eq!((flush, &pend, mem.get()), (true, &PendingPdbWrite { addr: pdb_addr, value: 0x1004, active: true }, 0x2_0000_1004));
        assert_eq!(patch_vf_pdb_entries(base, bytes, inst, &mut flush, &mut pend, |a| Ok(if a == pdb_addr { mem.get() } else { 0x0002_0002 }), |a, v| {
            assert_eq!((a, v), (pdb_addr, 0x1004));
            mem.set(v);
            Ok(())
        }), Ok(()));
        assert_eq!((pend.active, mem.get()), (false, 0x1004));
    }

    #[test]
    fn userd_follow_and_chram_hold_enable_lifecycle() {
        use core::cell::Cell;
        #[derive(Default)]
        struct Ram { state: Cell<u32>, writes: Cell<u32>, fail_r: Cell<bool>, fail_w: Cell<bool>, ignore_w: Cell<bool> }
        impl ChannelRam for Ram {
            fn read(&self, reg: u32) -> Result<u32, i32> {
                assert_eq!(reg, 0x4000 + 5 * 4);
                if self.fail_r.get() { Err(EIO) } else { Ok(self.state.get()) }
            }
            fn write(&self, reg: u32, val: u32) -> Result<(), i32> {
                assert_eq!(reg, 0x4000 + 5 * 4);
                assert!(val == CHRAM_UPDATE_ENABLE_CHANNEL || val == CHRAM_UPDATE_DISABLE_CHANNEL);
                self.writes.set(self.writes.get() + 1);
                if !self.ignore_w.get() { self.state.set(if val == CHRAM_UPDATE_ENABLE_CHANNEL { CHRAM_ENABLE } else { 0 }); }
                if self.fail_w.get() { Err(EIO) } else { Ok(()) }
            }
        }
        let mut vf = empty_session();
        vf.runlists[2].chram = 0x4000;
        let (i, j) = (VfChannels::partition(G1).start, VfChannels::partition(G2).start);
        let u1 = VfChannelBacking { gpa: 0x200, spa: 0x1000_0200, bytes: VF_CHANNEL_USERD_BYTES };
        let u2 = VfChannelBacking { gpa: 0x400, spa: 0x1000_0400, bytes: VF_CHANNEL_USERD_BYTES };
        vf.channels[i] = VfChannel { gfid: G1, client: 1, handle: 3, runlist: 2, chid: 5, userd: u1, ..VfChannel::EMPTY };
        vf.channels[j] = VfChannel { gfid: G2, client: 2, handle: 4, runlist: 3, chid: 1, userd_hold: UserdHold::Unconfirmed { written: false }, ..VfChannel::EMPTY };
        assert_eq!((vf.channel_index(G1, 0, 0), vf.channel(G1, 1, 3).map(|c| c.chid)), (None, Some(5)));

        let ram = Ram { state: Cell::new(CHRAM_ENABLE), ..Ram::default() };
        let same = vf.follow_userd(&ram, G1, 1, 3, Some(u1)).unwrap();
        assert_eq!((same.userd_hold, same.userd_update, ram.writes.get()), (UserdHold::Open, UserdUpdate::Followed, 0));
        let moved = vf.follow_userd(&ram, G1, 1, 3, Some(u2)).unwrap();
        assert_eq!((moved.userd, moved.userd_hold, ram.state.get(), ram.writes.get()), (u2, UserdHold::Disabled, 0, 1));
        vf.disable_unfollowed_channel(&ram, G1, 1, 3);
        assert_eq!(ram.writes.get(), 1);

        ram.fail_w.set(true); ram.ignore_w.set(true);
        assert_eq!((vf.enable_followed_channel(&ram, G1, 1, 3), vf.channels[i].userd_hold), (Err(EIO), UserdHold::Unconfirmed { written: true }));
        ram.fail_w.set(false);
        assert_eq!(vf.enable_followed_channel(&ram, G1, 1, 3), Err(EIO));
        ram.state.set(u32::MAX);
        assert_eq!(vf.enable_followed_channel(&ram, G1, 1, 3), Err(EIO));
        vf.runlists[2].chram = 0;
        assert_eq!(vf.enable_followed_channel(&ram, G1, 1, 3), Err(EIO));
        // Enable write succeeds on hardware, readback fails -> hold is Unconfirmed so a later
        // USERD move (or confirm_runlist_holds) still disables hardware instead of trusting Disabled.
        vf.runlists[2].chram = 0x4000; ram.ignore_w.set(false); ram.fail_r.set(true);
        vf.channels[i].userd_hold = UserdHold::Disabled;
        assert_eq!((vf.enable_followed_channel(&ram, G1, 1, 3), ram.state.get(), vf.channels[i].userd_hold), (Err(EIO), CHRAM_ENABLE, UserdHold::Unconfirmed { written: true }));
        ram.fail_r.set(false);
        let red = vf.follow_userd(&ram, G1, 1, 3, Some(u1)).unwrap();
        assert_eq!((red.userd_hold, ram.state.get()), (UserdHold::Disabled, 0));
        assert_eq!((vf.enable_followed_channel(&ram, G1, 1, 3), vf.channels[i].userd_hold, ram.state.get()), (Ok(()), UserdHold::Open, CHRAM_ENABLE));

        ram.fail_r.set(true);
        let lost = vf.follow_userd(&ram, G1, 1, 3, None).unwrap();
        assert!((lost.userd_lost, lost.userd_hold) == (true, UserdHold::Unconfirmed { written: false }) && !confirm_runlist_holds(&mut vf, &ram, 2));
        ram.fail_r.set(false); ram.state.set(u32::MAX);
        assert!(!confirm_runlist_holds(&mut vf, &ram, 2));
        ram.state.set(CHRAM_ENABLE); ram.ignore_w.set(true);
        assert!(!confirm_runlist_holds(&mut vf, &ram, 2) && vf.channels[i].userd_hold == UserdHold::Unconfirmed { written: true });
        ram.ignore_w.set(false); ram.fail_w.set(true);
        assert!(!confirm_runlist_holds(&mut vf, &ram, 2));
        ram.fail_w.set(false);
        assert!(confirm_runlist_holds(&mut vf, &ram, 2));
        assert_eq!((vf.channels[i].userd_hold, vf.channels[j].userd_hold), (UserdHold::Disabled, UserdHold::Unconfirmed { written: false }));
        // Lost USERD must stay fenced until teardown: enable_followed_channel rejects without writing.
        let w_before = ram.writes.get();
        assert_eq!((vf.enable_followed_channel(&ram, G1, 1, 3), vf.channels[i].userd_lost, vf.channels[i].userd_hold, ram.state.get(), ram.writes.get()), (Err(EIO), true, UserdHold::Disabled, 0, w_before));
        vf.channels[i].userd_lost = false;

        vf.channels[i] = VfChannel { runlist: 99, userd_hold: UserdHold::Disabled, ..vf.channels[i] };
        assert_eq!(vf.enable_followed_channel(&ram, G1, 1, 3), Err(EIO));
        vf.channels[i] = VfChannel { runlist: 2, chid: 5, userd_hold: UserdHold::Open, ..vf.channels[i] };
        vf.runlists[2].chram = 0;
        vf.disable_unfollowed_channel(&ram, G1, 1, 3);
        assert!(vf.channels[i].userd_hold == UserdHold::Unconfirmed { written: false } && !confirm_runlist_holds(&mut vf, &ram, 2));
        vf.runlists[2].chram = 0x4000;
        vf.channels[i] = VfChannel { runlist: 2, chid: u32::MAX, userd_hold: UserdHold::Open, ..vf.channels[i] };
        vf.disable_unfollowed_channel(&ram, G1, 1, 3);
        assert_eq!(vf.channels[i].userd_hold, UserdHold::Unconfirmed { written: false });
        vf.channels[i].userd_hold = UserdHold::Disabled;
        assert_eq!(vf.enable_followed_channel(&ram, G1, 1, 3), Err(EIO));
    }

    #[test]
    fn runlist_submit_and_word_checks_reject_all_ones_and_overflow() {
        struct RlRam { lo: Result<u32, i32>, hi: Result<u32, i32>, sub: Result<u32, i32> }
        impl ChannelRam for RlRam {
            fn read(&self, reg: u32) -> Result<u32, i32> {
                match reg { 0x1080 => self.lo, 0x1084 => self.hi, 0x1088 => self.sub, _ => Err(EIO) }
            }
            fn write(&self, _: u32, _: u32) -> Result<(), i32> { Ok(()) }
        }
        let ok = |lo, hi, sub| RlRam { lo: Ok(lo), hi: Ok(hi), sub: Ok(sub) };
        assert_eq!((read_runlist_submit(&ok(0, 0, 0), 0x1000), read_runlist_submit(&ok(0x10_0001, 1, 4), 0x1000)), (Ok((0, 0, 0)), Ok((0x10_0001, 1, 4))));
        for bad in [ok(u32::MAX, 0, 0), ok(0, u32::MAX, 0), ok(0, 0, u32::MAX), RlRam { lo: Err(-19), hi: Ok(0), sub: Ok(0) }] {
            assert_eq!(read_runlist_submit(&bad, 0x1000), Err(EIO));
        }
        assert_eq!(read_runlist_submit(&ok(0, 0, 0), u32::MAX - 0x80), Err(EIO));
        assert_eq!((check_runlist_word(Ok(0x1234)), check_runlist_word(Ok(u32::MAX)), check_runlist_word(Err(-5))), (Ok(0x1234), Err(EIO), Err(-5)));
    }

    #[test]
    fn pf_lookup_firmware_abi_ctrl_and_intr_table_guards() {
        use nv_rs_core::gpu::ga10x_gsp as fw;
        use nv_rs_core::rmapi::abi::Abi;
        assert!(firmware_param_size(Abi::R580, 0x2080_170e).is_some());
        assert!(firmware_param_size(Abi::R580, 0x2080_170f).is_some());
        assert!(firmware_param_size(Abi::Gmc, 0x2080_170e).is_some());
        assert!(firmware_param_size(Abi::Gmc, 0x2080_170f).is_some());
        assert_eq!(firmware_param_size(Abi::R580, 0xffff_ffff), None);
        assert_eq!(firmware_param_size(Abi::Gmc, 0xffff_ffff), None);

        const GPU_ID: u32 = 0x5646_1280;
        assert!(!has_vf_session_for(GPU_ID));
        log_vgpu_gsp_trace(GPU_ID, 1, 2, 3);
        assert_eq!(bar0(core::ptr::null_mut()).read32(0), Err(NvStatus(0x40)));

        let mut refused = vec![0u8; nv_rs_core::gpu::gsp_rpc::RM_CONTROL_HEADER_BYTES];
        wr32(&mut refused, 12, NvStatus::NOT_SUPPORTED.0);
        let replies = [(fw::function::GSP_RM_CONTROL, refused.as_slice()); 4];
        crate::ga10x_gsp::with_test_rm_replies(&replies, |gsp| {
            ga10x::with_test_control_gpu(GPU_ID, gsp, || {
                assert!(!has_vf_session_for(GPU_ID));
                let gpu = ga10x::get(GPU_ID).unwrap();
                gpu.test_set_ga102();
                assert!(has_vf_session_for(GPU_ID));
                assert_eq!(firmware_abi(gpu), Abi::R580);
                log_vgpu_gsp_trace(GPU_ID, 2, 3, 4);
                publish_video_last(gpu, 0x1234_0000);
                assert_eq!(gpu.mem.client_last, 0x1234_0000);

                let mut out = [0xaa; 16];
                assert_eq!(query_pf_ctrl_into(gpu, 1, 2, 0x2080_170e, &mut out), NvStatus::NOT_SUPPORTED);
                assert_eq!(out, [0; 16]);

                let mut short = vec![0x55u8; 0x12687];
                populate_vgpu_intr_tables_from_kernel(gpu, 1, 2, &mut short, 1);
                assert!(short.iter().all(|&b| b == 0x55));

                let mut sd = vec![0x77u8; 0x12688];
                populate_vgpu_intr_tables_from_kernel(gpu, 1, 2, &mut sd, 257);
                assert!(sd.iter().all(|&b| b == 0x77));

                populate_vgpu_intr_tables_from_kernel(gpu, 1, 2, &mut sd, 2);
                assert!(sd[0xbca0..0xbca0 + 0x208].iter().all(|&b| b == 0));
                assert!(sd[0x12648..0x12688].iter().all(|&b| b == 0));
                assert_eq!((rd32(&sd, 0x1588), rd32(&sd, 0x1590)), (u32::MAX, u32::MAX));
            });
        });
    }

    #[test]
    fn write_vgpu_static_data_fields_populates_all_sections_and_guards() {
        assert_eq!((VGPU_STATIC_DATA_BYTES, VGPU_GR_STATIC_INFO_BYTES), (0x12ebc, 0x20d70));
        let mut profile = [0u8; 64];
        profile[..8].copy_from_slice(b"A100-40C");
        let uuid = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        let caps = [0x5au8; 23];
        let base = VgpuStaticDataFields {
            vram_bytes: 0x4_0000_0000,
            profile_name: &profile,
            fb_bus_width: 384,
            fbp_mask: 0x3f,
            l2_cache_bytes: 6 * 1024 * 1024,
            uuid: Some(uuid),
            method_buffer_raw: 0x1001,
            fifo_caps: Some(caps),
            eng_mask: [0x11, 0x22, 0x33, 0x44],
            vmmu_segment_bytes: 0x2000_0000,
        };

        let mut short = vec![0xa5u8; VGPU_STATIC_DATA_BYTES - 1];
        assert!(!write_vgpu_static_data_fields(&mut short, &base));
        assert!(short.iter().all(|&b| b == 0xa5));

        let mut sd = vec![0xa5u8; VGPU_STATIC_DATA_BYTES];
        assert!(write_vgpu_static_data_fields(&mut sd, &base));
        assert_eq!((rd32(&sd, 0x1008), rd32(&sd, 0x100c), rd32(&sd, 0x1010)), (0, 0, 16));
        assert_eq!(&sd[0x1014..0x1024], &uuid);
        assert_eq!(
            (rd32(&sd, 0x1148), rd64(&sd, 0x1150), rd64(&sd, 0x1158), rd64(&sd, 0x1160), rd32(&sd, 0x1168)),
            (1, 0, base.vram_bytes - 1, 0, 0)
        );
        assert_eq!(&sd[0x1148 + 36..0x1148 + 39], &[1, 1, 0]);

        let s = 0x1c8usize;
        assert_eq!(
            (rd64(&sd, s), rd64(&sd, s + 0x08), rd32(&sd, s + 0x10), rd64(&sd, s + 0x18), rd32(&sd, s + 0x20)),
            (0, base.vram_bytes, 384, 0x3f, 0x3f)
        );
        assert_eq!(
            (rd64(&sd, s + 0x28), rd32(&sd, s + 0x30), rd32(&sd, s + 0x34), rd32(&sd, s + 0x38)),
            (0x3f, 12, 0, base.l2_cache_bytes)
        );
        assert_eq!((sd[s + 0x3c], sd[s + 0x3d], &sd[s + 0x3e..s + 0x7e], &sd[s + 0xfe..s + 0x13e]), (0, 1, &profile[..], &profile[..]));
        for i in 0..64usize {
            assert_eq!((sd[s + 0x7e + i * 2], sd[s + 0x7e + i * 2 + 1]), (profile[i], 0));
        }
        assert_eq!((sd[s + 0x13e], rd64(&sd, s + 0x140), &sd[s + 0x148..s + 0x14c]), (1, 0x2000_0000, &[0, 1, 0, 1][..]));
        assert_eq!((rd32(&sd, s + 0x158), &sd[s + 0x160..s + 0x177]), (0x2000, &caps[..]));
        assert_eq!([rd64(&sd, s + 0x1f8), rd64(&sd, s + 0x200), rd64(&sd, s + 0x208), rd64(&sd, s + 0x210)], base.eng_mask);
        assert_eq!((rd32(&sd, s + 0x218), rd32(&sd, s + 0x21c), rd32(&sd, s + 0x220)), (1_800_000, 7_500_000, 1_500_000));
        assert_eq!((rd32(&sd, 0x1dc8), rd64(&sd, 0x1dd0), rd32(&sd, 0x1dd8)), (VF_CHANNELS_PER_GFID as u32, 0x2000_0000, 2));
        assert_eq!((rd32(&sd, 0xab40), rd32(&sd, 0xab44), rd32(&sd, 0xab48)), (0, 1024, 4096));
        let last_lat = 0xab40 + 83 * 12;
        assert_eq!((rd32(&sd, last_lat), rd32(&sd, last_lat + 4), rd32(&sd, last_lat + 8)), (83, 1024, 4096));
        let expected_caps = (1 << 1) | (1 << 7) | (1 << 11) | (1 << 12) | (1 << 16) | (1 << 23);
        assert_eq!(
            (rd32(&sd, 0xb440), rd32(&sd, 0xb46c), rd32(&sd, 0xb470), rd32(&sd, 0xb474)),
            (1, expected_caps, 7680 * 4320, 0x3)
        );
        assert_eq!((rd32(&sd, 0x12e88), rd32(&sd, 0x12e94), rd32(&sd, 0x12e98)), (1, 3840, 2160));

        // Edge cases: None uuid/fifo_caps leave bytes untouched, vram_bytes=0 saturates, method_buffer rounding/saturation.
        let mut sd2 = vec![0x77u8; VGPU_STATIC_DATA_BYTES];
        let edge = VgpuStaticDataFields { vram_bytes: 0, uuid: None, method_buffer_raw: 0, fifo_caps: None, ..base };
        assert!(write_vgpu_static_data_fields(&mut sd2, &edge));
        assert_eq!((rd32(&sd2, 0x1010), sd2[0x1014], rd64(&sd2, 0x1158), rd32(&sd2, s + 0x158), sd2[s + 0x160]), (0x7777_7777, 0x77, 0, 0x1000, 0x77));
        let sat = VgpuStaticDataFields { method_buffer_raw: u32::MAX, ..edge };
        assert!(write_vgpu_static_data_fields(&mut sd2, &sat));
        assert_eq!(rd32(&sd2, s + 0x158), 0xffff_f000);
    }

    #[test]
    fn populate_vgpu_static_blobs_guards_buffers_and_unknown_gpu() {
        let profile = [0u8; 64];
        let mut short_sd = vec![0xa5u8; VGPU_STATIC_DATA_BYTES - 1];
        let mut gr = vec![0x5au8; VGPU_GR_STATIC_INFO_BYTES];
        assert!(!populate_vgpu_static_blobs(0, 0, &profile, 0, 0, 0, &mut short_sd, &mut gr));
        assert!(short_sd.iter().all(|&b| b == 0xa5) && gr.iter().all(|&b| b == 0x5a));

        let mut sd = vec![0xa5u8; VGPU_STATIC_DATA_BYTES];
        let mut short_gr = vec![0x5au8; VGPU_GR_STATIC_INFO_BYTES - 1];
        assert!(!populate_vgpu_static_blobs(0, 0, &profile, 0, 0, 0, &mut sd, &mut short_gr));
        assert!(sd.iter().all(|&b| b == 0xa5) && short_gr.iter().all(|&b| b == 0x5a));

        // Unknown GPU ID returns false without mutating buffers.
        assert!(!populate_vgpu_static_blobs(0xdead_beef, 0, &profile, 0, 0, 0, &mut sd, &mut gr));
        assert!(sd.iter().all(|&b| b == 0xa5) && gr.iter().all(|&b| b == 0x5a));
    }

    #[test]
    fn vf_reservation_helpers_matches_and_confirm_pf_vfs_reset() {
        static SCRUB: VfReservation = VfReservation::scrubbing_for_test();
        static OWNED: VfReservation = VfReservation::owned_for_test();
        static FRESH: VfReservation = VfReservation::owned_for_test();
        let mut vf = empty_session();

        assert_ne!(VfProvision::Ready, VfProvision::Rejected);
        assert_ne!(VfProvision::Rejected, VfProvision::Retiring);
        assert!(!SCRUB.released_for_test() && !OWNED.released_for_test());
        assert!(!matches_reservation(&vf, G1, &SCRUB));

        vf.test_seed_client_handle(0xc1e0_0001);
        assert!(vf.owns_client_handle(0xc1e0_0001));
        assert!(!vf.owns_client_handle(0) && !vf.owns_client_handle(0xc1e0_0002));

        vf.slots[G1] = VfVmmuSlot { ready: false, ..ready_slot() };
        vf.reserve_for_test(G1, &SCRUB);
        assert!(matches_reservation(&vf, G1, &SCRUB) && !matches_reservation(&vf, G1, &OWNED));
        assert!(vf.has_reservations() && vf.has_only_provisional_reservations());
        assert!(vf.slot(G1).is_none() && vf.pf_chid_limit() == PF_CHIDS as usize);

        let base = vf.slots[G1].base;
        let mut writes = 0usize;
        assert!(!scrub_vf_framebuffer(base, 0x2_0000, |_, _| {
            if !vf.slots[G1].scrubbing() {
                return false;
            }
            writes += 1;
            vf.cancel_scrubs();
            true
        }));
        assert_eq!(writes, 1);
        assert!(!SCRUB.released_for_test());

        vf.slots[G2] = VfVmmuSlot { ready: false, ..ready_slot() };
        vf.reserve_for_test(G2, &OWNED);
        assert!(vf.slot(G2).is_some() && !vf.has_only_provisional_reservations());

        // SAFETY: Unit test runs single-threaded with no concurrent RM API node access.
        unsafe { confirm_pf_vfs_reset(&mut vf) };
        assert!(!vf.owns_client_handle(0xc1e0_0001));
        assert!(!vf.has_reservations() && !vf.has_only_provisional_reservations());
        assert_eq!(vf.pf_chid_limit(), usize::MAX);
        assert!(SCRUB.released_for_test() && OWNED.released_for_test());
        assert!(!matches_reservation(&vf, G1, &SCRUB) && !matches_reservation(&vf, G2, &OWNED));

        FRESH.own_for_test();
        vf.reserve_for_test(G1, &FRESH);
        assert!(matches_reservation(&vf, G1, &FRESH) && !FRESH.released_for_test());
    }

    #[test]
    fn admit_vf_escape_and_gpfifo_class_policy() {
        for class in [0xc56f, 0xc76f, 0xca6f, 0xcb6f] {
            assert!(is_gpfifo_class(class), "{class:#x}");
        }
        for class in [0x80, 0x2080, 0x9067, 0xa06c] {
            assert!(!is_gpfifo_class(class), "{class:#x}");
        }

        let mut top = [0u8; 16];
        for abi in [super::super::GspAbiVersion::R580, super::super::GspAbiVersion::R620] {
            wr32(&mut top, 8, 0x2080_1116);
            assert_eq!(admit_vf_escape_for_abi(abi, 0x2a, &top), Ok(()));
            for cmd in [0x2080_0122, 0x5080_0101, 0xb06f_010d] {
                wr32(&mut top, 8, cmd);
                assert_eq!(admit_vf_escape_for_abi(abi, 0x2a, &top), Err(NvStatus::NOT_SUPPORTED));
            }
            assert_eq!(admit_vf_escape_for_abi(abi, 0x2a, &top[..11]), Err(NvStatus::INVALID_ARGUMENT));
            assert_eq!(admit_vf_escape_for_abi(abi, 0x2a, &[]), Err(NvStatus::INVALID_ARGUMENT));

            for class in [0xc56f, 0xc76f, 0xcb6f] {
                wr32(&mut top, 12, class);
                assert_eq!(admit_vf_escape_for_abi(abi, 0x2b, &top), Err(NvStatus::NOT_SUPPORTED));
            }
            for class in [0x80, 0x9067, 0xa06c] {
                wr32(&mut top, 12, class);
                assert_eq!(admit_vf_escape_for_abi(abi, 0x2b, &top), Ok(()));
            }
            assert_eq!(admit_vf_escape_for_abi(abi, 0x2b, &top[..15]), Err(NvStatus::INVALID_ARGUMENT));
            assert_eq!(admit_vf_escape_for_abi(abi, 0x2b, &top[..12]), Err(NvStatus::INVALID_ARGUMENT));

            assert_eq!(admit_vf_escape_for_abi(abi, 0x29, &[]), Ok(()));
            assert_eq!(admit_vf_escape_for_abi(abi, 0x27, &top[..4]), Ok(()));
        }
    }

    #[test]
    fn channel_doorbell_and_token_lookup_edge_cases() {
        let mut vf = empty_session();
        let ci = vf.record_client_alloc(0, G1, 1, 0x100, Ok(0)).unwrap();
        let slot = vf.free_channel_slot(G1).unwrap();
        let ch = VfChannel {
            gfid: G1,
            client: 0x100,
            handle: 0x20,
            runlist: 2,
            guest_chid: 4,
            ..VfChannel::EMPTY
        };
        assert_eq!(vf.record_channel_alloc(slot, ch, Ok(0), |_, _| {}), Ok(()));
        let tok = (2 << 16) | 4;

        // Doorbell lookup finds live allocated channel within VF's partition only.
        assert_eq!(vf.channel_for_doorbell(G1, 2, 4).map(|c| c.handle), Some(0x20));
        assert!(vf.channel_for_doorbell(G1, 3, 4).is_none());
        assert!(vf.channel_for_doorbell(G1, 2, 5).is_none());
        assert!(vf.channel_for_doorbell(G2, 2, 4).is_none());
        // Unreserved slot blocks token lookup even though doorbell lookup succeeds.
        assert!(vf.channel_for_token(G1, tok).is_none());

        vf.slots[G1] = ready_slot();
        assert_eq!(vf.channel_for_token(G1, tok).map(|c| c.handle), Some(0x20));
        assert!(vf.channel_for_token(G1, (3 << 16) | 4).is_none());
        assert!(vf.channel_for_token(G2, tok).is_none());

        // Non-allocated phase or non-live lifetime hides the channel from both lookups.
        vf.channels[slot].phase = VfChannelPhase::Retiring;
        assert!(vf.channel_for_doorbell(G1, 2, 4).is_none());
        assert!(vf.channel_for_token(G1, tok).is_none());
        vf.channels[slot].phase = VfChannelPhase::Allocated;
        vf.channels[slot].lifetime = RmObjectLifetime::AllocUnconfirmed;
        assert!(vf.channel_for_doorbell(G1, 2, 4).is_none());
        assert!(vf.channel_for_token(G1, tok).is_none());
        vf.channels[slot].lifetime = RmObjectLifetime::Live;

        // Inactive client blocks token lookup.
        vf.clients[ci].root_lifetime = RmObjectLifetime::FreeUnconfirmed;
        assert!(vf.channel_for_doorbell(G1, 2, 4).is_some());
        assert!(vf.channel_for_token(G1, tok).is_none());
    }

    #[test]
    fn vf_idle_channels_payload_rewriting_and_validation() {
        assert_eq!(vf_idle_channels_gsp(0xdead_beef, G1, &[]), None);
        let (mut vf, mut out, mut payload) = (empty_session(), [0u8; 64], [0u8; 36]);
        for (off, v) in [(0, 0x1111), (4, 0x2222), (8, 2)] {
            wr32(&mut payload, off, v);
        }

        // Unreserved GFID is rejected before touching payload.
        assert_eq!(rewrite_idle_channels_payload(&vf, G1, &payload, &mut out), Err(status::INVALID_STATE));
        vf.slots[G1] = ready_slot();

        // Short payload or count exceeding payload (including overflow) is rejected.
        assert_eq!(rewrite_idle_channels_payload(&vf, G1, &payload[..11], &mut out), Err(NvStatus::INVALID_ARGUMENT));
        for bad_count in [3, u32::MAX] {
            wr32(&mut payload, 8, bad_count);
            assert_eq!(rewrite_idle_channels_payload(&vf, G1, &payload, &mut out), Err(NvStatus::INVALID_ARGUMENT));
        }

        // Zero entries succeeds without touching client slots.
        wr32(&mut payload, 8, 0);
        assert_eq!(rewrite_idle_channels_payload(&vf, G1, &payload[..12], &mut out), Ok(12));

        // Unknown or inactive client handles fail closed; valid entries rewrite to firmware handles.
        let c0 = vf.record_client_alloc(0, G1, 0x11, 0xc1e0_0001, Ok(0)).unwrap();
        let _c1 = vf.record_client_alloc(1, G1, 0x22, 0xc1e0_0002, Ok(0)).unwrap();
        for (off, v) in [(8, 2), (12, 0x11), (16, 0xaa), (20, 0xbb), (24, 0x99), (28, 0xcc), (32, 0xdd)] {
            wr32(&mut payload, off, v);
        }
        assert_eq!(rewrite_idle_channels_payload(&vf, G1, &payload, &mut out), Err(status::INVALID_CLIENT));

        wr32(&mut payload, 24, 0x22);
        vf.clients[c0].root_lifetime = RmObjectLifetime::FreeUnconfirmed;
        assert_eq!(rewrite_idle_channels_payload(&vf, G1, &payload, &mut out), Err(status::INVALID_STATE));
        vf.clients[c0].root_lifetime = RmObjectLifetime::Live;

        assert_eq!(rewrite_idle_channels_payload(&vf, G1, &payload, &mut out), Ok(36));
        assert_eq!((rd32(&out, 0), rd32(&out, 4), rd32(&out, 8)), (0x1111, 0x2222, 2));
        assert_eq!((rd32(&out, 12), rd32(&out, 16), rd32(&out, 20)), (0xc1e0_0001, 0xaa, 0xbb));
        assert_eq!((rd32(&out, 24), rd32(&out, 28), rd32(&out, 32)), (0xc1e0_0002, 0xcc, 0xdd));
    }

    #[test]
    fn vf_invalidate_tlb_gsp_unknown_gpu_and_pdb_hold() {
        assert_eq!(vf_invalidate_tlb_gsp(0xdead_beef, G1, 0x1000, 0x8001_0005), None);

        let mut slot = ready_slot();
        assert_ne!(slot.base, 0);
        assert_eq!(effective_invalidate_pdb(&slot, 0x1000, 0x8001_0005), Ok(0x1000));
        assert_eq!(effective_invalidate_pdb(&slot, 0x1000, 0x8001_0007), Ok(0));
        assert_eq!(effective_invalidate_pdb(&slot, 0, 0x8001_0005), Ok(0));
        assert_eq!(effective_invalidate_pdb(&slot, slot.bytes, 0x8001_0005), Err(status::INVALID_ADDRESS));

        // Active page-directory hold forces full PDB=0 invalidation; invalid GPAs still fail.
        slot.page_directory_hold = Some(VfPageDirectoryHold {
            client: 0xc1e0_0001,
            device: 0x80,
            vaspace: 0x30,
            all_channels: true,
            ch_id: 0,
            late_reply: None,
            free_pending: false,
        });
        assert_eq!(effective_invalidate_pdb(&slot, 0x1000, 0x8001_0005), Ok(0));
        assert_eq!(effective_invalidate_pdb(&slot, slot.bytes, 0x8001_0005), Err(status::INVALID_ADDRESS));
    }

    #[test]
    fn vf_tlb_invalidate_issues_pf_and_vf_invalidate_and_clears_the_gfid() {
        unsafe extern "C" {
            fn fixture_access_reset();
            fn fixture_access(i: u32, kind: *mut u32, offset: *mut u64, value: *mut u32) -> bool;
            fn fixture_tlb_invalidate_stuck(stuck: bool);
            fn fixture_gsp_reg_touched(offset: u64) -> bool;
            fn fixture_irq_regs(
                model: Option<unsafe extern "C" fn(*mut c_void, u64, *mut u32, bool) -> i32>,
            );
        }
        struct FixtureGuard;
        impl Drop for FixtureGuard {
            fn drop(&mut self) {
                // SAFETY: fixture switches without pointer args; kernel-unit tests run single-threaded.
                unsafe {
                    fixture_irq_regs(None);
                    fixture_tlb_invalidate_stuck(false);
                    fixture_gsp_regs(false);
                }
            }
        }
        fn logged_writes() -> std::vec::Vec<(u64, u32)> {
            let mut out = std::vec::Vec::new();
            let (mut i, mut kind, mut off, mut val) = (0u32, 0u32, 0u64, 0u32);
            // SAFETY: reads bounded fixture log entries into stack locals.
            while unsafe { fixture_access(i, &mut kind, &mut off, &mut val) } {
                if kind == u32::from(b'w') {
                    out.push((off, val));
                }
                i += 1;
            }
            out
        }
        // SAFETY: fixture switch without arguments; kernel-unit tests run single-threaded.
        unsafe { fixture_gsp_regs(true) };
        let _guard = FixtureGuard;
        // SAFETY: an all-zero Ga10xMem is valid (as in the ga10x_mem TLB test); only the registers are used.
        let mem = unsafe { core::mem::zeroed::<Ga10xMem>() };

        // SAFETY: resets the single-threaded fixture access log.
        unsafe { fixture_access_reset() };
        vf_tlb_invalidate(&mem, G1, 0).unwrap();
        let w1 = logged_writes();
        let arm1 = w1.iter().position(|&e| e == (u64::from(VF_INVALIDATE_GFID), G1.get() << 26)).unwrap();
        let pf1 = w1.iter().position(|&e| e == (0x0010_0cbc, 0x8000_00c3)).unwrap();
        let clr1 = w1.iter().rposition(|&e| e == (u64::from(VF_INVALIDATE_GFID), 0)).unwrap();
        assert!(arm1 < pf1 && pf1 < clr1);
        assert_eq!(mem.regs.rd(0x0010_0cbc), 0xc3);
        assert_eq!(mem.regs.rd(nv_rs_core::gpu::ga10x_gsp::VF_MMU_INVALIDATE), 0xc3);
        assert_eq!(mem.regs.rd(VF_INVALIDATE_GFID), 0);

        // SAFETY: resets the single-threaded fixture access log.
        unsafe { fixture_access_reset() };
        vf_tlb_invalidate(&mem, G2, 0x1000).unwrap();
        let w2 = logged_writes();
        let arm2 = w2.iter().position(|&e| e == (u64::from(VF_INVALIDATE_GFID), G2.get() << 26)).unwrap();
        let pf2 = w2.iter().position(|&e| e == (0x0010_0cbc, 0x8000_00c1)).unwrap();
        let clr2 = w2.iter().rposition(|&e| e == (u64::from(VF_INVALIDATE_GFID), 0)).unwrap();
        assert!(arm2 < pf2 && pf2 < clr2);
        assert_eq!(mem.regs.rd(0x0010_0cb8), 0x10);
        assert_eq!(mem.regs.rd(0x0010_0cec), 0);
        assert_eq!(mem.regs.rd(0x0010_0cbc), 0xc1);
        assert_eq!(mem.regs.rd(nv_rs_core::gpu::ga10x_gsp::VF_MMU_INVALIDATE), 0xc1);
        assert_eq!(mem.regs.rd(VF_INVALIDATE_GFID), 0);

        // Timeout path: PF invalidate stays busy -> returns ETIMEDOUT, skips VF invalidate, and clears GFID.
        // SAFETY: re-initializes the single-threaded fixture register window and enables stuck-TLB mode.
        unsafe {
            fixture_gsp_regs(false);
            fixture_gsp_regs(true);
            fixture_tlb_invalidate_stuck(true);
            fixture_access_reset();
        }
        assert_eq!(vf_tlb_invalidate(&mem, G2, 0), Err(ETIMEDOUT));
        let wt = logged_writes();
        let armt = wt.iter().position(|&e| e == (u64::from(VF_INVALIDATE_GFID), G2.get() << 26)).unwrap();
        let pft = wt.iter().position(|&e| e == (0x0010_0cbc, 0x8000_00c3)).unwrap();
        assert!(armt < pft);
        // SAFETY: queries the single-threaded fixture touch table.
        assert!(!unsafe { fixture_gsp_reg_touched(u64::from(nv_rs_core::gpu::ga10x_gsp::VF_MMU_INVALIDATE)) });
        assert_eq!(mem.regs.rd(VF_INVALIDATE_GFID), 0);

        // Simultaneous PF timeout + selector-clear write failure: selector-clear error wins and VF window is untouched.
        unsafe extern "C" fn stuck_and_clear_fails(
            _pci: *mut c_void,
            offset: u64,
            value: *mut u32,
            is_write: bool,
        ) -> i32 {
            if offset == u64::from(nv_rs_core::gpu::ga10x_gsp::VF_MMU_INVALIDATE) {
                panic!("VF invalidate must not run after PF invalidate timeout");
            }
            if is_write && offset == u64::from(VF_INVALIDATE_GFID) {
                // SAFETY: `nv_rs_pci_write32_irq_after` passes a non-null aligned pointer to its stack `value`.
                let written = unsafe { *value };
                if written == 0 {
                    return EIO;
                }
            }
            if !is_write && offset == 0x0010_0cbc {
                // SAFETY: `nv_rs_pci_read32_irq` passes a non-null aligned pointer to its output `u32`.
                unsafe { *value = 1 << 31 };
            }
            0
        }
        // SAFETY: installs single-threaded register model callback cleared by `FixtureGuard`.
        unsafe { fixture_irq_regs(Some(stuck_and_clear_fails)) };
        assert_eq!(vf_tlb_invalidate(&mem, G2, 0), Err(EIO));
    }
}
