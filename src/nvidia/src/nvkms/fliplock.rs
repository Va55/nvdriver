//! Clean-room `#![no_std]` NVKMS 580.178.04 `SET_FLIPLOCK_GROUP` (command 60)
//! wire parser, request validator, and flip-lock request-group state machine.
//!
//! Derived directly from the closed 580.178.04 `nvidia-modeset.ko` binary
//! analysis and Unicorn oracle in `analysis/closed-driver-580/fliplock.md` and
//! `analysis/closed-driver-580/fliplock_oracle.py` (stock divergence SD-15):
//!
//! - Outer ioctl size: 328 bytes (324-byte request copied in at `+0`, 4-byte
//!   reply copied out at `+324` even on rejection; handler never writes reply).
//! - Linux wrapper errno conversion (`nvkms_unlocked_ioctl` at `0x839`):
//!   `true -> 0`, `false -> -EPERM (-1)`.
//! - Validation (`_nv000779kms`, `0x2f30`): walks up to 8 × 40-byte records
//!   after the 4-byte prefix (`enable` at byte 0), stopping at the first zero
//!   `disp_mask`. Rejects empty list, invalid 1-based handles, missing device
//!   ownership, duplicate underlying devices even across distinct handles,
//!   out-of-range `disp_mask`, and for every visited populated display (even
//!   outside `disp_mask`) zero or out-of-range `head_mask` or inactive API
//!   heads (`0..=3`). Validation strictly precedes group allocation.
//! - Hardware mask conversion (`_nv000020kms`, `0x30070`): ORs the hardware
//!   head masks of all selected active API heads per display.
//! - Channel idle check (`_nv000073kms`, `0x300d0`): checks the candidate group
//!   first, then every existing overlapping group (including on disable). Any
//!   query failure or pending method rejects and preserves existing groups.
//! - Overlap replacement (`_nv000744kms`, `0x31aa0`): removes whole groups
//!   intersecting on `(disp_id, hw_head_mask)`, disabling any active lock group
//!   (`0x31130`) before unlinking.
//! - Lock-group matching (`0x2ff70`, `_nv000158kms`, `_nv002879kms`,
//!   `_nv002880kms`, `_nv002902kms`): matches multi-member groups against the
//!   first display's lock group, revisits saved requests on lock-group creation,
//!   disables on lock-group teardown, and removes overlapping requests on modeset.

use super::EPERM;
use crate::le::idx;

/// Stock 580.178.04 `NVKMS_IOCTL_SET_FLIPLOCK_GROUP` command index.
pub const SET_FLIPLOCK_GROUP_CMD_580: u32 = 60;
/// Exact `sizeof(struct NvKmsSetFlipLockGroupParams)` in 580.178.04 (`NVKMS_PARAM_SIZES_580[60]`).
pub const SET_FLIPLOCK_GROUP_SIZE_580: u32 = 328;
/// Request bytes copied in from userspace (`+0..+324`).
pub const SET_FLIPLOCK_GROUP_REQ_BYTES_580: usize = 324;
/// Offset of the 4-byte reply copied out to userspace (`+324..+328`).
pub const SET_FLIPLOCK_GROUP_REPLY_OFFSET_580: usize = 324;
/// Size of the reply copied out to userspace (never modified by handler).
pub const SET_FLIPLOCK_GROUP_REPLY_BYTES_580: usize = 4;

/// Maximum per-device records in a 580.178.04 `SET_FLIPLOCK_GROUP` request.
pub const MAX_RECORDS: usize = 8;
/// Byte stride of each record after the 4-byte prefix (`4 + 8 * 40 = 324`).
pub const RECORD_BYTES: usize = 40;
/// Maximum displays per device (`head_masks[8]`).
pub const MAX_DISPS_PER_DEVICE: usize = 8;
/// Maximum API heads per display (selected API heads must be `0..=3`).
pub const MAX_API_HEADS: usize = 4;
/// Maximum `(disp, hw_head_mask)` members in one 0x90-byte request group.
pub const MAX_GROUP_MEMBERS: usize = 8;
/// Bounded capacity of saved flip-lock request groups in the kernel-safe table.
pub const MAX_SAVED_GROUPS: usize = 32;

/// Maps the boolean dispatch result of `nvKmsIoctl` (`SET_FLIPLOCK_GROUP`) to
/// the Linux ioctl return value (`nvkms_unlocked_ioctl` at `0x839`:
/// `cmp $1,%bl; sbb %rbx,%rbx` -> `0` on true, `-EPERM (-1)` on false).
#[inline]
pub const fn linux_ioctl_result(ok: bool) -> i32 {
    if ok {
        0
    } else {
        EPERM
    }
}

/// Validates inner `nvKmsIoctl` parameters for 580.178.04 `SET_FLIPLOCK_GROUP`
/// before copying the 324-byte request buffer.
///
/// In stock 580.178.04 (`analysis/closed-driver-580/fliplock.md`), both an
/// inner descriptor size mismatch (`size != 328`) and a failed inner copy from
/// a null address return `false` from `nvKmsIoctl`, which `nvkms_unlocked_ioctl`
/// converts to `-EPERM` (`-1`). `-EINVAL` is reserved for an absent file context.
#[inline]
pub const fn validate_ioctl_params_580(address: u64, size: u32) -> Result<(), i32> {
    if address == 0 || size != SET_FLIPLOCK_GROUP_SIZE_580 {
        return Err(EPERM);
    }
    Ok(())
}

/// Reasons a 580.178.04 `SET_FLIPLOCK_GROUP` request is rejected.
///
/// All rejection variants map to `false` in `nvKmsIoctl` (and therefore
/// `-EPERM` at the Linux ioctl boundary via [`linux_ioctl_result`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlipLockError {
    /// Request buffer shorter than `SET_FLIPLOCK_GROUP_REQ_BYTES_580`.
    ShortBuffer,
    /// First record had `disp_mask == 0` (empty request list).
    EmptyList,
    /// Device handle was 0, out of bounds, or unresolved.
    InvalidDeviceHandle,
    /// Caller lacks open-device flag and is neither device owner pointer.
    PermissionDenied,
    /// Two records resolved to the same underlying device (even via distinct handles).
    DuplicateDevice,
    /// `disp_mask` contains bits outside `0..num_disps`, `num_disps` is invalid,
    /// or a selected display slot is unpopulated.
    InvalidDispMask,
    /// A visited display's `head_mask` is zero or exceeds `num_heads` / `0..=3`.
    InvalidHeadMask,
    /// A selected API head on a visited display is not active.
    InactiveHead,
    /// A display's back-pointer did not match its parent device.
    DisplayDeviceMismatch,
    /// Selected displays across all records exceeded `MAX_GROUP_MEMBERS` (8).
    TooManyMembers,
    /// No free group slot and no overlapping saved group to replace (`enable == true`).
    OutOfCapacity,
    /// Candidate group or an overlapping existing group had pending methods or a
    /// failed idle query (`_nv000073kms`); existing groups were left intact.
    ChannelBusy,
}

/// One decoded 40-byte per-device entry from `NvKmsSetFlipLockGroupParams`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FlipLockRecord {
    pub device_handle: u32,
    pub disp_mask: u32,
    pub head_masks: [u32; MAX_DISPS_PER_DEVICE],
}

/// Decoded 580.178.04 `SET_FLIPLOCK_GROUP` request (`+0..+324`).
///
/// Constructed via [`parse_request_580`], which enforces `1 <= count <= MAX_RECORDS`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlipLockRequest {
    pub enable: bool,
    records: [FlipLockRecord; MAX_RECORDS],
    count: usize,
}

impl FlipLockRequest {
    /// Returns the number of active decoded records (`<= MAX_RECORDS`).
    #[inline]
    pub const fn len(&self) -> usize {
        self.count
    }

    /// Returns `true` if this request has zero active records.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Returns the active prefix of decoded records (before the first zero `disp_mask`).
    #[inline]
    pub fn active_records(&self) -> &[FlipLockRecord] {
        let n = if self.count > MAX_RECORDS {
            MAX_RECORDS
        } else {
            self.count
        };
        &self.records[..n]
    }
}

#[inline]
fn decode_record_580(buf: &[u8], index: usize) -> FlipLockRecord {
    let base = 4 + index * RECORD_BYTES;
    let device_handle = idx::u32(buf, base);
    let disp_mask = idx::u32(buf, base + 4);
    let mut head_masks = [0u32; MAX_DISPS_PER_DEVICE];
    let mut d = 0usize;
    while d < MAX_DISPS_PER_DEVICE {
        head_masks[d] = idx::u32(buf, base + 8 + d * 4);
        d += 1;
    }
    FlipLockRecord {
        device_handle,
        disp_mask,
        head_masks,
    }
}

/// Parses the 324-byte 580.178.04 `SET_FLIPLOCK_GROUP` request buffer.
///
/// Mirrors `_nv000779kms`: byte 0 selects `enable`, followed by up to 8
/// 40-byte records (`device_handle` +0, `disp_mask` +4, `head_masks[8]` +8).
/// The first record with `disp_mask == 0` terminates the list; an empty list
/// is rejected with [`FlipLockError::EmptyList`].
///
/// Kernel callers that already hold the raw 324-byte request buffer can also
/// call [`FlipLockTable::submit_raw_580`] directly to avoid placing a
/// 336-byte [`FlipLockRequest`] on the kernel stack.
#[inline(never)]
pub fn parse_request_580(buf: &[u8]) -> Result<FlipLockRequest, FlipLockError> {
    if buf.len() < SET_FLIPLOCK_GROUP_REQ_BYTES_580 {
        return Err(FlipLockError::ShortBuffer);
    }
    let mut req = FlipLockRequest {
        enable: buf[0] != 0,
        records: [FlipLockRecord {
            device_handle: 0,
            disp_mask: 0,
            head_masks: [0u32; MAX_DISPS_PER_DEVICE],
        }; MAX_RECORDS],
        count: 0,
    };

    let mut i = 0usize;
    while i < MAX_RECORDS {
        let rec = decode_record_580(buf, i);
        if rec.disp_mask == 0 {
            break;
        }
        req.records[req.count] = rec;
        req.count += 1;
        i += 1;
    }

    if req.count == 0 {
        return Err(FlipLockError::EmptyList);
    }

    Ok(req)
}

/// State of one API head (`0..4`) on a display (`display + 0x13f0 / +0x13f4`, stride `0x508`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ApiHeadState {
    /// Whether this API head is active (`display + 0x13f4 + head * 0x508 != 0`).
    pub active: bool,
    /// Hardware head bitmask mapped to this API head (`display + 0x13f0 + head * 0x508`).
    pub hw_head_mask: u32,
}

/// Snapshot of one display slot (`device + 0x2e0[sd]`) used during validation and matching.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DisplayView {
    /// Stable display identity (e.g. `pDispEvo` identity, not a per-file handle).
    pub disp_id: u64,
    /// Owning device identity (`display + 0x08`).
    pub device_id: u64,
    /// API heads `0..4` on this display.
    pub api_heads: [ApiHeadState; MAX_API_HEADS],
    /// Current hardware lock group attached to this display (`display + 0x2a28`), if any.
    pub lock_group_id: Option<u32>,
}

/// Snapshot of a device resolved from a per-open handle (`_nv002828kms`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DeviceView {
    /// Stable underlying device identity (`pDevEvo`).
    pub device_id: u64,
    /// True if caller has the open-device flag (`+0xe50`) or matches either
    /// owner pointer on the device (`+0x270` / `+0x280`).
    pub authorized: bool,
    /// Number of API heads (`device + 0x25c`).
    pub num_heads: u32,
    /// Number of displays (`device + 0x2dc`).
    pub num_disps: u32,
    /// Populated displays (`device + 0x2e0[0..num_disps]`). Walk stops at first `None`.
    pub disps: [Option<DisplayView>; MAX_DISPS_PER_DEVICE],
}

/// One resolved `(disp_id, hw_head_mask)` slot in a flip-lock request group
/// (models each 16-byte entry in stock's 0x90-byte request group).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GroupMember {
    pub disp_id: u64,
    pub hw_head_mask: u32,
}

/// One saved flip-lock request group in the global list (`.data + 0x180`).
///
/// Every field is a primitive integer or `bool` whose all-zero bit pattern
/// represents an empty slot (`len == 0`, `has_active_lock_group == false`),
/// so zero-initialized (`.bss` or `kzalloc`) storage is immediately valid.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FlipLockGroup {
    members: [GroupMember; MAX_GROUP_MEMBERS],
    len: usize,
    /// Matched hardware lock group ID currently enabled for this request group (`+0x48`).
    active_lock_group_id: u32,
    has_active_lock_group: bool,
}

impl FlipLockGroup {
    const EMPTY: Self = Self {
        members: [GroupMember {
            disp_id: 0,
            hw_head_mask: 0,
        }; MAX_GROUP_MEMBERS],
        len: 0,
        active_lock_group_id: 0,
        has_active_lock_group: false,
    };

    #[inline]
    const fn is_occupied(&self) -> bool {
        self.len > 0
    }

    #[inline]
    fn clear(&mut self) {
        self.len = 0;
        self.active_lock_group_id = 0;
        self.has_active_lock_group = false;
    }

    #[inline]
    fn set_active_lock_group(&mut self, lg: Option<u32>) {
        match lg {
            Some(id) => {
                self.active_lock_group_id = id;
                self.has_active_lock_group = true;
            }
            None => {
                self.active_lock_group_id = 0;
                self.has_active_lock_group = false;
            }
        }
    }

    #[inline]
    fn copy_from(&mut self, src: &Self) {
        let mut i = 0usize;
        while i < src.len {
            self.members[i] = src.members[i];
            i += 1;
        }
        self.len = src.len;
        self.active_lock_group_id = src.active_lock_group_id;
        self.has_active_lock_group = src.has_active_lock_group;
    }

    /// Returns the populated `(disp_id, hw_head_mask)` members of this group.
    #[inline]
    pub fn members(&self) -> &[GroupMember] {
        &self.members[..self.len]
    }

    /// Returns the currently enabled hardware lock group ID, if any.
    #[inline]
    pub const fn active_lock_group(&self) -> Option<u32> {
        if self.has_active_lock_group {
            Some(self.active_lock_group_id)
        } else {
            None
        }
    }

    /// Returns `true` if `self` and `other` intersect on any `(disp_id, hw_head_mask)` pair.
    pub fn overlaps(&self, other: &Self) -> bool {
        let mut i = 0usize;
        while i < self.len {
            let a = self.members[i];
            let mut j = 0usize;
            while j < other.len {
                let b = other.members[j];
                if a.disp_id == b.disp_id && (a.hw_head_mask & b.hw_head_mask) != 0 {
                    return true;
                }
                j += 1;
            }
            i += 1;
        }
        false
    }

    /// Returns `true` if any member intersects `(disp_id, hw_head_mask)`.
    pub fn overlaps_disp_mask(&self, disp_id: u64, hw_head_mask: u32) -> bool {
        let mut i = 0usize;
        while i < self.len {
            let m = self.members[i];
            if m.disp_id == disp_id && (m.hw_head_mask & hw_head_mask) != 0 {
                return true;
            }
            i += 1;
        }
        false
    }

    /// Returns `true` if any member references `disp_id`.
    pub fn references_disp(&self, disp_id: u64) -> bool {
        let mut i = 0usize;
        while i < self.len {
            if self.members[i].disp_id == disp_id {
                return true;
            }
            i += 1;
        }
        false
    }
}

/// Summary returned on a successful [`FlipLockTable::submit`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SubmitOutcome {
    /// Number of overlapping saved groups removed by `_nv000744kms`.
    pub removed_overlapping: usize,
    /// Slot index of the newly saved group when `enable == true`, or `None` on disable.
    pub saved_slot: Option<usize>,
    /// Hardware lock group ID enabled during this call (multi-member match), if any.
    pub enabled_lock_group: Option<u32>,
}

/// Host/display environment callbacks required by [`FlipLockTable`].
pub trait FlipLockEnvironment {
    /// Resolves a 1-based per-open device handle (`_nv002828kms`).
    /// Must return `None` for handle `0`, out-of-range handles, or freed slots.
    /// Returns a borrow so the device snapshot is never copied onto the kernel stack.
    fn resolve_device(&self, handle: u32) -> Option<&DeviceView>;

    /// Looks up the current hardware lock group attached to `disp_id` (`disp + 0x2a28`).
    fn disp_lock_group(&self, disp_id: u64) -> Option<u32>;

    /// Queries whether all active hardware heads in `hw_head_mask` on `disp_id`
    /// have no pending methods (`_nv000073kms` / HAL `+0x108`).
    ///
    /// Returns `true` only when the query succeeds AND no method is pending.
    fn disp_channels_idle(&mut self, disp_id: u64, hw_head_mask: u32) -> bool;

    /// Returns `true` if `lock_group_id` matches all requested `members` (`0x2ff70`).
    fn lock_group_matches(&self, lock_group_id: u32, members: &[GroupMember]) -> bool;

    /// Enables hardware flip-lock on `lock_group_id` for `members` (`_nv000158kms`, `0x36ff0`).
    fn enable_lock_group(&mut self, lock_group_id: u32, members: &[GroupMember]);

    /// Disables hardware flip-lock on `lock_group_id` (`0x31130`) before unlinking
    /// an overlapping group or during teardown.
    fn disable_lock_group(&mut self, lock_group_id: u32, members: &[GroupMember]);
}

/// Bounded `#![no_std]` table of saved flip-lock request groups (stock `.data + 0x180`).
#[derive(Clone, Debug)]
pub struct FlipLockTable {
    slots: [FlipLockGroup; MAX_SAVED_GROUPS],
    /// Reusable scratch buffer for candidate construction during `submit` /
    /// `submit_raw_580`, avoiding a 144-byte zero-initialized stack local
    /// (`memset` libcall) in kernel builds.
    scratch: FlipLockGroup,
}

impl Default for FlipLockTable {
    fn default() -> Self {
        Self::new()
    }
}

impl FlipLockTable {
    /// Constant empty table template for `.bss` / `static` placement or
    /// kernel-side byte-copy initialization (matching `nv_rs_rmapi_init`).
    pub const EMPTY: Self = Self::new();

    /// Creates an empty flip-lock group table for static or host storage.
    ///
    /// Kernel callers initializing dynamically allocated storage should use
    /// zero-initialized (`kzalloc`) memory (every field's all-zero bit pattern
    /// is valid and empty) or copy [`Self::EMPTY`] byte-by-byte and call
    /// [`Self::init_in_place`], rather than materializing the ~4.7 KiB table on
    /// the kernel stack.
    pub const fn new() -> Self {
        Self {
            slots: [FlipLockGroup::EMPTY; MAX_SAVED_GROUPS],
            scratch: FlipLockGroup::EMPTY,
        }
    }

    /// Initializes or resets all saved groups and scratch state in place without
    /// constructing a large stack temporary or emitting `memcpy`/`memset`.
    ///
    /// Disables any active hardware lock groups via `disable_lock_group` before
    /// clearing occupied slots and returns the number of cleared occupied slots
    /// (0 on fresh zero-initialized storage).
    pub fn init_in_place(&mut self, env: &mut impl FlipLockEnvironment) -> usize {
        let mut cleared = 0usize;
        let mut i = 0usize;
        while i < MAX_SAVED_GROUPS {
            if self.slots[i].is_occupied() {
                Self::disable_and_clear_slot(&mut self.slots[i], env);
                cleared += 1;
            } else {
                self.slots[i].clear();
            }
            i += 1;
        }
        self.scratch.clear();
        cleared
    }

    /// Returns the number of currently saved flip-lock request groups.
    pub fn len(&self) -> usize {
        let mut count = 0usize;
        let mut i = 0usize;
        while i < MAX_SAVED_GROUPS {
            if self.slots[i].is_occupied() {
                count += 1;
            }
            i += 1;
        }
        count
    }

    /// Returns `true` when no flip-lock request groups are saved.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the saved group at `slot`, if occupied.
    #[inline]
    pub fn get(&self, slot: usize) -> Option<&FlipLockGroup> {
        if slot < MAX_SAVED_GROUPS && self.slots[slot].is_occupied() {
            Some(&self.slots[slot])
        } else {
            None
        }
    }

    /// Validates and applies a decoded 580.178.04 `SET_FLIPLOCK_GROUP` request.
    ///
    /// Ordering matches `analysis/closed-driver-580/fliplock.md`:
    /// 1. Validate all records (handles, ownership, duplicate devices, `disp_mask`
    ///    bounds, every visited display's `head_mask` and active API heads) and
    ///    build the candidate `(disp_id, hw_head_mask)` group.
    /// 2. When `enable == true`, verify slot capacity (allocation check).
    /// 3. Check channel idleness (`_nv000073kms`) on the candidate group first,
    ///    then on every existing overlapping group (including on disable).
    ///    On any failure, leave all saved groups intact.
    /// 4. Remove every existing overlapping group (`_nv000744kms`), disabling any
    ///    active lock group before unlinking.
    /// 5. When `enable == true`, insert the candidate group and match against the
    ///    first display's lock group (`0x2ff70`); if matched with `> 1` member,
    ///    enable the hardware lock group (`_nv000158kms`).
    pub fn submit(
        &mut self,
        req: &FlipLockRequest,
        env: &mut impl FlipLockEnvironment,
    ) -> Result<SubmitOutcome, FlipLockError> {
        let res = match Self::validate_and_build_candidate(req, env, &mut self.scratch) {
            Ok(()) => Self::submit_candidate(&mut self.slots, req.enable, &self.scratch, env),
            Err(err) => Err(err),
        };
        self.scratch.clear();
        res
    }

    /// Parses, validates, and applies a raw 324-byte 580.178.04
    /// `SET_FLIPLOCK_GROUP` request buffer without placing a 336-byte
    /// [`FlipLockRequest`] on the kernel stack.
    pub fn submit_raw_580(
        &mut self,
        buf: &[u8],
        env: &mut impl FlipLockEnvironment,
    ) -> Result<SubmitOutcome, FlipLockError> {
        if buf.len() < SET_FLIPLOCK_GROUP_REQ_BYTES_580 {
            return Err(FlipLockError::ShortBuffer);
        }
        let enable = buf[0] != 0;
        let res = match Self::validate_and_build_candidate_raw_580(buf, env, &mut self.scratch) {
            Ok(()) => Self::submit_candidate(&mut self.slots, enable, &self.scratch, env),
            Err(err) => Err(err),
        };
        self.scratch.clear();
        res
    }

    fn submit_candidate(
        slots: &mut [FlipLockGroup; MAX_SAVED_GROUPS],
        enable: bool,
        candidate: &FlipLockGroup,
        env: &mut impl FlipLockEnvironment,
    ) -> Result<SubmitOutcome, FlipLockError> {
        // Reserve either a free slot or an overlapping group's slot strictly after
        // validation and before busy checks or list mutation. A full table with no
        // overlap fails closed with OutOfCapacity; an overlapping request can reuse
        // its vacated slot once all idle queries succeed and overlap removal runs.
        let target_slot = if enable {
            match Self::find_free_slot(slots)
                .or_else(|| Self::find_first_overlapping_slot(slots, candidate))
            {
                Some(idx) => Some(idx),
                None => return Err(FlipLockError::OutOfCapacity),
            }
        } else {
            None
        };

        // Step 4 (`_nv000073kms`): check candidate first, then every overlapping
        // existing group (including on disable). Any failure leaves the table intact.
        if !Self::group_channels_idle(candidate, env) {
            return Err(FlipLockError::ChannelBusy);
        }
        let mut i = 0usize;
        while i < MAX_SAVED_GROUPS {
            if slots[i].is_occupied()
                && slots[i].overlaps(candidate)
                && !Self::group_channels_idle(&slots[i], env)
            {
                return Err(FlipLockError::ChannelBusy);
            }
            i += 1;
        }

        // Step 5 (`_nv000744kms`): remove all overlapping groups, disabling any
        // active matched lock group before unlinking.
        let mut removed_overlapping = 0usize;
        let mut j = 0usize;
        while j < MAX_SAVED_GROUPS {
            if slots[j].is_occupied() && slots[j].overlaps(candidate) {
                Self::disable_and_clear_slot(&mut slots[j], env);
                removed_overlapping += 1;
            }
            j += 1;
        }

        if !enable {
            return Ok(SubmitOutcome {
                removed_overlapping,
                saved_slot: None,
                enabled_lock_group: None,
            });
        }

        // Step 6: link new candidate into the reserved (now vacant) slot and
        // attempt lock-group match (`0x2ff70`).
        let slot = match target_slot {
            Some(idx) => idx,
            None => return Err(FlipLockError::OutOfCapacity),
        };
        slots[slot].copy_from(candidate);
        let enabled_lock_group = Self::try_match_and_enable(&mut slots[slot], env);

        Ok(SubmitOutcome {
            removed_overlapping,
            saved_slot: Some(slot),
            enabled_lock_group,
        })
    }

    /// Revisits saved unmatched request groups when a hardware lock group is
    /// created (`_nv002879kms`, `0x37896–0x378f9`).
    ///
    /// Returns the number of saved groups newly enabled against `lock_group_id`.
    pub fn on_lock_group_created(
        &mut self,
        lock_group_id: u32,
        env: &mut impl FlipLockEnvironment,
    ) -> usize {
        let mut enabled = 0usize;
        let mut i = 0usize;
        while i < MAX_SAVED_GROUPS {
            let group = &mut self.slots[i];
            if group.is_occupied()
                && group.active_lock_group().is_none()
                && group.len > 1
                && env.disp_lock_group(group.members[0].disp_id) == Some(lock_group_id)
                && env.lock_group_matches(lock_group_id, group.members())
            {
                group.set_active_lock_group(Some(lock_group_id));
                env.enable_lock_group(lock_group_id, group.members());
                enabled += 1;
            }
            i += 1;
        }
        enabled
    }

    /// Disables any saved group currently active on `lock_group_id` during
    /// lock-group teardown (`_nv002880kms`, `0x34f10`). Saved requests remain
    /// in the list so a later lock-group creation can revisit them.
    pub fn on_lock_group_teardown(
        &mut self,
        lock_group_id: u32,
        env: &mut impl FlipLockEnvironment,
    ) -> usize {
        let mut disabled = 0usize;
        let mut i = 0usize;
        while i < MAX_SAVED_GROUPS {
            let group = &mut self.slots[i];
            if group.is_occupied() && group.active_lock_group() == Some(lock_group_id) {
                env.disable_lock_group(lock_group_id, group.members());
                group.set_active_lock_group(None);
                disabled += 1;
            }
            i += 1;
        }
        disabled
    }

    /// Removes overlapping saved groups during modeset (`_nv003237kms` ->
    /// `_nv002902kms` at `0x608aa`), disabling any active lock group first.
    pub fn on_modeset_invalidate(
        &mut self,
        disp_id: u64,
        hw_head_mask: u32,
        env: &mut impl FlipLockEnvironment,
    ) -> usize {
        let mut removed = 0usize;
        let mut i = 0usize;
        while i < MAX_SAVED_GROUPS {
            if self.slots[i].is_occupied()
                && self.slots[i].overlaps_disp_mask(disp_id, hw_head_mask)
            {
                Self::disable_and_clear_slot(&mut self.slots[i], env);
                removed += 1;
            }
            i += 1;
        }
        removed
    }

    /// Removes all saved groups referencing `disp_id` when a display/device is
    /// torn down, preventing stale display identities from surviving removal.
    pub fn on_disp_teardown(&mut self, disp_id: u64, env: &mut impl FlipLockEnvironment) -> usize {
        let mut removed = 0usize;
        let mut i = 0usize;
        while i < MAX_SAVED_GROUPS {
            if self.slots[i].is_occupied() && self.slots[i].references_disp(disp_id) {
                Self::disable_and_clear_slot(&mut self.slots[i], env);
                removed += 1;
            }
            i += 1;
        }
        removed
    }

    fn disable_and_clear_slot(slot: &mut FlipLockGroup, env: &mut impl FlipLockEnvironment) {
        if let Some(lg) = slot.active_lock_group() {
            env.disable_lock_group(lg, slot.members());
        }
        slot.clear();
    }

    fn find_free_slot(slots: &[FlipLockGroup; MAX_SAVED_GROUPS]) -> Option<usize> {
        let mut i = 0usize;
        while i < MAX_SAVED_GROUPS {
            if !slots[i].is_occupied() {
                return Some(i);
            }
            i += 1;
        }
        None
    }

    fn find_first_overlapping_slot(
        slots: &[FlipLockGroup; MAX_SAVED_GROUPS],
        candidate: &FlipLockGroup,
    ) -> Option<usize> {
        let mut i = 0usize;
        while i < MAX_SAVED_GROUPS {
            if slots[i].is_occupied() && slots[i].overlaps(candidate) {
                return Some(i);
            }
            i += 1;
        }
        None
    }

    fn group_channels_idle(group: &FlipLockGroup, env: &mut impl FlipLockEnvironment) -> bool {
        let mut i = 0usize;
        while i < group.len {
            let m = group.members[i];
            if !env.disp_channels_idle(m.disp_id, m.hw_head_mask) {
                return false;
            }
            i += 1;
        }
        true
    }

    fn try_match_and_enable(
        group: &mut FlipLockGroup,
        env: &mut impl FlipLockEnvironment,
    ) -> Option<u32> {
        if group.len <= 1 {
            return None;
        }
        let lg = env.disp_lock_group(group.members[0].disp_id)?;
        if !env.lock_group_matches(lg, group.members()) {
            return None;
        }
        group.set_active_lock_group(Some(lg));
        env.enable_lock_group(lg, group.members());
        Some(lg)
    }

    fn validate_and_build_candidate(
        req: &FlipLockRequest,
        env: &impl FlipLockEnvironment,
        candidate: &mut FlipLockGroup,
    ) -> Result<(), FlipLockError> {
        if req.count > MAX_RECORDS {
            return Err(FlipLockError::TooManyMembers);
        }
        let records = req.active_records();
        if records.is_empty() {
            return Err(FlipLockError::EmptyList);
        }

        let mut seen_devices = [0u64; MAX_RECORDS];
        let mut seen_count = 0usize;
        candidate.clear();

        let mut r = 0usize;
        while r < records.len() {
            Self::validate_record_into_candidate(
                &records[r],
                env,
                &mut seen_devices,
                &mut seen_count,
                candidate,
            )?;
            r += 1;
        }

        if candidate.len == 0 {
            return Err(FlipLockError::EmptyList);
        }

        Ok(())
    }

    fn validate_and_build_candidate_raw_580(
        buf: &[u8],
        env: &impl FlipLockEnvironment,
        candidate: &mut FlipLockGroup,
    ) -> Result<(), FlipLockError> {
        let mut seen_devices = [0u64; MAX_RECORDS];
        let mut seen_count = 0usize;
        candidate.clear();

        let mut i = 0usize;
        while i < MAX_RECORDS {
            let rec = decode_record_580(buf, i);
            if rec.disp_mask == 0 {
                break;
            }
            Self::validate_record_into_candidate(
                &rec,
                env,
                &mut seen_devices,
                &mut seen_count,
                candidate,
            )?;
            i += 1;
        }

        if candidate.len == 0 {
            return Err(FlipLockError::EmptyList);
        }

        Ok(())
    }

    fn validate_record_into_candidate(
        rec: &FlipLockRecord,
        env: &impl FlipLockEnvironment,
        seen_devices: &mut [u64; MAX_RECORDS],
        seen_count: &mut usize,
        candidate: &mut FlipLockGroup,
    ) -> Result<(), FlipLockError> {
        if rec.device_handle == 0 {
            return Err(FlipLockError::InvalidDeviceHandle);
        }
        let dev = env
            .resolve_device(rec.device_handle)
            .ok_or(FlipLockError::InvalidDeviceHandle)?;
        if !dev.authorized {
            return Err(FlipLockError::PermissionDenied);
        }

        // Reject duplicate underlying devices even through distinct handles.
        let mut s = 0usize;
        while s < *seen_count {
            if seen_devices[s] == dev.device_id {
                return Err(FlipLockError::DuplicateDevice);
            }
            s += 1;
        }
        seen_devices[*seen_count] = dev.device_id;
        *seen_count += 1;

        // Bound `disp_mask` by `device + 0x2dc` (`num_disps`).
        if dev.num_disps == 0 || (dev.num_disps as usize) > MAX_DISPS_PER_DEVICE {
            return Err(FlipLockError::InvalidDispMask);
        }
        let valid_disp_mask = (1u32 << dev.num_disps) - 1;
        if rec.disp_mask == 0 || (rec.disp_mask & !valid_disp_mask) != 0 {
            return Err(FlipLockError::InvalidDispMask);
        }

        // Bound `head_mask` by `device + 0x25c` (`num_heads`, capped at 4 API heads 0..=3).
        if dev.num_heads == 0 {
            return Err(FlipLockError::InvalidHeadMask);
        }
        let max_api_heads = if dev.num_heads > MAX_API_HEADS as u32 {
            MAX_API_HEADS as u32
        } else {
            dev.num_heads
        };
        let valid_head_mask = (1u32 << max_api_heads) - 1;

        // Walk populated displays `0..num_disps` until `None` or count, checking
        // EVERY visited display including those outside `disp_mask` (stock `_nv000779kms`).
        let mut visited_disp_mask = 0u32;
        let mut sd = 0usize;
        while sd < dev.num_disps as usize {
            let Some(disp) = dev.disps[sd].as_ref() else {
                break;
            };
            if disp.device_id != dev.device_id {
                return Err(FlipLockError::DisplayDeviceMismatch);
            }
            let head_mask = rec.head_masks[sd];
            if head_mask == 0 || (head_mask & !valid_head_mask) != 0 {
                return Err(FlipLockError::InvalidHeadMask);
            }
            // Selected API heads must be 0..=3 and active at `display + 0x13f4 + head * 0x508`.
            let mut hw_head_mask = 0u32;
            let mut h = 0usize;
            while h < MAX_API_HEADS {
                if (head_mask & (1u32 << h)) != 0 {
                    if !disp.api_heads[h].active {
                        return Err(FlipLockError::InactiveHead);
                    }
                    // `_nv000020kms`: OR active API heads' hardware masks (`+0x13f0`).
                    hw_head_mask |= disp.api_heads[h].hw_head_mask;
                }
                h += 1;
            }
            visited_disp_mask |= 1u32 << sd;

            if (rec.disp_mask & (1u32 << sd)) != 0 {
                if candidate.len >= MAX_GROUP_MEMBERS {
                    return Err(FlipLockError::TooManyMembers);
                }
                candidate.members[candidate.len] = GroupMember {
                    disp_id: disp.disp_id,
                    hw_head_mask,
                };
                candidate.len += 1;
            }
            sd += 1;
        }

        // Every display selected by `disp_mask` must have been populated/visited.
        if (rec.disp_mask & !visited_disp_mask) != 0 {
            return Err(FlipLockError::InvalidDispMask);
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    fn make_req_buf(enable: bool, recs: &[(u32, u32, &[u32])]) -> [u8; 328] {
        let mut buf = [0u8; 328];
        buf[0] = u8::from(enable);
        for (i, &(handle, disp_mask, heads)) in recs.iter().enumerate() {
            let base = 4 + i * RECORD_BYTES;
            idx::put_u32(&mut buf, base, handle);
            idx::put_u32(&mut buf, base + 4, disp_mask);
            for (d, &hm) in heads.iter().enumerate() {
                idx::put_u32(&mut buf, base + 8 + d * 4, hm);
            }
        }
        buf
    }

    struct MockEnv {
        devices: [Option<DeviceView>; 8],
        idle_result: bool,
        busy_disp: Option<u64>,
        idle_queries: Vec<(u64, u32)>,
        lock_groups: Vec<(u32, Vec<u64>)>,
        enabled_calls: Vec<(u32, Vec<GroupMember>)>,
        disabled_calls: Vec<(u32, Vec<GroupMember>)>,
    }

    impl MockEnv {
        fn single_display_oracle_fixture() -> Self {
            // Mirrors `analysis/closed-driver-580/fliplock_oracle.py`:
            // handles 1 & 2 both resolve to DEV (device_id = 0x330000),
            // num_heads = 1, num_disps = 1, DISP = 0x340000,
            // API head 0 active with hw_head_mask = 4.
            let mut disp = DisplayView {
                disp_id: 0x34_0000,
                device_id: 0x33_0000,
                api_heads: [ApiHeadState::default(); MAX_API_HEADS],
                lock_group_id: None,
            };
            disp.api_heads[0] = ApiHeadState {
                active: true,
                hw_head_mask: 4,
            };
            let mut dev = DeviceView {
                device_id: 0x33_0000,
                authorized: true,
                num_heads: 1,
                num_disps: 1,
                disps: [None; MAX_DISPS_PER_DEVICE],
            };
            dev.disps[0] = Some(disp);
            let mut devices = [None; 8];
            devices[0] = Some(dev); // handle 1
            devices[1] = Some(dev); // handle 2 -> same underlying device
            Self {
                devices,
                idle_result: true,
                busy_disp: None,
                idle_queries: Vec::new(),
                lock_groups: Vec::new(),
                enabled_calls: Vec::new(),
                disabled_calls: Vec::new(),
            }
        }

        fn two_device_fixture(lock_group_id: Option<u32>) -> Self {
            let mut d0 = DisplayView {
                disp_id: 0x100,
                device_id: 0x10,
                api_heads: [ApiHeadState::default(); MAX_API_HEADS],
                lock_group_id,
            };
            d0.api_heads[0] = ApiHeadState {
                active: true,
                hw_head_mask: 0x1,
            };
            d0.api_heads[1] = ApiHeadState {
                active: true,
                hw_head_mask: 0x4,
            };

            let mut d1 = DisplayView {
                disp_id: 0x200,
                device_id: 0x20,
                api_heads: [ApiHeadState::default(); MAX_API_HEADS],
                lock_group_id,
            };
            d1.api_heads[0] = ApiHeadState {
                active: true,
                hw_head_mask: 0x2,
            };

            let mut dev0 = DeviceView {
                device_id: 0x10,
                authorized: true,
                num_heads: 2,
                num_disps: 1,
                disps: [None; MAX_DISPS_PER_DEVICE],
            };
            dev0.disps[0] = Some(d0);

            let mut dev1 = DeviceView {
                device_id: 0x20,
                authorized: true,
                num_heads: 1,
                num_disps: 1,
                disps: [None; MAX_DISPS_PER_DEVICE],
            };
            dev1.disps[0] = Some(d1);

            let mut devices = [None; 8];
            devices[0] = Some(dev0);
            devices[1] = Some(dev1);
            let mut lock_groups = Vec::new();
            if let Some(lg) = lock_group_id {
                lock_groups.push((lg, std::vec![0x100, 0x200]));
            }
            Self {
                devices,
                idle_result: true,
                busy_disp: None,
                idle_queries: Vec::new(),
                lock_groups,
                enabled_calls: Vec::new(),
                disabled_calls: Vec::new(),
            }
        }
    }

    impl FlipLockEnvironment for MockEnv {
        fn resolve_device(&self, handle: u32) -> Option<&DeviceView> {
            if handle == 0 || (handle as usize) > self.devices.len() {
                return None;
            }
            self.devices[(handle - 1) as usize].as_ref()
        }

        fn disp_lock_group(&self, disp_id: u64) -> Option<u32> {
            for dev in self.devices.iter().flatten() {
                for disp in dev.disps.iter().flatten() {
                    if disp.disp_id == disp_id {
                        return disp.lock_group_id;
                    }
                }
            }
            None
        }

        fn disp_channels_idle(&mut self, disp_id: u64, hw_head_mask: u32) -> bool {
            self.idle_queries.push((disp_id, hw_head_mask));
            if self.busy_disp == Some(disp_id) {
                return false;
            }
            self.idle_result
        }

        fn lock_group_matches(&self, lock_group_id: u32, members: &[GroupMember]) -> bool {
            let Some((_, ids)) = self.lock_groups.iter().find(|(id, _)| *id == lock_group_id)
            else {
                return false;
            };
            members.iter().all(|m| ids.contains(&m.disp_id))
        }

        fn enable_lock_group(&mut self, lock_group_id: u32, members: &[GroupMember]) {
            self.enabled_calls.push((lock_group_id, members.to_vec()));
        }

        fn disable_lock_group(&mut self, lock_group_id: u32, members: &[GroupMember]) {
            self.disabled_calls.push((lock_group_id, members.to_vec()));
        }
    }

    #[test]
    fn oracle_rejection_enable_disable_and_errno_matrix() {
        // Reproduces all 13 rejection cases, single-display enable/disable,
        // busy-overlap preservation, and 2 Linux errno conversions from
        // `analysis/closed-driver-580/fliplock_oracle.py`.
        assert_eq!(
            validate_ioctl_params_580(0, SET_FLIPLOCK_GROUP_SIZE_580),
            Err(EPERM)
        );
        assert_eq!(validate_ioctl_params_580(0x1000, 324), Err(EPERM));
        assert_eq!(
            validate_ioctl_params_580(0x1000, SET_FLIPLOCK_GROUP_SIZE_580),
            Ok(())
        );
        assert_eq!(linux_ioctl_result(false), EPERM);
        assert_eq!(linux_ioctl_result(true), 0);

        let mut env = MockEnv::single_display_oracle_fixture();
        let mut table = FlipLockTable::new();

        // 1. Empty list (disp_mask == 0 in first record).
        let empty = make_req_buf(true, &[]);
        assert_eq!(parse_request_580(&empty), Err(FlipLockError::EmptyList));

        // 2. No device ownership.
        env.devices[0].as_mut().unwrap().authorized = false;
        let req = parse_request_580(&make_req_buf(true, &[(1, 1, &[1])])).unwrap();
        assert_eq!(
            table.submit(&req, &mut env),
            Err(FlipLockError::PermissionDenied)
        );
        env.devices[0].as_mut().unwrap().authorized = true;

        // 3..7. Invalid handle (0, 3), disp_mask out of bounds (2), head_mask 0, head_mask out of bounds (2).
        for (handle, disp_mask, head_mask, expected) in [
            (0, 1, 1, FlipLockError::InvalidDeviceHandle),
            (3, 1, 1, FlipLockError::InvalidDeviceHandle),
            (1, 2, 1, FlipLockError::InvalidDispMask),
            (1, 1, 0, FlipLockError::InvalidHeadMask),
            (1, 1, 2, FlipLockError::InvalidHeadMask),
        ] {
            let r = parse_request_580(&make_req_buf(true, &[(handle, disp_mask, &[head_mask])]))
                .unwrap();
            assert_eq!(table.submit(&r, &mut env), Err(expected));
        }

        // 8. Two handles resolving to the same underlying device.
        let dup = parse_request_580(&make_req_buf(true, &[(1, 1, &[1]), (2, 1, &[1])])).unwrap();
        assert_eq!(
            table.submit(&dup, &mut env),
            Err(FlipLockError::DuplicateDevice)
        );

        // 9. Inactive API head.
        env.devices[0].as_mut().unwrap().disps[0]
            .as_mut()
            .unwrap()
            .api_heads[0]
            .active = false;
        assert_eq!(
            table.submit(&req, &mut env),
            Err(FlipLockError::InactiveHead)
        );
        env.devices[0].as_mut().unwrap().disps[0]
            .as_mut()
            .unwrap()
            .api_heads[0]
            .active = true;

        // 10. Validation precedes busy check (no idle queries issued on validation failure).
        assert!(env.idle_queries.is_empty());

        // 11. Failed / busy channel query rejects and leaves table empty.
        env.idle_result = false;
        assert_eq!(
            table.submit(&req, &mut env),
            Err(FlipLockError::ChannelBusy)
        );
        assert!(table.is_empty());

        // 12. Idle channel enables and stores converted hardware head mask (4).
        env.idle_result = true;
        let out = table.submit(&req, &mut env).unwrap();
        assert_eq!(out.removed_overlapping, 0);
        assert_eq!(out.enabled_lock_group, None);
        let slot = out.saved_slot.unwrap();
        assert_eq!(table.len(), 1);
        assert_eq!(
            table.get(slot).unwrap().members(),
            &[GroupMember {
                disp_id: 0x34_0000,
                hw_head_mask: 4,
            }]
        );

        // 13. Disable with busy overlapping group rejects AND preserves existing node.
        let disable_req = parse_request_580(&make_req_buf(false, &[(1, 1, &[1])])).unwrap();
        env.idle_result = false;
        assert_eq!(
            table.submit(&disable_req, &mut env),
            Err(FlipLockError::ChannelBusy)
        );
        assert_eq!(table.len(), 1);
        assert!(table.get(slot).is_some());

        // 14. Disable with idle channels removes overlapping node.
        env.idle_result = true;
        let dis_out = table.submit(&disable_req, &mut env).unwrap();
        assert_eq!(dis_out.removed_overlapping, 1);
        assert_eq!(dis_out.saved_slot, None);
        assert!(table.is_empty());
    }

    #[test]
    fn visited_displays_outside_mask_are_checked_per_stock() {
        let mut env = MockEnv::single_display_oracle_fixture();
        let dev = env.devices[0].as_mut().unwrap();
        dev.num_disps = 2;
        dev.disps[1] = Some(DisplayView {
            disp_id: 0x35_0000,
            device_id: 0x33_0000,
            api_heads: [
                ApiHeadState {
                    active: true,
                    hw_head_mask: 8,
                },
                ApiHeadState::default(),
                ApiHeadState::default(),
                ApiHeadState::default(),
            ],
            lock_group_id: None,
        });
        let mut table = FlipLockTable::new();

        // Only disp 0 is in disp_mask (0b01), but disp 1 is populated and visited:
        // leaving disp 1's head_mask == 0 fails stock `_nv000779kms`.
        let bad = parse_request_580(&make_req_buf(true, &[(1, 0b01, &[1, 0])])).unwrap();
        assert_eq!(
            table.submit(&bad, &mut env),
            Err(FlipLockError::InvalidHeadMask)
        );

        // Providing a valid active head_mask for disp 1 passes validation while
        // adding only disp 0 (selected by disp_mask) to the saved group.
        let good = parse_request_580(&make_req_buf(true, &[(1, 0b01, &[1, 1])])).unwrap();
        let out = table.submit(&good, &mut env).unwrap();
        assert_eq!(
            table.get(out.saved_slot.unwrap()).unwrap().members(),
            &[GroupMember {
                disp_id: 0x34_0000,
                hw_head_mask: 4,
            }]
        );
    }

    #[test]
    fn multi_member_lock_group_matching_revisit_teardown_and_modeset() {
        let mut env = MockEnv::two_device_fixture(None);
        let mut table = FlipLockTable::new();

        // Request across two devices: dev0 API heads 0+1 -> hw mask 0x1 | 0x4 = 0x5;
        // dev1 API head 0 -> hw mask 0x2. No lock group exists yet, so enable succeeds
        // without enabling a hardware lock group.
        let req =
            parse_request_580(&make_req_buf(true, &[(1, 1, &[0b11]), (2, 1, &[0b01])])).unwrap();
        let out = table.submit(&req, &mut env).unwrap();
        assert_eq!(out.enabled_lock_group, None);
        let slot = out.saved_slot.unwrap();
        assert_eq!(
            table.get(slot).unwrap().members(),
            &[
                GroupMember {
                    disp_id: 0x100,
                    hw_head_mask: 0x5,
                },
                GroupMember {
                    disp_id: 0x200,
                    hw_head_mask: 0x2,
                },
            ]
        );
        assert!(env.enabled_calls.is_empty());

        // Lock group 7 is created later -> `_nv002879kms` revisits and enables it.
        env.devices[0].as_mut().unwrap().disps[0]
            .as_mut()
            .unwrap()
            .lock_group_id = Some(7);
        env.devices[1].as_mut().unwrap().disps[0]
            .as_mut()
            .unwrap()
            .lock_group_id = Some(7);
        env.lock_groups.push((7, std::vec![0x100, 0x200]));
        assert_eq!(table.on_lock_group_created(7, &mut env), 1);
        assert_eq!(table.get(slot).unwrap().active_lock_group(), Some(7));
        assert_eq!(env.enabled_calls.len(), 1);
        assert_eq!(env.enabled_calls[0].0, 7);

        // Teardown of lock group 7 (`_nv002880kms`) disables it while keeping the saved request.
        assert_eq!(table.on_lock_group_teardown(7, &mut env), 1);
        assert_eq!(table.get(slot).unwrap().active_lock_group(), None);
        assert_eq!(env.disabled_calls.len(), 1);
        assert_eq!(table.len(), 1);

        // Re-enable via creation revisit, then modeset on disp 0x100 hw head 0x1 invalidates
        // and disables the overlapping group (`_nv002902kms`).
        assert_eq!(table.on_lock_group_created(7, &mut env), 1);
        assert_eq!(table.on_modeset_invalidate(0x100, 0x1, &mut env), 1);
        assert_eq!(env.disabled_calls.len(), 2);
        assert!(table.is_empty());
    }

    #[test]
    fn overlapping_group_checked_after_candidate_and_preserved_if_busy() {
        let mut env = MockEnv::two_device_fixture(Some(9));
        let mut table = FlipLockTable::new();

        // Save an active 2-member group on (0x100, 0x5) and (0x200, 0x2).
        let req_both =
            parse_request_580(&make_req_buf(true, &[(1, 1, &[0b11]), (2, 1, &[0b01])])).unwrap();
        let out = table.submit(&req_both, &mut env).unwrap();
        assert_eq!(out.enabled_lock_group, Some(9));
        env.idle_queries.clear();

        // New request touches only disp 0x100 (head 0 -> hw mask 0x1), which overlaps the
        // saved group. Mark disp 0x200 busy so candidate (0x100) passes idle check, then
        // overlapping existing group fails idle check on 0x200 -> rejected and preserved!
        env.busy_disp = Some(0x200);
        let req_one = parse_request_580(&make_req_buf(true, &[(1, 1, &[0b01])])).unwrap();
        assert_eq!(
            table.submit(&req_one, &mut env),
            Err(FlipLockError::ChannelBusy)
        );
        // Candidate (0x100, 0x1) was checked BEFORE overlapping group (0x100, 0x5), (0x200, 0x2).
        assert_eq!(
            env.idle_queries,
            std::vec![(0x100, 0x1), (0x100, 0x5), (0x200, 0x2)]
        );
        assert_eq!(table.len(), 1);
        assert!(env.disabled_calls.is_empty());

        // Clear busy -> replacement disables lock group 9, removes old group, saves new 1-member group.
        env.busy_disp = None;
        let replaced = table.submit(&req_one, &mut env).unwrap();
        assert_eq!(replaced.removed_overlapping, 1);
        assert_eq!(replaced.enabled_lock_group, None);
        assert_eq!(env.disabled_calls.len(), 1);
        assert_eq!(table.len(), 1);
    }

    #[test]
    fn capacity_exhaustion_rejected_before_busy_check_and_mutation() {
        let mut env = MockEnv::single_display_oracle_fixture();
        let mut table = FlipLockTable::new();

        // Fill all 32 slots with distinct non-overlapping disp IDs.
        for i in 0..MAX_SAVED_GROUPS {
            let disp_id = 0x1000 + i as u64;
            env.devices[0].as_mut().unwrap().disps[0]
                .as_mut()
                .unwrap()
                .disp_id = disp_id;
            let req = parse_request_580(&make_req_buf(true, &[(1, 1, &[1])])).unwrap();
            table.submit(&req, &mut env).unwrap();
        }
        assert_eq!(table.len(), MAX_SAVED_GROUPS);

        // Next non-overlapping enable fails with OutOfCapacity before idle checks.
        env.idle_queries.clear();
        env.devices[0].as_mut().unwrap().disps[0]
            .as_mut()
            .unwrap()
            .disp_id = 0x9999;
        let req = parse_request_580(&make_req_buf(true, &[(1, 1, &[1])])).unwrap();
        assert_eq!(
            table.submit(&req, &mut env),
            Err(FlipLockError::OutOfCapacity)
        );
        assert!(env.idle_queries.is_empty());
        assert_eq!(table.len(), MAX_SAVED_GROUPS);

        // Repeating an overlapping enable on a full table is allowed once idle:
        // first verify busy rejection preserves all 32 slots intact.
        let last_disp = 0x1000 + (MAX_SAVED_GROUPS - 1) as u64;
        env.devices[0].as_mut().unwrap().disps[0]
            .as_mut()
            .unwrap()
            .disp_id = last_disp;
        env.idle_result = false;
        assert_eq!(
            table.submit(&req, &mut env),
            Err(FlipLockError::ChannelBusy)
        );
        assert_eq!(table.len(), MAX_SAVED_GROUPS);

        // Once idle, the overlapping slot is removed and reused cleanly.
        env.idle_result = true;
        let replaced = table.submit(&req, &mut env).unwrap();
        assert_eq!(replaced.removed_overlapping, 1);
        assert_eq!(replaced.saved_slot, Some(MAX_SAVED_GROUPS - 1));
        assert_eq!(table.len(), MAX_SAVED_GROUPS);
    }

    #[test]
    fn zero_disp_mask_terminates_records_and_disp_teardown_clears_groups() {
        // Record 0 is valid; record 1 has disp_mask == 0; record 2 has an invalid handle 99
        // and non-zero disp_mask — must be ignored because record 1 terminates the list.
        let mut buf = make_req_buf(true, &[(1, 1, &[1])]);
        let rec2 = 4 + 2 * RECORD_BYTES;
        idx::put_u32(&mut buf, rec2, 99);
        idx::put_u32(&mut buf, rec2 + 4, 1);
        idx::put_u32(&mut buf, rec2 + 8, 1);
        let req = parse_request_580(&buf).unwrap();
        assert_eq!(req.len(), 1);
        assert!(!req.is_empty());

        let mut env = MockEnv::two_device_fixture(Some(11));
        let mut table = FlipLockTable::new();
        let req_both =
            parse_request_580(&make_req_buf(true, &[(1, 1, &[0b11]), (2, 1, &[0b01])])).unwrap();
        let out = table.submit(&req_both, &mut env).unwrap();
        assert_eq!(out.enabled_lock_group, Some(11));

        // Tearing down disp 0x200 disables lock group 11 and removes the group.
        assert_eq!(table.on_disp_teardown(0x200, &mut env), 1);
        assert_eq!(env.disabled_calls.len(), 1);
        assert!(table.is_empty());
    }

    #[test]
    fn short_buffer_mismatch_and_member_overflow_are_rejected() {
        assert_eq!(
            parse_request_580(&[0u8; 323]),
            Err(FlipLockError::ShortBuffer)
        );

        // Display back-pointer mismatch (`disp.device_id != dev.device_id`).
        let mut env = MockEnv::single_display_oracle_fixture();
        env.devices[0].as_mut().unwrap().disps[0]
            .as_mut()
            .unwrap()
            .device_id = 0x99_9999;
        let mut table = FlipLockTable::new();
        let req = parse_request_580(&make_req_buf(true, &[(1, 1, &[1])])).unwrap();
        assert_eq!(
            table.submit(&req, &mut env),
            Err(FlipLockError::DisplayDeviceMismatch)
        );

        // Exceeding MAX_GROUP_MEMBERS (8): device 1 has 8 displays, device 2 adds a 9th.
        let mut env2 = MockEnv::two_device_fixture(None);
        let dev0 = env2.devices[0].as_mut().unwrap();
        dev0.num_disps = 8;
        dev0.num_heads = 1;
        for (sd, slot) in dev0.disps.iter_mut().enumerate() {
            let mut d = DisplayView {
                disp_id: 0x100 + sd as u64,
                device_id: 0x10,
                api_heads: [ApiHeadState::default(); MAX_API_HEADS],
                lock_group_id: None,
            };
            d.api_heads[0] = ApiHeadState {
                active: true,
                hw_head_mask: 1,
            };
            *slot = Some(d);
        }
        let req9 = parse_request_580(&make_req_buf(
            true,
            &[(1, 0xff, &[1, 1, 1, 1, 1, 1, 1, 1]), (2, 1, &[1])],
        ))
        .unwrap();
        assert_eq!(
            table.submit(&req9, &mut env2),
            Err(FlipLockError::TooManyMembers)
        );
    }

    #[test]
    fn submit_raw_580_matches_parsed_submit_and_error_ordering() {
        let mut env = MockEnv::two_device_fixture(Some(9));
        let mut table = FlipLockTable::new();

        // Short buffer and empty list are rejected before any idle query.
        assert_eq!(
            table.submit_raw_580(&[0u8; 323], &mut env),
            Err(FlipLockError::ShortBuffer)
        );
        assert_eq!(
            table.submit_raw_580(&make_req_buf(true, &[]), &mut env),
            Err(FlipLockError::EmptyList)
        );
        assert!(env.idle_queries.is_empty());

        // Multi-device enable matches lock group 9 via raw 324-byte buffer.
        let enable_buf = make_req_buf(true, &[(1, 1, &[1]), (2, 1, &[1])]);
        let out = table.submit_raw_580(&enable_buf, &mut env).unwrap();
        assert_eq!(
            out,
            SubmitOutcome {
                removed_overlapping: 0,
                saved_slot: Some(0),
                enabled_lock_group: Some(9),
            }
        );
        assert_eq!(table.len(), 1);
        assert_eq!(env.enabled_calls.len(), 1);

        // Disable via raw 324-byte buffer disables lock group 9 and removes slot 0.
        let disable_buf = make_req_buf(false, &[(1, 1, &[1])]);
        let dis = table.submit_raw_580(&disable_buf, &mut env).unwrap();
        assert_eq!(
            dis,
            SubmitOutcome {
                removed_overlapping: 1,
                saved_slot: None,
                enabled_lock_group: None,
            }
        );
        assert!(table.is_empty());
        assert_eq!(env.disabled_calls.len(), 1);
    }

    #[test]
    fn init_in_place_and_oversized_request_count_are_safe() {
        let mut env = MockEnv::two_device_fixture(Some(17));
        let mut table = FlipLockTable::EMPTY;
        assert_eq!(table.init_in_place(&mut env), 0);
        assert!(env.disabled_calls.is_empty());
        assert!(table.is_empty());
        assert_eq!(table.len(), 0);
        for slot in 0..MAX_SAVED_GROUPS {
            assert!(table.get(slot).is_none());
        }

        let buf = make_req_buf(true, &[(1, 1, &[1]), (2, 1, &[1])]);
        let out = table.submit_raw_580(&buf, &mut env).unwrap();
        assert_eq!(out.saved_slot, Some(0));
        assert_eq!(out.enabled_lock_group, Some(17));
        assert_eq!(table.len(), 1);

        // In-place reset disables active lock group 17 before clearing slots.
        assert_eq!(table.init_in_place(&mut env), 1);
        assert_eq!(env.disabled_calls.len(), 1);
        assert_eq!(env.disabled_calls[0].0, 17);
        assert!(table.is_empty());
        assert!(table.get(0).is_none());
        // A later teardown finds no stale active entry and issues no duplicate disable.
        assert_eq!(table.on_lock_group_teardown(17, &mut env), 0);
        assert_eq!(env.disabled_calls.len(), 1);

        // Defensive check: even an internally forged oversized count never panics.
        let mut forged = parse_request_580(&buf).unwrap();
        forged.count = MAX_RECORDS + 1;
        assert_eq!(forged.active_records().len(), MAX_RECORDS);
        assert_eq!(
            table.submit(&forged, &mut env),
            Err(FlipLockError::TooManyMembers)
        );
    }
}
