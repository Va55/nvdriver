//! Clean-room `#![no_std]` NVKMS 580.178.04 stateful display backend:
//! - Permissions (`GRANT` / `ACQUIRE` / `REVOKE_PERMISSIONS`, cmds 40–42)
//! - Deferred Request FIFOs (`REGISTER` / `UNREGISTER_DEFERRED_REQUEST_FIFO`, cmds 44–45)
//! - Swap-Group lifecycle, membership, clip list & cross-fd sharing (cmds 46–53)
//! - Dpy & Disp Attributes (`SET` / `GET` / `GET_VALID_VALUES`, cmds 22–27)
//! - Vblank Sync Objects and Mux (cmds 54–59); vblank semaphore controls live in C
//! - Per-file Event Queue & Unicast Event State (cmds 32–34)

use super::{EBUSY, EINVAL, ENOSPC, EOPNOTSUPP, EPERM, MAX_HEADS_PER_DISP, MAX_RM_DEVICES};

/// Stock 580.178.04 `NvKmsPermissionsType` values (`nvkms-api.h` / `nvidia-drm-ioctl.h`):
/// `1 = FLIPPING`, `2 = MODESET`, `3 = SUB_OWNER`.
pub const PERM_TYPE_FLIPPING: u32 = 1;
pub const PERM_TYPE_MODESET: u32 = 2;
pub const PERM_TYPE_SUB_OWNERSHIP: u32 = 3;
/// Valid bitmask in `REVOKE_PERMISSIONS` (`(1<<1)|(1<<2)|(1<<3) = 0x0e`, verified from `_nv000747kms`).
pub const PERM_REVOKE_VALID_MASK: u32 = (1 << 1) | (1 << 2) | (1 << 3);

pub const MAX_PERM_GRANTS: usize = 32;
pub const MAX_PERM_ACQUIRES: usize = 64;
pub const MAX_DEFERRED_FIFOS: usize = 64;
pub const MAX_SWAP_GROUPS: usize = 32;
pub const MAX_SWAP_GROUP_GRANTS: usize = 32;
pub const MAX_SWAP_GROUP_ACQUIRES: usize = 64;
pub const MAX_SWAP_GROUP_MEMBERS: usize = 64;
pub const MAX_VBLANK_SYNC_OBJS: usize = 32;
pub const MAX_DPY_ATTR_ID: u32 = 34; // 0x22 verified from `_nv002969kms`
pub const MAX_DISP_ATTR_ID: u32 = 8;
pub const MAX_EVENTS_PER_QUEUE: usize = 16;

/// Valid NVKMS event interest bitmask (`bits 0..=5`, matching `enum NvKmsEventType` of 580).
pub const NVKMS_EVENT_INTEREST_VALID_MASK: u32 = 0x3f;
/// Since 615 also bit 6, DPY_CONTENT_PROTECTION_CHANGED. Bit 7, DPY_CP_TOPOLOGY_CHANGED, is refused to
/// user space (`NVKMS_USER_SPACE_DISALLOWED_EVENTS_MASK`, 615.71.09 `nvkms.c:79`). Neither is ever sent here.
pub const NVKMS_EVENT_INTEREST_VALID_MASK_615: u32 = 0x7f;

// =========================================================================
// Permissions Registry (cmds 40, 41, 42 + DRM GRANT/REVOKE_PERMISSIONS)
// =========================================================================

/// Exact size of the 580.178.04 `NvKmsPermissions` union payload following the `type` u32
/// (`sizeof(NvKmsPermissions) = 132 = 4 + 128`).
pub const PERM_PAYLOAD_BYTES: usize = 128;

fn payload_is_zero(p: &[u8; PERM_PAYLOAD_BYTES]) -> bool {
    let mut acc = 0u8;
    let mut i = 0;
    while i < PERM_PAYLOAD_BYTES {
        acc |= p[i];
        i += 1;
    }
    acc == 0
}

fn copy_payload(dst: &mut [u8; PERM_PAYLOAD_BYTES], src: &[u8; PERM_PAYLOAD_BYTES]) {
    crate::le::idx::copy(dst, src);
}

fn subtract_payload_with_change(
    dst: &mut [u8; PERM_PAYLOAD_BYTES],
    mask: &[u8; PERM_PAYLOAD_BYTES],
) -> (bool, bool) {
    let mut rem = 0u8;
    let mut changed = false;
    let mut i = 0;
    while i < PERM_PAYLOAD_BYTES {
        let prev = dst[i];
        let v = prev & !mask[i];
        dst[i] = v;
        changed |= v != prev;
        rem |= v;
        i += 1;
    }
    (rem == 0, changed)
}

fn subtract_payload(dst: &mut [u8; PERM_PAYLOAD_BYTES], mask: &[u8; PERM_PAYLOAD_BYTES]) -> bool {
    subtract_payload_with_change(dst, mask).0
}

fn display_mask_slots(perm_type: u32) -> usize {
    if perm_type == PERM_TYPE_MODESET {
        PERM_PAYLOAD_BYTES / 4
    } else {
        1
    }
}

fn subtract_dpy_mask_with_change(
    perm_type: u32,
    payload: &mut [u8; PERM_PAYLOAD_BYTES],
    dpy_mask: u32,
) -> (bool, bool) {
    let b0 = (dpy_mask & 0xff) as u8;
    let b1 = ((dpy_mask >> 8) & 0xff) as u8;
    let b2 = ((dpy_mask >> 16) & 0xff) as u8;
    let b3 = ((dpy_mask >> 24) & 0xff) as u8;
    let slots = display_mask_slots(perm_type);
    let mut changed = false;
    let mut slot = 0;
    while slot < slots {
        let off = slot * 4;
        let (p0, p1, p2, p3) = (
            payload[off],
            payload[off + 1],
            payload[off + 2],
            payload[off + 3],
        );
        payload[off] = p0 & !b0;
        payload[off + 1] = p1 & !b1;
        payload[off + 2] = p2 & !b2;
        payload[off + 3] = p3 & !b3;
        changed |= payload[off] != p0
            || payload[off + 1] != p1
            || payload[off + 2] != p2
            || payload[off + 3] != p3;
        slot += 1;
    }
    (payload_is_zero(payload), changed)
}

fn sub_scope(payload: &[u8; PERM_PAYLOAD_BYTES], cap: u32) -> u32 {
    if payload_is_zero(payload) {
        cap
    } else {
        crate::le::idx::u32(payload, 0) & cap
    }
}

// Return (empty, changed). A zero SUB_OWNERSHIP payload denotes the entire cap.
// A nonzero payload narrowed to zero must never turn into that wildcard.
// FLIPPING payloads store per-head layerMask bytes (not display bitmasks), so
// display revocations always narrow `cap` (`dpy_scope_mask`) without mutating payload.
fn narrow_display_rights(
    kind: u32,
    payload: &mut [u8; PERM_PAYLOAD_BYTES],
    cap: &mut u32,
    removed: u32,
    cascade: bool,
) -> (bool, bool) {
    let old = *cap;
    let wildcard = kind == PERM_TYPE_SUB_OWNERSHIP && payload_is_zero(payload);
    if cascade || wildcard || kind == PERM_TYPE_FLIPPING {
        *cap &= !removed;
    }
    if wildcard || kind == PERM_TYPE_FLIPPING {
        return (*cap == 0, old != *cap);
    }
    let (empty, changed) = subtract_dpy_mask_with_change(kind, payload, removed);
    (
        empty || *cap == 0 || (kind == PERM_TYPE_SUB_OWNERSHIP && sub_scope(payload, *cap) == 0),
        changed,
    )
}

#[derive(Debug, Clone, Copy)]
struct PermGrantEntry {
    in_use: bool,
    /// True while an `acquire()` has copied out this grant and is waiting for
    /// userspace reply copyout to commit or roll back; keeps the slot reserved.
    pending_commit: bool,
    /// Unique token binding this reservation to the single in-flight acquire call.
    pending_token: u64,
    grant_file_id: u64,
    owner_file_id: u64,
    owner_device_handle: u32,
    rm_device_id: u32,
    perm_type: u32,
    /// True when this grant was issued solely under delegated `SUB_OWNERSHIP` authority
    /// (as opposed to exclusive device ownership or DRM master).
    from_sub_owner: bool,
    /// Display scope mask allowed for this grant (`u32::MAX` for full owner authority).
    dpy_scope_mask: u32,
    payload: [u8; PERM_PAYLOAD_BYTES],
}

#[derive(Debug, Clone, Copy)]
struct PermAcquireEntry {
    in_use: bool,
    /// True until `commit_acquire` runs after userspace reply copyout succeeds;
    /// keeps tentative authority hidden from `has_permission` and uniquely identifies
    /// the in-flight acquisition for commit/rollback.
    pending_commit: bool,
    /// Unique token matching the reserved grant row for this in-flight acquire call.
    pending_token: u64,
    acquirer_file_id: u64,
    acquirer_device_handle: u32,
    owner_file_id: u64,
    owner_device_handle: u32,
    grant_file_id: u64,
    rm_device_id: u32,
    perm_type: u32,
    /// True when this acquisition derives from a `SUB_OWNERSHIP`-delegated grant.
    from_sub_owner: bool,
    /// Effective display scope mask surviving any parent `SUB_OWNERSHIP` revocations.
    dpy_scope_mask: u32,
    payload: [u8; PERM_PAYLOAD_BYTES],
}

impl PermAcquireEntry {
    fn committed_sub_scope(&self, file: u64, device: u32) -> Option<u32> {
        (self.in_use
            && !self.pending_commit
            && self.acquirer_file_id == file
            && self.rm_device_id == device
            && self.perm_type == PERM_TYPE_SUB_OWNERSHIP)
            .then(|| sub_scope(&self.payload, self.dpy_scope_mask))
    }
}

pub struct PermissionTable {
    next_pending_token: u64,
    grants: [PermGrantEntry; MAX_PERM_GRANTS],
    acquires: [PermAcquireEntry; MAX_PERM_ACQUIRES],
}

impl Default for PermissionTable {
    fn default() -> Self {
        Self::new()
    }
}

impl PermissionTable {
    pub const fn new() -> Self {
        Self {
            next_pending_token: 1,
            grants: [PermGrantEntry {
                in_use: false,
                pending_commit: false,
                pending_token: 0,
                grant_file_id: 0,
                owner_file_id: 0,
                owner_device_handle: 0,
                rm_device_id: 0,
                perm_type: 0,
                from_sub_owner: false,
                dpy_scope_mask: u32::MAX,
                payload: [0u8; PERM_PAYLOAD_BYTES],
            }; MAX_PERM_GRANTS],
            acquires: [PermAcquireEntry {
                in_use: false,
                pending_commit: false,
                pending_token: 0,
                acquirer_file_id: 0,
                acquirer_device_handle: 0,
                owner_file_id: 0,
                owner_device_handle: 0,
                grant_file_id: 0,
                rm_device_id: 0,
                perm_type: 0,
                from_sub_owner: false,
                dpy_scope_mask: u32::MAX,
                payload: [0u8; PERM_PAYLOAD_BYTES],
            }; MAX_PERM_ACQUIRES],
        }
    }

    fn alloc_pending_token(&mut self) -> u64 {
        let tok = self.next_pending_token;
        self.next_pending_token = self.next_pending_token.wrapping_add(1);
        if self.next_pending_token == 0 {
            self.next_pending_token = 1;
        }
        tok
    }

    pub fn grant(
        &mut self,
        owner_file_id: u64,
        owner_device_handle: u32,
        rm_device_id: u32,
        grant_file_id: u64,
        perm_type: u32,
        payload: &[u8; PERM_PAYLOAD_BYTES],
    ) -> Result<(), i32> {
        let from_sub_owner = self
            .sub_owner_dpy_scope(owner_file_id, rm_device_id)
            .is_some();
        self.grant_with_authority(
            owner_file_id,
            owner_device_handle,
            rm_device_id,
            grant_file_id,
            perm_type,
            payload,
            from_sub_owner,
        )
    }

    pub fn grant_with_authority(
        &mut self,
        owner_file_id: u64,
        owner_device_handle: u32,
        rm_device_id: u32,
        grant_file_id: u64,
        perm_type: u32,
        payload: &[u8; PERM_PAYLOAD_BYTES],
        from_sub_owner: bool,
    ) -> Result<(), i32> {
        if owner_file_id == 0
            || owner_device_handle == 0
            || rm_device_id >= MAX_RM_DEVICES
            || grant_file_id == 0
            || grant_file_id == owner_file_id
        {
            return Err(EINVAL);
        }
        if !(PERM_TYPE_FLIPPING..=PERM_TYPE_SUB_OWNERSHIP).contains(&perm_type) {
            return Err(EINVAL);
        }
        // Only when delegating via SUB_OWNERSHIP authority (not exclusive device ownership),
        // grants are bounded to the sub-owner's committed display scope.
        let grant_dpy_scope = if from_sub_owner {
            let allowed_dpy = self
                .sub_owner_dpy_scope(owner_file_id, rm_device_id)
                .ok_or(EPERM)?;
            if allowed_dpy == 0
                || (perm_type == PERM_TYPE_SUB_OWNERSHIP && sub_scope(payload, allowed_dpy) == 0)
            {
                return Err(EPERM);
            }
            // Acquire copies the original payload. No display bit outside the
            // delegation cap may be advertised, even in a partly valid mask.
            if matches!(perm_type, PERM_TYPE_MODESET | PERM_TYPE_SUB_OWNERSHIP)
                && allowed_dpy != u32::MAX
            {
                let slots = display_mask_slots(perm_type);
                let mut slot = 0;
                while slot < slots {
                    if (crate::le::idx::u32(payload, slot * 4) & !allowed_dpy) != 0 {
                        return Err(EPERM);
                    }
                    slot += 1;
                }
            }
            allowed_dpy
        } else {
            u32::MAX
        };
        let mut free_idx = None;
        for (idx, g) in self.grants.iter().enumerate() {
            if g.in_use && g.grant_file_id == grant_file_id {
                return Err(EINVAL);
            }
            if !g.in_use && free_idx.is_none() {
                free_idx = Some(idx);
            }
        }
        let idx = free_idx.ok_or(ENOSPC)?;
        let g = &mut self.grants[idx];
        g.in_use = true;
        g.pending_commit = false;
        g.pending_token = 0;
        g.grant_file_id = grant_file_id;
        g.owner_file_id = owner_file_id;
        g.owner_device_handle = owner_device_handle;
        g.rm_device_id = rm_device_id;
        g.perm_type = perm_type;
        g.from_sub_owner = from_sub_owner;
        g.dpy_scope_mask = grant_dpy_scope;
        copy_payload(&mut g.payload, payload);
        Ok(())
    }

    pub fn grant_rm_device(&self, grant_file_id: u64) -> Result<u32, i32> {
        if grant_file_id == 0 {
            return Err(EINVAL);
        }
        for g in &self.grants {
            if g.in_use && !g.pending_commit && g.grant_file_id == grant_file_id {
                return Ok(g.rm_device_id);
            }
        }
        Err(EINVAL)
    }

    pub fn acquire(
        &mut self,
        acquirer_file_id: u64,
        acquirer_device_handle: u32,
        acquirer_rm_device_id: u32,
        grant_file_id: u64,
        out_payload: &mut [u8; PERM_PAYLOAD_BYTES],
    ) -> Result<(u32, u64), i32> {
        if acquirer_file_id == 0 || acquirer_device_handle == 0 || grant_file_id == 0 {
            return Err(EINVAL);
        }
        let mut grant_idx = None;
        for (idx, g) in self.grants.iter().enumerate() {
            if g.in_use && !g.pending_commit && g.grant_file_id == grant_file_id {
                if g.rm_device_id != acquirer_rm_device_id {
                    return Err(EINVAL);
                }
                grant_idx = Some(idx);
                break;
            }
        }
        let gi = grant_idx.ok_or(EINVAL)?;

        let mut free_idx = None;
        for (idx, a) in self.acquires.iter().enumerate() {
            if !a.in_use && free_idx.is_none() {
                free_idx = Some(idx);
            }
        }
        let ai = free_idx.ok_or(ENOSPC)?;
        let tok = self.alloc_pending_token();
        let g = &mut self.grants[gi];
        let a = &mut self.acquires[ai];
        a.in_use = true;
        a.pending_commit = true;
        a.pending_token = tok;
        a.acquirer_file_id = acquirer_file_id;
        a.acquirer_device_handle = acquirer_device_handle;
        a.owner_file_id = g.owner_file_id;
        a.owner_device_handle = g.owner_device_handle;
        a.grant_file_id = g.grant_file_id;
        a.rm_device_id = g.rm_device_id;
        a.perm_type = g.perm_type;
        a.from_sub_owner = g.from_sub_owner;
        a.dpy_scope_mask = g.dpy_scope_mask;
        copy_payload(&mut a.payload, &g.payload);
        copy_payload(out_payload, &g.payload);
        if g.perm_type == PERM_TYPE_SUB_OWNERSHIP && g.dpy_scope_mask != u32::MAX {
            crate::le::idx::put_u32(out_payload, 0, sub_scope(&g.payload, g.dpy_scope_mask));
        }
        // Reserve the grant slot until reply copyout commits or rolls back.
        g.pending_commit = true;
        g.pending_token = tok;
        Ok((g.perm_type, tok))
    }

    /// Finalizes `ACQUIRE_PERMISSIONS` after reply copyout succeeds: publishes ONLY the
    /// tentative acquired permission row matching `(grant_file_id, pending_token)` and
    /// consumes the reserved one-shot grant slot only when that acquisition is still live
    /// (if a concurrent `FREE_DEVICE` or parent revoke already removed the tentative row,
    /// un-reserve and return `false` so the ioctl reports cancellation instead of success).
    pub fn commit_acquire(&mut self, grant_file_id: u64, pending_token: u64) -> bool {
        let mut found_acq = false;
        for a in &mut self.acquires {
            if a.in_use
                && a.pending_commit
                && a.grant_file_id == grant_file_id
                && a.pending_token == pending_token
            {
                a.pending_commit = false;
                a.pending_token = 0;
                found_acq = true;
                break;
            }
        }
        for g in &mut self.grants {
            if g.in_use
                && g.pending_commit
                && g.grant_file_id == grant_file_id
                && g.pending_token == pending_token
            {
                if found_acq {
                    g.in_use = false;
                }
                g.pending_commit = false;
                g.pending_token = 0;
                break;
            }
        }
        found_acq
    }

    /// Transactional rollback for `ACQUIRE_PERMISSIONS` if reply copyout faults:
    /// removes ONLY the tentative acquired row matching `pending_token` and un-reserves
    /// ONLY its matching grant slot (never touching newer acquisitions or revoked rights).
    pub fn rollback_acquire(
        &mut self,
        acquirer_file_id: u64,
        acquirer_device_handle: u32,
        grant_file_id: u64,
        pending_token: u64,
    ) {
        for a in &mut self.acquires {
            if a.in_use
                && a.pending_commit
                && a.pending_token == pending_token
                && a.acquirer_file_id == acquirer_file_id
                && a.acquirer_device_handle == acquirer_device_handle
                && a.grant_file_id == grant_file_id
            {
                a.in_use = false;
                a.pending_commit = false;
                a.pending_token = 0;
                break;
            }
        }
        for g in &mut self.grants {
            if g.in_use
                && g.pending_commit
                && g.grant_file_id == grant_file_id
                && g.pending_token == pending_token
            {
                g.pending_commit = false;
                g.pending_token = 0;
                break;
            }
        }
    }

    /// Selective revocation for `REVOKE_PERMISSIONS` when `typeMask == 0` (explicit
    /// `NvKmsPermissions` record matching stock 580 `RevokePermissionsSet`):
    /// only FLIPPING (1) and MODESET (2) are accepted for explicit subtraction;
    /// SUB_OWNER (3) is rejected with `EINVAL` without mutating state.
    pub fn revoke_explicit(
        &mut self,
        owner_file_id: u64,
        rm_device_id: u32,
        perm_type: u32,
        revoke_payload: &[u8; PERM_PAYLOAD_BYTES],
    ) -> Result<(), i32> {
        if owner_file_id == 0
            || rm_device_id >= MAX_RM_DEVICES
            || (perm_type != PERM_TYPE_FLIPPING && perm_type != PERM_TYPE_MODESET)
        {
            return Err(EINVAL);
        }
        if payload_is_zero(revoke_payload) {
            return Ok(());
        }
        // Apply subtraction to both open and pending_commit reserved grants so rollback
        // cannot restore explicitly revoked rights.
        for g in &mut self.grants {
            if g.in_use
                && g.owner_file_id == owner_file_id
                && g.rm_device_id == rm_device_id
                && g.perm_type == perm_type
                && subtract_payload(&mut g.payload, revoke_payload)
            {
                g.in_use = false;
                g.pending_commit = false;
            }
        }
        for a in &mut self.acquires {
            if a.in_use
                && a.owner_file_id == owner_file_id
                && a.rm_device_id == rm_device_id
                && a.perm_type == perm_type
            {
                let (empty, changed) = subtract_payload_with_change(&mut a.payload, revoke_payload);
                if empty || (a.pending_commit && changed) {
                    a.in_use = false;
                    a.pending_commit = false;
                }
            }
        }
        Ok(())
    }

    /// Returns the union display mask held by `file_id` via committed `SUB_OWNERSHIP` acquires
    /// on `rm_device_id` (`Some(u32::MAX)` for device-wide sub-ownership, `None` if not a sub-owner).
    fn sub_owner_dpy_scope(&self, file_id: u64, rm_device_id: u32) -> Option<u32> {
        self.acquires
            .iter()
            .filter_map(|a| a.committed_sub_scope(file_id, rm_device_id))
            .reduce(|mask, scope| mask | scope)
    }

    // Walk each display back to an exclusive grant. The 64-bit visited set
    // bounds cycles without a kernel-stack array or a memset libcall.
    #[inline(never)]
    fn rooted_scope(&self, file: u64, device: u32) -> u32 {
        let mut candidates = self.sub_owner_dpy_scope(file, device).unwrap_or(0);
        let mut result = 0;
        while candidates != 0 {
            let bit = 1u32 << candidates.trailing_zeros();
            candidates &= candidates - 1;
            let mut visited = 0u64;
            let mut pending = 0u64;
            let mut current = file;
            'search: loop {
                for (i, a) in self.acquires.iter().enumerate() {
                    let row = 1u64 << i;
                    if visited & row != 0
                        || a.committed_sub_scope(current, device).unwrap_or(0) & bit == 0
                    {
                        continue;
                    }
                    if !a.from_sub_owner {
                        result |= bit;
                        break 'search;
                    }
                    visited |= row;
                    pending |= row;
                }
                if pending == 0 {
                    break;
                }
                current = self.acquires[pending.trailing_zeros() as usize].owner_file_id;
                pending &= pending - 1;
            }
        }
        result
    }

    fn cascade_sub_owner_revoke(
        &mut self,
        sub_owner_file_id: u64,
        rm_device_id: u32,
        removed_scope: u32,
    ) {
        let mut pending_bits: u64 = 0;
        let mut curr_sub = sub_owner_file_id;
        let mut curr_removed = removed_scope;
        loop {
            let remaining_scope = self.rooted_scope(curr_sub, rm_device_id);
            let clear_all = remaining_scope == 0;
            let lost_dpy_mask = curr_removed & !remaining_scope;
            if clear_all || lost_dpy_mask != 0 {
                for g in &mut self.grants {
                    if g.in_use
                        && g.from_sub_owner
                        && g.owner_file_id == curr_sub
                        && g.rm_device_id == rm_device_id
                        && (PERM_TYPE_FLIPPING..=PERM_TYPE_SUB_OWNERSHIP).contains(&g.perm_type)
                    {
                        if clear_all
                            || narrow_display_rights(
                                g.perm_type,
                                &mut g.payload,
                                &mut g.dpy_scope_mask,
                                lost_dpy_mask,
                                true,
                            )
                            .0
                        {
                            g.in_use = false;
                            g.pending_commit = false;
                        }
                    }
                }
                let mut i = 0usize;
                while i < MAX_PERM_ACQUIRES {
                    let a = &mut self.acquires[i];
                    if a.in_use
                        && a.from_sub_owner
                        && a.owner_file_id == curr_sub
                        && a.rm_device_id == rm_device_id
                        && (PERM_TYPE_FLIPPING..=PERM_TYPE_SUB_OWNERSHIP).contains(&a.perm_type)
                    {
                        let was_committed_sub =
                            a.perm_type == PERM_TYPE_SUB_OWNERSHIP && !a.pending_commit;
                        let prev_effective = sub_scope(&a.payload, a.dpy_scope_mask);
                        let enqueue_child = if clear_all {
                            a.in_use = false;
                            a.pending_commit = false;
                            was_committed_sub
                        } else {
                            let (empty_after, narrowed) = narrow_display_rights(
                                a.perm_type,
                                &mut a.payload,
                                &mut a.dpy_scope_mask,
                                lost_dpy_mask,
                                true,
                            );
                            if empty_after || (a.pending_commit && narrowed) {
                                a.in_use = false;
                                a.pending_commit = false;
                            }
                            was_committed_sub && (prev_effective & lost_dpy_mask) != 0
                        };
                        if enqueue_child {
                            pending_bits |= 1u64 << i;
                        }
                    }
                    i += 1;
                }
            }
            if pending_bits == 0 {
                break;
            }
            let next_idx = pending_bits.trailing_zeros() as usize;
            pending_bits &= pending_bits - 1;
            curr_sub = self.acquires[next_idx].acquirer_file_id;
            curr_removed = u32::MAX;
        }
    }

    pub fn revoke(
        &mut self,
        owner_file_id: u64,
        rm_device_id: u32,
        type_mask: u32,
        dpy_mask: u32,
    ) -> Result<(), i32> {
        if owner_file_id == 0 || rm_device_id >= MAX_RM_DEVICES {
            return Err(EINVAL);
        }
        if type_mask == 0 || (type_mask & !PERM_REVOKE_VALID_MASK) != 0 {
            return Err(EINVAL);
        }
        for g in &mut self.grants {
            if g.in_use
                && g.owner_file_id == owner_file_id
                && g.rm_device_id == rm_device_id
                && ((type_mask & (1u32 << g.perm_type)) != 0)
            {
                if dpy_mask == 0
                    || narrow_display_rights(
                        g.perm_type,
                        &mut g.payload,
                        &mut g.dpy_scope_mask,
                        dpy_mask,
                        false,
                    )
                    .0
                {
                    g.in_use = false;
                    g.pending_commit = false;
                }
            }
        }
        let mut affected_sub_bits = 0u64;
        let mut sub_removed_all_bits = 0u64;
        let mut i = 0usize;
        while i < MAX_PERM_ACQUIRES {
            let a = &mut self.acquires[i];
            if a.in_use
                && a.owner_file_id == owner_file_id
                && a.rm_device_id == rm_device_id
                && ((type_mask & (1u32 << a.perm_type)) != 0)
            {
                if a.perm_type == PERM_TYPE_SUB_OWNERSHIP && !a.pending_commit {
                    affected_sub_bits |= 1u64 << i;
                    if dpy_mask == 0 && payload_is_zero(&a.payload) {
                        sub_removed_all_bits |= 1u64 << i;
                    }
                }
                let clear_row = if dpy_mask == 0 {
                    true
                } else {
                    let (empty, narrowed) = narrow_display_rights(
                        a.perm_type,
                        &mut a.payload,
                        &mut a.dpy_scope_mask,
                        dpy_mask,
                        false,
                    );
                    empty || (a.pending_commit && narrowed)
                };
                if clear_row {
                    a.in_use = false;
                    a.pending_commit = false;
                }
            }
            i += 1;
        }
        while affected_sub_bits != 0 {
            let idx = affected_sub_bits.trailing_zeros() as usize;
            affected_sub_bits &= affected_sub_bits - 1;
            let sub_file = self.acquires[idx].acquirer_file_id;
            let removed_scope = if (sub_removed_all_bits & (1u64 << idx)) != 0 {
                u32::MAX
            } else if dpy_mask == 0 {
                crate::le::idx::u32(&self.acquires[idx].payload, 0)
            } else {
                dpy_mask
            };
            self.cascade_sub_owner_revoke(sub_file, rm_device_id, removed_scope);
        }
        Ok(())
    }

    pub fn has_permission(&self, file_id: u64, rm_device_id: u32, perm_type: u32) -> bool {
        for a in &self.acquires {
            if a.in_use
                && !a.pending_commit
                && a.acquirer_file_id == file_id
                && a.rm_device_id == rm_device_id
                && a.perm_type == perm_type
            {
                return true;
            }
        }
        false
    }

    fn effective_acquire_dpy_scope(&self, a: &PermAcquireEntry, rm_device_id: u32) -> u32 {
        if a.from_sub_owner {
            a.dpy_scope_mask
                & self
                    .sub_owner_dpy_scope(a.owner_file_id, rm_device_id)
                    .unwrap_or(0)
        } else {
            a.dpy_scope_mask
        }
    }

    /// Checks whether `file_id` holds layer/head-scoped permissions on `(disp_idx, head)` for
    /// `rm_device_id`, honoring `SUB_OWNERSHIP` (device-wide or matching `head_dpy_mask`),
    /// `MODESET` (`disp[disp_idx].head[head].dpyIdList` matching `head_dpy_mask`), and
    /// accumulated `FLIPPING` (`disp[disp_idx].head[head].layerMask` covering `required_layers`).
    pub fn has_head_layer_permission(
        &self,
        file_id: u64,
        rm_device_id: u32,
        disp_idx: u32,
        head: u32,
        head_dpy_mask: u32,
        required_layers: u8,
    ) -> bool {
        const PERM_DISPS: u32 = 8;
        const PERM_HEADS_PER_DISP: u32 = (PERM_PAYLOAD_BYTES / 4 / PERM_DISPS as usize) as u32;
        if file_id == 0
            || rm_device_id >= MAX_RM_DEVICES
            || disp_idx >= PERM_DISPS
            || head >= PERM_HEADS_PER_DISP
        {
            return false;
        }
        let slot = (disp_idx * PERM_HEADS_PER_DISP + head) as usize;
        let mut granted_layers = 0u8;
        for a in &self.acquires {
            if !a.in_use
                || a.pending_commit
                || a.acquirer_file_id != file_id
                || a.rm_device_id != rm_device_id
            {
                continue;
            }
            match a.perm_type {
                PERM_TYPE_SUB_OWNERSHIP => {
                    if payload_is_zero(&a.payload) && a.dpy_scope_mask == u32::MAX {
                        return true;
                    }
                    let dpy_bits = sub_scope(&a.payload, a.dpy_scope_mask);
                    if head_dpy_mask != 0 && (dpy_bits & head_dpy_mask) != 0 {
                        return true;
                    }
                }
                PERM_TYPE_MODESET => {
                    let dpy_bits = crate::le::idx::u32(&a.payload, slot * 4)
                        & self.effective_acquire_dpy_scope(a, rm_device_id);
                    if head_dpy_mask != 0 && (dpy_bits & head_dpy_mask) != 0 {
                        return true;
                    }
                }
                PERM_TYPE_FLIPPING => {
                    let allowed_dpy = self.effective_acquire_dpy_scope(a, rm_device_id);
                    if allowed_dpy == 0
                        || (allowed_dpy != u32::MAX && (allowed_dpy & head_dpy_mask) == 0)
                    {
                        continue;
                    }
                    granted_layers |= a.payload[slot];
                    if required_layers != 0 && (granted_layers & required_layers) == required_layers
                    {
                        return true;
                    }
                }
                _ => {}
            }
        }
        false
    }

    fn clear_acquires_and_cascade(&mut self, mut pred: impl FnMut(&PermAcquireEntry) -> bool) {
        let mut cleared_sub_bits = 0u64;
        let mut i = 0usize;
        while i < MAX_PERM_ACQUIRES {
            let a = &mut self.acquires[i];
            if a.in_use && pred(a) {
                if a.perm_type == PERM_TYPE_SUB_OWNERSHIP && !a.pending_commit {
                    cleared_sub_bits |= 1u64 << i;
                }
                a.in_use = false;
                a.pending_commit = false;
            }
            i += 1;
        }
        while cleared_sub_bits != 0 {
            let idx = cleared_sub_bits.trailing_zeros() as usize;
            cleared_sub_bits &= cleared_sub_bits - 1;
            let sub_file = self.acquires[idx].acquirer_file_id;
            let rm_dev = self.acquires[idx].rm_device_id;
            let removed_scope = sub_scope(&self.acquires[idx].payload, u32::MAX);
            self.cascade_sub_owner_revoke(sub_file, rm_dev, removed_scope);
        }
    }

    pub fn release_device(&mut self, file_id: u64, device_handle: u32) {
        for g in &mut self.grants {
            if g.in_use && g.owner_file_id == file_id && g.owner_device_handle == device_handle {
                g.in_use = false;
                g.pending_commit = false;
            }
        }
        self.clear_acquires_and_cascade(|a| {
            (a.acquirer_file_id == file_id && a.acquirer_device_handle == device_handle)
                || (a.owner_file_id == file_id && a.owner_device_handle == device_handle)
        });
    }

    pub fn release_file(&mut self, file_id: u64) {
        for g in &mut self.grants {
            if g.in_use && (g.owner_file_id == file_id || g.grant_file_id == file_id) {
                g.in_use = false;
                g.pending_commit = false;
            }
        }
        self.clear_acquires_and_cascade(|a| {
            a.acquirer_file_id == file_id || a.owner_file_id == file_id
        });
    }
}

// =========================================================================
// Deferred Request FIFO Registry (cmds 44, 45)
// =========================================================================

#[derive(Debug, Clone, Copy, Default)]
struct DeferredFifoEntry {
    in_use: bool,
    file_id: u64,
    device_handle: u32,
    surface_handle: u32,
    fifo_handle: u32,
}

pub struct DeferredFifoRegistry {
    entries: [DeferredFifoEntry; MAX_DEFERRED_FIFOS],
}

impl Default for DeferredFifoRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl DeferredFifoRegistry {
    pub const fn new() -> Self {
        Self {
            entries: [DeferredFifoEntry {
                in_use: false,
                file_id: 0,
                device_handle: 0,
                surface_handle: 0,
                fifo_handle: 0,
            }; MAX_DEFERRED_FIFOS],
        }
    }

    pub fn register(
        &mut self,
        file_id: u64,
        device_handle: u32,
        surface_handle: u32,
    ) -> Result<u32, i32> {
        if file_id == 0 || device_handle == 0 || surface_handle == 0 {
            return Err(EINVAL);
        }
        // No deferred-request FIFO consumer is wired yet; validate inputs and report
        // honest -EOPNOTSUPP without allocating an unusable handle.
        Err(EOPNOTSUPP)
    }

    pub fn unregister(
        &mut self,
        file_id: u64,
        device_handle: u32,
        fifo_handle: u32,
    ) -> Result<(), i32> {
        if file_id == 0 || device_handle == 0 || fifo_handle == 0 {
            return Err(EINVAL);
        }
        for e in &mut self.entries {
            if e.in_use
                && e.file_id == file_id
                && e.device_handle == device_handle
                && e.fifo_handle == fifo_handle
            {
                e.in_use = false;
                return Ok(());
            }
        }
        Err(EINVAL)
    }

    pub fn exists(&self, file_id: u64, device_handle: u32, fifo_handle: u32) -> bool {
        self.surface_for_fifo(file_id, device_handle, fifo_handle)
            .is_some()
    }

    pub fn surface_for_fifo(
        &self,
        file_id: u64,
        device_handle: u32,
        fifo_handle: u32,
    ) -> Option<u32> {
        for e in &self.entries {
            if e.in_use
                && e.file_id == file_id
                && e.device_handle == device_handle
                && e.fifo_handle == fifo_handle
            {
                return Some(e.surface_handle);
            }
        }
        None
    }

    pub fn release_device(&mut self, file_id: u64, device_handle: u32) {
        for e in &mut self.entries {
            if e.in_use && e.file_id == file_id && e.device_handle == device_handle {
                e.in_use = false;
            }
        }
    }

    pub fn release_file(&mut self, file_id: u64) {
        for e in &mut self.entries {
            if e.in_use && e.file_id == file_id {
                e.in_use = false;
            }
        }
    }
}

// =========================================================================
// Swap-Group Registry (cmds 46..=53)
// =========================================================================

#[derive(Debug, Clone, Copy, Default)]
struct SwapGroupEntry {
    in_use: bool,
    group_id: u32,
    owner_file_id: u64,
    owner_device_handle: u32,
    rm_device_id: u32,
    owner_handle: u32,
    head_mask_disp0: u32,
    clip_rects_count: u32,
}

#[derive(Debug, Clone, Copy, Default)]
struct SwapGroupGrantEntry {
    in_use: bool,
    pending_commit: bool,
    released_explicitly: bool,
    pending_token: u64,
    grant_file_id: u64,
    group_id: u32,
}

#[derive(Debug, Clone, Copy, Default)]
struct SwapGroupAcquireEntry {
    in_use: bool,
    pending_token: u64,
    acquirer_file_id: u64,
    acquirer_device_handle: u32,
    acquirer_handle: u32,
    group_id: u32,
}

#[derive(Debug, Clone, Copy, Default)]
struct SwapGroupMemberEntry {
    in_use: bool,
    group_id: u32,
    file_id: u64,
    device_handle: u32,
    handle: u32,
    member_id: u32,
}

pub struct SwapGroupRegistry {
    next_id: u32,
    next_handle: u32,
    next_pending_token: u64,
    groups: [SwapGroupEntry; MAX_SWAP_GROUPS],
    grants: [SwapGroupGrantEntry; MAX_SWAP_GROUP_GRANTS],
    acquires: [SwapGroupAcquireEntry; MAX_SWAP_GROUP_ACQUIRES],
    members: [SwapGroupMemberEntry; MAX_SWAP_GROUP_MEMBERS],
}

impl Default for SwapGroupRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl SwapGroupRegistry {
    pub const fn new() -> Self {
        Self {
            next_id: 1,
            next_handle: 1,
            next_pending_token: 1,
            groups: [SwapGroupEntry {
                in_use: false,
                group_id: 0,
                owner_file_id: 0,
                owner_device_handle: 0,
                rm_device_id: 0,
                owner_handle: 0,
                head_mask_disp0: 0,
                clip_rects_count: 0,
            }; MAX_SWAP_GROUPS],
            grants: [SwapGroupGrantEntry {
                in_use: false,
                pending_commit: false,
                released_explicitly: false,
                pending_token: 0,
                grant_file_id: 0,
                group_id: 0,
            }; MAX_SWAP_GROUP_GRANTS],
            acquires: [SwapGroupAcquireEntry {
                in_use: false,
                pending_token: 0,
                acquirer_file_id: 0,
                acquirer_device_handle: 0,
                acquirer_handle: 0,
                group_id: 0,
            }; MAX_SWAP_GROUP_ACQUIRES],
            members: [SwapGroupMemberEntry {
                in_use: false,
                group_id: 0,
                file_id: 0,
                device_handle: 0,
                handle: 0,
                member_id: 0,
            }; MAX_SWAP_GROUP_MEMBERS],
        }
    }

    fn alloc_pending_token(&mut self) -> u64 {
        let tok = self.next_pending_token;
        self.next_pending_token = self.next_pending_token.wrapping_add(1);
        if self.next_pending_token == 0 {
            self.next_pending_token = 1;
        }
        tok
    }

    fn alloc_handle(&mut self) -> u32 {
        let h = self.next_handle;
        self.next_handle = self.next_handle.wrapping_add(1);
        if self.next_handle == 0 {
            self.next_handle = 1;
        }
        h
    }

    fn find_group_id(&self, file_id: u64, device_handle: u32, handle: u32) -> Option<u32> {
        for g in &self.groups {
            if g.in_use
                && g.owner_file_id == file_id
                && g.owner_device_handle == device_handle
                && g.owner_handle == handle
            {
                return Some(g.group_id);
            }
        }
        for a in &self.acquires {
            if a.in_use
                && a.acquirer_file_id == file_id
                && a.acquirer_device_handle == device_handle
                && a.acquirer_handle == handle
            {
                return Some(a.group_id);
            }
        }
        None
    }

    pub fn alloc(
        &mut self,
        owner_file_id: u64,
        owner_device_handle: u32,
        rm_device_id: u32,
        head_masks: &[u32; 8],
        num_disps: u32,
        num_heads: u32,
    ) -> Result<u32, i32> {
        if owner_file_id == 0 || owner_device_handle == 0 || rm_device_id >= MAX_RM_DEVICES {
            return Err(EINVAL);
        }
        let valid_head_bits = if num_heads >= 32 {
            u32::MAX
        } else {
            (1u32 << num_heads).saturating_sub(1)
        };
        let mut i = 0;
        while i < 8 {
            if (i as u32) >= num_disps {
                if head_masks[i] != 0 {
                    return Err(EINVAL);
                }
            } else if (head_masks[i] & !valid_head_bits) != 0 {
                return Err(EINVAL);
            }
            i += 1;
        }
        let mut free_idx = None;
        for (idx, g) in self.groups.iter().enumerate() {
            if !g.in_use && free_idx.is_none() {
                free_idx = Some(idx);
            }
        }
        let idx = free_idx.ok_or(ENOSPC)?;
        let gid = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        if self.next_id == 0 {
            self.next_id = 1;
        }
        let handle = self.alloc_handle();
        self.groups[idx] = SwapGroupEntry {
            in_use: true,
            group_id: gid,
            owner_file_id,
            owner_device_handle,
            rm_device_id,
            owner_handle: handle,
            head_mask_disp0: head_masks[0],
            clip_rects_count: 0,
        };
        Ok(handle)
    }

    pub fn free(&mut self, owner_file_id: u64, device_handle: u32, handle: u32) -> Result<(), i32> {
        let mut target_gid = None;
        for g in &mut self.groups {
            if g.in_use
                && g.owner_file_id == owner_file_id
                && g.owner_device_handle == device_handle
                && g.owner_handle == handle
            {
                target_gid = Some(g.group_id);
                g.in_use = false;
                break;
            }
        }
        let gid = target_gid.ok_or(EINVAL)?;
        for gr in &mut self.grants {
            if gr.in_use && gr.group_id == gid {
                gr.in_use = false;
                gr.pending_commit = false;
            }
        }
        for ac in &mut self.acquires {
            if ac.in_use && ac.group_id == gid {
                ac.in_use = false;
            }
        }
        for m in &mut self.members {
            if m.in_use && m.group_id == gid {
                m.in_use = false;
            }
        }
        Ok(())
    }

    pub fn grant(
        &mut self,
        owner_file_id: u64,
        device_handle: u32,
        handle: u32,
        grant_file_id: u64,
    ) -> Result<(), i32> {
        if grant_file_id == 0 || grant_file_id == owner_file_id {
            return Err(EINVAL);
        }
        let mut gid = None;
        for g in &self.groups {
            if g.in_use
                && g.owner_file_id == owner_file_id
                && g.owner_device_handle == device_handle
                && g.owner_handle == handle
            {
                gid = Some(g.group_id);
                break;
            }
        }
        let gid = gid.ok_or(EINVAL)?;
        let mut free_idx = None;
        for (idx, gr) in self.grants.iter().enumerate() {
            if gr.in_use && gr.grant_file_id == grant_file_id {
                return Err(EINVAL);
            }
            if !gr.in_use && free_idx.is_none() {
                free_idx = Some(idx);
            }
        }
        let idx = free_idx.ok_or(ENOSPC)?;
        self.grants[idx] = SwapGroupGrantEntry {
            in_use: true,
            pending_commit: false,
            released_explicitly: false,
            pending_token: 0,
            grant_file_id,
            group_id: gid,
        };
        Ok(())
    }

    pub fn grant_rm_device(&self, grant_file_id: u64) -> Result<u32, i32> {
        for gr in &self.grants {
            if gr.in_use && !gr.pending_commit && gr.grant_file_id == grant_file_id {
                for g in &self.groups {
                    if g.in_use && g.group_id == gr.group_id {
                        return Ok(g.rm_device_id);
                    }
                }
            }
        }
        Err(EINVAL)
    }

    pub fn acquire(
        &mut self,
        acquirer_file_id: u64,
        acquirer_device_handle: u32,
        acquirer_rm_device_id: u32,
        grant_file_id: u64,
    ) -> Result<(u32, u64), i32> {
        if acquirer_file_id == 0 || acquirer_device_handle == 0 || grant_file_id == 0 {
            return Err(EINVAL);
        }
        let mut grant_idx = None;
        let mut gid = 0u32;
        for (idx, gr) in self.grants.iter().enumerate() {
            if gr.in_use && !gr.pending_commit && gr.grant_file_id == grant_file_id {
                grant_idx = Some(idx);
                gid = gr.group_id;
                break;
            }
        }
        let gi = grant_idx.ok_or(EINVAL)?;
        let mut valid_dev = false;
        for g in &self.groups {
            if g.in_use && g.group_id == gid && g.rm_device_id == acquirer_rm_device_id {
                valid_dev = true;
                break;
            }
        }
        if !valid_dev {
            return Err(EINVAL);
        }
        let mut free_idx = None;
        for (idx, ac) in self.acquires.iter().enumerate() {
            if !ac.in_use && free_idx.is_none() {
                free_idx = Some(idx);
            }
        }
        let ai = free_idx.ok_or(ENOSPC)?;
        let handle = self.alloc_handle();
        let tok = self.alloc_pending_token();
        self.acquires[ai] = SwapGroupAcquireEntry {
            in_use: true,
            pending_token: tok,
            acquirer_file_id,
            acquirer_device_handle,
            acquirer_handle: handle,
            group_id: gid,
        };
        // Reserve the grant slot until reply copyout commits or rolls back.
        self.grants[gi].pending_commit = true;
        self.grants[gi].released_explicitly = false;
        self.grants[gi].pending_token = tok;
        Ok((handle, tok))
    }

    /// Finalizes `ACQUIRE_SWAP_GROUP` after reply copyout succeeds, consuming ONLY the
    /// reserved one-shot grant slot matching `(grant_file_id, pending_token)` when its
    /// tentative acquisition is still live or was explicitly released via `release()`
    /// (un-reserving only when concurrent `FREE_DEVICE` teardown cleared it).
    pub fn commit_acquire(&mut self, grant_file_id: u64, pending_token: u64) {
        let mut found_acq = false;
        for ac in &mut self.acquires {
            if ac.in_use && ac.pending_token == pending_token {
                ac.pending_token = 0;
                found_acq = true;
                break;
            }
        }
        for gr in &mut self.grants {
            if gr.in_use
                && gr.pending_commit
                && gr.grant_file_id == grant_file_id
                && gr.pending_token == pending_token
            {
                if found_acq || gr.released_explicitly {
                    gr.in_use = false;
                }
                gr.pending_commit = false;
                gr.released_explicitly = false;
                gr.pending_token = 0;
                break;
            }
        }
    }

    /// Transactional rollback for `ACQUIRE_SWAP_GROUP` if reply copyout faults:
    /// removes ONLY the matching tentative acquired handle and un-reserves ONLY the
    /// reserved grant matching `pending_token` (never clearing a newer acquisition's reservation).
    pub fn rollback_acquire(
        &mut self,
        grant_file_id: u64,
        acquirer_file_id: u64,
        device_handle: u32,
        handle: u32,
        pending_token: u64,
    ) {
        for ac in &mut self.acquires {
            if ac.in_use
                && ac.pending_token == pending_token
                && ac.acquirer_file_id == acquirer_file_id
                && ac.acquirer_device_handle == device_handle
                && ac.acquirer_handle == handle
            {
                ac.in_use = false;
                ac.pending_token = 0;
                break;
            }
        }
        for gr in &mut self.grants {
            if gr.in_use
                && gr.pending_commit
                && gr.grant_file_id == grant_file_id
                && gr.pending_token == pending_token
            {
                let mut group_alive = false;
                for g in &self.groups {
                    if g.in_use && g.group_id == gr.group_id {
                        group_alive = true;
                        break;
                    }
                }
                if group_alive {
                    gr.pending_commit = false;
                    gr.released_explicitly = false;
                    gr.pending_token = 0;
                } else {
                    gr.in_use = false;
                    gr.pending_commit = false;
                    gr.released_explicitly = false;
                    gr.pending_token = 0;
                }
                break;
            }
        }
    }

    pub fn release(
        &mut self,
        acquirer_file_id: u64,
        device_handle: u32,
        handle: u32,
    ) -> Result<(), i32> {
        let mut found_gid = None;
        let mut released_tok = 0u64;
        for ac in &mut self.acquires {
            if ac.in_use
                && ac.acquirer_file_id == acquirer_file_id
                && ac.acquirer_device_handle == device_handle
                && ac.acquirer_handle == handle
            {
                found_gid = Some(ac.group_id);
                released_tok = ac.pending_token;
                ac.in_use = false;
                ac.pending_token = 0;
                break;
            }
        }
        let gid = found_gid.ok_or(EINVAL)?;
        if released_tok != 0 {
            for gr in &mut self.grants {
                if gr.in_use && gr.pending_commit && gr.pending_token == released_tok {
                    gr.released_explicitly = true;
                    break;
                }
            }
        }
        // Remove memberships acquired through this released handle without disturbing
        // memberships held via another live handle on the same device.
        for m in &mut self.members {
            if m.in_use
                && m.group_id == gid
                && m.file_id == acquirer_file_id
                && m.device_handle == device_handle
                && m.handle == handle
            {
                m.in_use = false;
            }
        }
        Ok(())
    }

    /// Joins a member to a swap group, returning `Ok(true)` if newly inserted or
    /// `Ok(false)` if the exact membership already existed prior to this call.
    pub fn join_is_new(
        &mut self,
        file_id: u64,
        device_handle: u32,
        handle: u32,
        member_id: u32,
    ) -> Result<bool, i32> {
        let gid = self
            .find_group_id(file_id, device_handle, handle)
            .ok_or(EINVAL)?;
        let mut free_idx = None;
        for (idx, m) in self.members.iter().enumerate() {
            if m.in_use
                && m.group_id == gid
                && m.file_id == file_id
                && m.device_handle == device_handle
                && m.handle == handle
                && m.member_id == member_id
            {
                return Ok(false);
            }
            if !m.in_use && free_idx.is_none() {
                free_idx = Some(idx);
            }
        }
        let idx = free_idx.ok_or(ENOSPC)?;
        self.members[idx] = SwapGroupMemberEntry {
            in_use: true,
            group_id: gid,
            file_id,
            device_handle,
            handle,
            member_id,
        };
        Ok(true)
    }

    pub fn join(
        &mut self,
        file_id: u64,
        device_handle: u32,
        handle: u32,
        member_id: u32,
    ) -> Result<(), i32> {
        self.join_is_new(file_id, device_handle, handle, member_id)
            .map(|_| ())
    }

    pub fn leave(
        &mut self,
        file_id: u64,
        device_handle: u32,
        handle: u32,
        member_id: u32,
    ) -> Result<(), i32> {
        if handle == 0 {
            if member_id == 0 {
                return Err(EINVAL);
            }
            for m in &mut self.members {
                if m.in_use
                    && m.file_id == file_id
                    && m.device_handle == device_handle
                    && m.member_id == member_id
                {
                    m.in_use = false;
                    return Ok(());
                }
            }
            return Err(EINVAL);
        }
        let gid = self
            .find_group_id(file_id, device_handle, handle)
            .ok_or(EINVAL)?;
        for m in &mut self.members {
            if m.in_use
                && m.group_id == gid
                && m.file_id == file_id
                && m.device_handle == device_handle
                && m.handle == handle
                && (member_id == 0 || m.member_id == member_id)
            {
                m.in_use = false;
                return Ok(());
            }
        }
        Err(EINVAL)
    }

    pub fn set_clip_list(
        &mut self,
        file_id: u64,
        device_handle: u32,
        handle: u32,
        n_clip_rects: u32,
    ) -> Result<(), i32> {
        let gid = self
            .find_group_id(file_id, device_handle, handle)
            .ok_or(EINVAL)?;
        for g in &mut self.groups {
            if g.in_use && g.group_id == gid {
                g.clip_rects_count = n_clip_rects;
                return Ok(());
            }
        }
        Err(EINVAL)
    }

    pub fn head_mask_disp0(&self, file_id: u64, device_handle: u32, handle: u32) -> Option<u32> {
        let gid = self.find_group_id(file_id, device_handle, handle)?;
        for g in &self.groups {
            if g.in_use && g.group_id == gid {
                return Some(g.head_mask_disp0);
            }
        }
        None
    }

    pub fn release_device(&mut self, file_id: u64, device_handle: u32) {
        let mut owned_gids = [0u32; MAX_SWAP_GROUPS];
        let mut n_gids = 0usize;
        for g in &mut self.groups {
            if g.in_use && g.owner_file_id == file_id && g.owner_device_handle == device_handle {
                if n_gids < owned_gids.len() {
                    owned_gids[n_gids] = g.group_id;
                    n_gids += 1;
                }
                g.in_use = false;
            }
        }
        for ac in &mut self.acquires {
            if ac.in_use
                && ac.acquirer_file_id == file_id
                && ac.acquirer_device_handle == device_handle
            {
                ac.in_use = false;
            }
        }
        for m in &mut self.members {
            if m.in_use && m.file_id == file_id && m.device_handle == device_handle {
                m.in_use = false;
            }
        }
        for &gid in &owned_gids[..n_gids] {
            for gr in &mut self.grants {
                if gr.in_use && gr.group_id == gid {
                    gr.in_use = false;
                }
            }
            for ac in &mut self.acquires {
                if ac.in_use && ac.group_id == gid {
                    ac.in_use = false;
                }
            }
            for m in &mut self.members {
                if m.in_use && m.group_id == gid {
                    m.in_use = false;
                }
            }
        }
    }

    pub fn release_file(&mut self, file_id: u64) {
        let mut owned_gids = [0u32; MAX_SWAP_GROUPS];
        let mut n_gids = 0usize;
        for g in &mut self.groups {
            if g.in_use && g.owner_file_id == file_id {
                if n_gids < owned_gids.len() {
                    owned_gids[n_gids] = g.group_id;
                    n_gids += 1;
                }
                g.in_use = false;
            }
        }
        for gr in &mut self.grants {
            if gr.in_use && gr.grant_file_id == file_id {
                gr.in_use = false;
            }
        }
        for ac in &mut self.acquires {
            if ac.in_use && ac.acquirer_file_id == file_id {
                ac.in_use = false;
            }
        }
        for m in &mut self.members {
            if m.in_use && m.file_id == file_id {
                m.in_use = false;
            }
        }
        for &gid in &owned_gids[..n_gids] {
            for gr in &mut self.grants {
                if gr.in_use && gr.group_id == gid {
                    gr.in_use = false;
                }
            }
            for ac in &mut self.acquires {
                if ac.in_use && ac.group_id == gid {
                    ac.in_use = false;
                }
            }
            for m in &mut self.members {
                if m.in_use && m.group_id == gid {
                    m.in_use = false;
                }
            }
        }
    }
}

// =========================================================================
// Dpy / Disp Attribute State, Vblank Sync & Sem Controls, Mux, Cmd 63/64
// =========================================================================

/// C-ABI valid-values descriptor matching 580.178.04 `NvKmsAttributeValidValuesCommonReply`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NvkmsAttrValidValues {
    /// 0 = RANGE, 1 = BITMASK, 2 = BOOLEAN
    pub value_type: u32,
    /// Bit 0 = readable, Bit 1 = writable
    pub flags: u32,
    pub min_or_mask: i64,
    pub max_val: i64,
}

const ATTR_FLAG_READ: u32 = 1 << 0;
const ATTR_FLAG_WRITE: u32 = 1 << 1;

/// Returns the exact 580 attribute metadata `(default_val, valid_values)` for a DPY attribute.
pub const fn dpy_attr_spec(attr: u32) -> Option<(i64, NvkmsAttrValidValues)> {
    let rw = ATTR_FLAG_READ | ATTR_FLAG_WRITE;
    let ro = ATTR_FLAG_READ;
    match attr {
        0 => Some((
            100,
            NvkmsAttrValidValues {
                value_type: 0,
                flags: rw,
                min_or_mask: 0,
                max_val: 100,
            },
        )), // BacklightBrightness
        1 => Some((
            0,
            NvkmsAttrValidValues {
                value_type: 0,
                flags: ro,
                min_or_mask: 0,
                max_val: 8192,
            },
        )), // Scanline
        2 | 3 => Some((
            0,
            NvkmsAttrValidValues {
                value_type: 0,
                flags: ro,
                min_or_mask: 0,
                max_val: 3,
            },
        )), // HwHead / Head
        4 => Some((
            0,
            NvkmsAttrValidValues {
                value_type: 0,
                flags: rw,
                min_or_mask: 0,
                max_val: 2,
            },
        )), // RequestedDithering
        5 => Some((
            0,
            NvkmsAttrValidValues {
                value_type: 0,
                flags: rw,
                min_or_mask: 0,
                max_val: 4,
            },
        )), // RequestedDitheringMode
        6 => Some((
            0,
            NvkmsAttrValidValues {
                value_type: 0,
                flags: rw,
                min_or_mask: 0,
                max_val: 3,
            },
        )), // RequestedDitheringDepth
        7 => Some((
            0,
            NvkmsAttrValidValues {
                value_type: 2,
                flags: ro,
                min_or_mask: 0,
                max_val: 1,
            },
        )), // CurrentDithering
        8 => Some((
            0,
            NvkmsAttrValidValues {
                value_type: 0,
                flags: ro,
                min_or_mask: 0,
                max_val: 4,
            },
        )), // CurrentDitheringMode
        9 => Some((
            0,
            NvkmsAttrValidValues {
                value_type: 0,
                flags: ro,
                min_or_mask: 0,
                max_val: 3,
            },
        )), // CurrentDitheringDepth
        10 => Some((
            0,
            NvkmsAttrValidValues {
                value_type: 0,
                flags: rw,
                min_or_mask: -1024,
                max_val: 1023,
            },
        )), // DigitalVibrance
        11 => Some((
            0,
            NvkmsAttrValidValues {
                value_type: 0,
                flags: rw,
                min_or_mask: 0,
                max_val: 100,
            },
        )), // ImageSharpening
        12 => Some((
            0,
            NvkmsAttrValidValues {
                value_type: 2,
                flags: ro,
                min_or_mask: 0,
                max_val: 1,
            },
        )), // ImageSharpeningAvailable
        13 => Some((
            0,
            NvkmsAttrValidValues {
                value_type: 0,
                flags: ro,
                min_or_mask: 0,
                max_val: 100,
            },
        )), // ImageSharpeningDefault
        14 => Some((
            0,
            NvkmsAttrValidValues {
                value_type: 0,
                flags: rw,
                min_or_mask: 0,
                max_val: 2,
            },
        )), // RequestedColorSpace
        15 => Some((
            0,
            NvkmsAttrValidValues {
                value_type: 0,
                flags: ro,
                min_or_mask: 0,
                max_val: 3,
            },
        )), // CurrentColorSpace
        16 => Some((
            0,
            NvkmsAttrValidValues {
                value_type: 0,
                flags: rw,
                min_or_mask: 0,
                max_val: 1,
            },
        )), // RequestedColorRange
        17 => Some((
            0,
            NvkmsAttrValidValues {
                value_type: 0,
                flags: ro,
                min_or_mask: 0,
                max_val: 1,
            },
        )), // CurrentColorRange (stock enum ID 17)
        18 => Some((
            8,
            NvkmsAttrValidValues {
                value_type: 0,
                flags: ro,
                min_or_mask: 6,
                max_val: 10,
            },
        )), // CurrentColorBpc (stock enum ID 18)
        19 => Some((
            2,
            NvkmsAttrValidValues {
                value_type: 0,
                flags: ro,
                min_or_mask: 0,
                max_val: 4,
            },
        )), // DigitalSignal (stock enum ID 19; 2 = DISPLAYPORT)
        20 => Some((
            0,
            NvkmsAttrValidValues {
                value_type: 0,
                flags: ro,
                min_or_mask: 0,
                max_val: 3,
            },
        )), // DigitalLinkType (stock enum ID 20; 0 = SINGLE)
        21 => Some((
            20,
            NvkmsAttrValidValues {
                value_type: 0,
                flags: ro,
                min_or_mask: 0,
                max_val: 30,
            },
        )), // DisplayportLinkRate (stock enum ID 21)
        22 => Some((
            540,
            NvkmsAttrValidValues {
                value_type: 0,
                flags: ro,
                min_or_mask: 0,
                max_val: 2000,
            },
        )), // DisplayportLinkRate10MHz (stock enum ID 22)
        23 => Some((
            0,
            NvkmsAttrValidValues {
                value_type: 2,
                flags: rw,
                min_or_mask: 0,
                max_val: 1,
            },
        )), // DisplayportForceEnableFec (stock enum ID 23)
        24..=28 => Some((
            0,
            NvkmsAttrValidValues {
                value_type: 0,
                flags: ro,
                min_or_mask: 0,
                max_val: 2,
            },
        )), // FramelockDisplayConfig / UpdateGlsFramelock / RasterLock / UpdateFliplock / UpdateStereo
        29 => Some((
            0,
            NvkmsAttrValidValues {
                value_type: 0,
                flags: rw,
                min_or_mask: 0,
                max_val: 3,
            },
        )), // Dpms (stock enum ID 29)
        30 => Some((
            48,
            NvkmsAttrValidValues {
                value_type: 0,
                flags: ro,
                min_or_mask: 0,
                max_val: 240,
            },
        )), // VrrMinRefreshRate (stock enum ID 30)
        31 => Some((
            1,
            NvkmsAttrValidValues {
                value_type: 0,
                flags: ro,
                min_or_mask: 0,
                max_val: 4,
            },
        )), // DisplayportConnectorType (stock enum ID 31)
        32 | 33 => Some((
            0,
            NvkmsAttrValidValues {
                value_type: 2,
                flags: ro,
                min_or_mask: 0,
                max_val: 1,
            },
        )), // DisplayportIsMultiStream / SinkIsAudioCapable (stock enum IDs 32, 33)
        MAX_DPY_ATTR_ID => Some((
            1,
            NvkmsAttrValidValues {
                value_type: 0,
                flags: ro,
                min_or_mask: 0,
                max_val: 4,
            },
        )), // NumberOfHardwareHeadsUsed (stock enum ID 34)
        _ => None,
    }
}

/// Returns metadata `(default_val, valid_values)` for a DISP attribute (`0..=8`).
pub const fn disp_attr_spec(attr: u32) -> Option<(i64, NvkmsAttrValidValues)> {
    let rw = ATTR_FLAG_READ | ATTR_FLAG_WRITE;
    let ro = ATTR_FLAG_READ;
    match attr {
        0 => Some((
            0,
            NvkmsAttrValidValues {
                value_type: 2,
                flags: ro,
                min_or_mask: 0,
                max_val: 1,
            },
        )), // Stereo / Framelock capable
        1..=MAX_DISP_ATTR_ID => Some((
            0,
            NvkmsAttrValidValues {
                value_type: 0,
                flags: rw,
                min_or_mask: 0,
                max_val: 255,
            },
        )),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct DpyAttrOverride {
    in_use: bool,
    rm_device_id: u32,
    dpy_id: u32,
    attr: u32,
    value: i64,
}

#[derive(Debug, Clone, Copy, Default)]
struct DispAttrOverride {
    in_use: bool,
    rm_device_id: u32,
    disp_handle: u32,
    attr: u32,
    value: i64,
}

#[derive(Debug, Clone, Copy, Default)]
struct VblankEntry {
    in_use: bool,
    file_id: u64,
    device_handle: u32,
    rm_device_id: u32,
    head: u32,
    handle: u32,
}

/// Decoded CRC32 notifier values matching stock 580.178.04 `nvkms-dma.c:nvEvoReadCRC32Notifier`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Crc32Snapshot {
    pub valid: bool,
    pub compositor_crc32: u32,
    pub raster_generator_crc32: u32,
    pub output_crc32: u32,
}

/// Bitfield descriptor `(word_offset, base_bit, extent_bit)` matching `CRC32NotifierEntryRec`.
#[derive(Debug, Clone, Copy)]
pub struct Crc32BitField {
    pub word_offset: usize,
    pub base_bit: u32,
    pub extent_bit: u32,
}

impl Crc32BitField {
    pub const fn extract(&self, word: u32) -> u32 {
        if self.base_bit > self.extent_bit || self.extent_bit >= 32 {
            return 0;
        }
        let width = self.extent_bit - self.base_bit + 1;
        let mask = if width >= 32 {
            u32::MAX
        } else {
            (1u32 << width) - 1
        };
        (word >> self.base_bit) & mask
    }
}

/// Exact clean-room port of stock 580.178.04 `nvkms-dma.c:394-458` (`nvEvoReadCRC32Notifier`).
///
/// Reads `count` and `overflow` flags from `words[status_offset]`; if `overflow != 0`, aborts
/// and returns `Ok((0, None))` (matching stock `NVEvoCrc32NotifierFlagCrcOverflow`). Otherwise
/// clamps `count` to `entry_count` and extracts the latest frame's `(compositor, rg, output)`
/// CRC32 values from the notifier ring.
#[allow(clippy::too_many_arguments)]
pub fn decode_crc32_notifier(
    words: &[u32],
    entry_stride: usize,
    entry_count: usize,
    status_offset: usize,
    count_field: Crc32BitField,
    overflow_field: Crc32BitField,
    comp_field: Crc32BitField,
    rg_field: Crc32BitField,
    out_field: Crc32BitField,
) -> Result<(u32, Option<Crc32Snapshot>), i32> {
    if entry_stride == 0 || entry_count == 0 || status_offset >= words.len() {
        return Err(EINVAL);
    }
    let status_word = words[status_offset];
    if overflow_field.extract(status_word) != 0 {
        return Ok((0, None));
    }
    let mut count = count_field.extract(status_word) as usize;
    if count > entry_count {
        count = entry_count;
    }
    if count == 0 {
        return Ok((0, None));
    }
    let last_base = (count - 1).saturating_mul(entry_stride);
    let comp_idx = last_base
        .checked_add(comp_field.word_offset)
        .ok_or(EINVAL)?;
    let rg_idx = last_base.checked_add(rg_field.word_offset).ok_or(EINVAL)?;
    let out_idx = last_base.checked_add(out_field.word_offset).ok_or(EINVAL)?;
    if comp_idx >= words.len() || rg_idx >= words.len() || out_idx >= words.len() {
        return Err(EINVAL);
    }
    Ok((
        count as u32,
        Some(Crc32Snapshot {
            valid: true,
            compositor_crc32: comp_field.extract(words[comp_idx]),
            raster_generator_crc32: rg_field.extract(words[rg_idx]),
            output_crc32: out_field.extract(words[out_idx]),
        }),
    ))
}

pub struct DisplayControlState {
    dpy_attrs: [DpyAttrOverride; 64],
    disp_attrs: [DispAttrOverride; 32],
    next_vblank_sync_handle: u32,
    vblank_syncs: [VblankEntry; MAX_VBLANK_SYNC_OBJS],
    mux_state: [u32; MAX_RM_DEVICES as usize],
}

impl Default for DisplayControlState {
    fn default() -> Self {
        Self::new()
    }
}

impl DisplayControlState {
    pub const fn new() -> Self {
        Self {
            dpy_attrs: [DpyAttrOverride {
                in_use: false,
                rm_device_id: 0,
                dpy_id: 0,
                attr: 0,
                value: 0,
            }; 64],
            disp_attrs: [DispAttrOverride {
                in_use: false,
                rm_device_id: 0,
                disp_handle: 0,
                attr: 0,
                value: 0,
            }; 32],
            next_vblank_sync_handle: 1,
            vblank_syncs: [VblankEntry {
                in_use: false,
                file_id: 0,
                device_handle: 0,
                rm_device_id: 0,
                head: 0,
                handle: 0,
            }; MAX_VBLANK_SYNC_OBJS],
            mux_state: [1; MAX_RM_DEVICES as usize], // 1 = discrete GPU active
        }
    }

    pub fn set_dpy_attr(
        &mut self,
        rm_device_id: u32,
        dpy_id: u32,
        attr: u32,
        value: i64,
    ) -> Result<(), i32> {
        if rm_device_id >= MAX_RM_DEVICES || dpy_id == 0 {
            return Err(EINVAL);
        }
        let (default_val, spec) = dpy_attr_spec(attr).ok_or(EINVAL)?;
        if (spec.flags & ATTR_FLAG_WRITE) == 0 {
            return Err(EPERM);
        }
        if value < spec.min_or_mask || value > spec.max_val {
            return Err(EINVAL);
        }
        // DPMS (attr 29) is backed by live GSP monitor-power control (kms_set_monitor_power_gsp);
        // record the committed value so GET_DPY_ATTRIBUTE(29) reflects the active state. The default is what
        // get_dpy_attr() answers without an entry: it takes no slot, and going back to it frees the display's.
        if attr == 29 {
            let mut free_idx = None;
            for (idx, e) in self.dpy_attrs.iter_mut().enumerate() {
                if e.in_use
                    && e.rm_device_id == rm_device_id
                    && e.dpy_id == dpy_id
                    && e.attr == attr
                {
                    e.value = value;
                    e.in_use = value != default_val;
                    return Ok(());
                }
                if !e.in_use && free_idx.is_none() {
                    free_idx = Some(idx);
                }
            }
            if value == default_val {
                return Ok(());
            }
            let idx = free_idx.ok_or(ENOSPC)?;
            self.dpy_attrs[idx] = DpyAttrOverride {
                in_use: true,
                rm_device_id,
                dpy_id,
                attr,
                value,
            };
            return Ok(());
        }
        // Other DPY attribute writes are not wired to display hardware yet; do not store fake
        // readback overrides and report honest -EOPNOTSUPP.
        Err(EOPNOTSUPP)
    }

    pub fn get_dpy_attr(&self, rm_device_id: u32, dpy_id: u32, attr: u32) -> Result<i64, i32> {
        if rm_device_id >= MAX_RM_DEVICES || dpy_id == 0 {
            return Err(EINVAL);
        }
        let (default_val, _) = dpy_attr_spec(attr).ok_or(EINVAL)?;
        for e in &self.dpy_attrs {
            if e.in_use && e.rm_device_id == rm_device_id && e.dpy_id == dpy_id && e.attr == attr {
                return Ok(e.value);
            }
        }
        Ok(default_val)
    }

    pub fn set_disp_attr(
        &mut self,
        rm_device_id: u32,
        disp_handle: u32,
        attr: u32,
        value: i64,
    ) -> Result<(), i32> {
        if rm_device_id >= MAX_RM_DEVICES || disp_handle == 0 {
            return Err(EINVAL);
        }
        let (_, spec) = disp_attr_spec(attr).ok_or(EINVAL)?;
        if (spec.flags & ATTR_FLAG_WRITE) == 0 {
            return Err(EPERM);
        }
        if value < spec.min_or_mask || value > spec.max_val {
            return Err(EINVAL);
        }
        // No DISP attribute write is wired to display hardware yet; do not store fake
        // readback overrides and report honest -EOPNOTSUPP.
        Err(EOPNOTSUPP)
    }

    pub fn get_disp_attr(
        &self,
        rm_device_id: u32,
        disp_handle: u32,
        attr: u32,
    ) -> Result<i64, i32> {
        if rm_device_id >= MAX_RM_DEVICES || disp_handle == 0 {
            return Err(EINVAL);
        }
        let (default_val, _) = disp_attr_spec(attr).ok_or(EINVAL)?;
        for e in &self.disp_attrs {
            if e.in_use
                && e.rm_device_id == rm_device_id
                && e.disp_handle == disp_handle
                && e.attr == attr
            {
                return Ok(e.value);
            }
        }
        Ok(default_val)
    }

    /// Takes a free vblank-control slot and a nonzero wrapping handle.
    fn enable_vblank_entry(
        entries: &mut [VblankEntry],
        next: &mut u32,
        file_id: u64,
        device_handle: u32,
        rm_device_id: u32,
        head: u32,
    ) -> Result<u32, i32> {
        if file_id == 0
            || device_handle == 0
            || rm_device_id >= MAX_RM_DEVICES
            || head >= MAX_HEADS_PER_DISP
        {
            return Err(EINVAL);
        }
        let idx = entries.iter().position(|e| !e.in_use).ok_or(ENOSPC)?;
        let handle = *next;
        *next = next.wrapping_add(1);
        if *next == 0 {
            *next = 1;
        }
        entries[idx] = VblankEntry {
            in_use: true,
            file_id,
            device_handle,
            rm_device_id,
            head,
            handle,
        };
        Ok(handle)
    }

    /// Ends the vblank control entry matching all four fields.
    fn disable_vblank_entry(
        entries: &mut [VblankEntry],
        file_id: u64,
        device_handle: u32,
        head: u32,
        handle: u32,
    ) -> Result<(), i32> {
        if file_id == 0 || device_handle == 0 || head >= MAX_HEADS_PER_DISP || handle == 0 {
            return Err(EINVAL);
        }
        let Some(entry) = entries.iter_mut().find(|e| {
            e.in_use
                && e.file_id == file_id
                && e.device_handle == device_handle
                && e.head == head
                && e.handle == handle
        }) else {
            return Err(EINVAL);
        };
        entry.in_use = false;
        Ok(())
    }

    pub fn enable_vblank_sync(
        &mut self,
        file_id: u64,
        device_handle: u32,
        rm_device_id: u32,
        head: u32,
    ) -> Result<u32, i32> {
        Self::enable_vblank_entry(
            &mut self.vblank_syncs,
            &mut self.next_vblank_sync_handle,
            file_id,
            device_handle,
            rm_device_id,
            head,
        )
    }

    pub fn disable_vblank_sync(
        &mut self,
        file_id: u64,
        device_handle: u32,
        head: u32,
        handle: u32,
    ) -> Result<(), i32> {
        Self::disable_vblank_entry(&mut self.vblank_syncs, file_id, device_handle, head, handle)
    }

    pub fn active_vblank_syncs_for_head(&self, rm_device_id: u32, head: u32) -> u32 {
        let mut count = 0u32;
        for e in &self.vblank_syncs {
            if e.in_use && e.rm_device_id == rm_device_id && e.head == head {
                count += 1;
            }
        }
        count
    }

    pub fn switch_mux(&mut self, rm_device_id: u32, target_state: u32) -> Result<(), i32> {
        if rm_device_id >= MAX_RM_DEVICES || target_state > 2 {
            return Err(EINVAL);
        }
        if target_state != 0 {
            // Hardware display mux switching is not yet wired; do not pretend a switch succeeded.
            return Err(EOPNOTSUPP);
        }
        Ok(())
    }

    pub fn get_mux_state(&self, rm_device_id: u32) -> Result<u32, i32> {
        if rm_device_id >= MAX_RM_DEVICES {
            return Err(EINVAL);
        }
        Ok(self.mux_state[rm_device_id as usize])
    }

    pub fn release_device(&mut self, file_id: u64, device_handle: u32) {
        for e in &mut self.vblank_syncs {
            if e.in_use && e.file_id == file_id && e.device_handle == device_handle {
                e.in_use = false;
            }
        }
    }

    pub fn release_file(&mut self, file_id: u64) {
        for e in &mut self.vblank_syncs {
            if e.in_use && e.file_id == file_id {
                e.in_use = false;
            }
        }
    }
}

/// Validates `NVKMS_IOCTL_DECLARE_EVENT_INTEREST` (`cmd = 33`) with the full event mask of the client's release.
pub const fn validate_event_interest_mask(
    address: u64,
    size: u32,
    since_615: bool,
    mask: u32,
) -> Result<(), i32> {
    if address == 0 || size != 8 {
        return Err(EINVAL);
    }
    let valid = if since_615 {
        NVKMS_EVENT_INTEREST_VALID_MASK_615
    } else {
        NVKMS_EVENT_INTEREST_VALID_MASK
    };
    if (mask & !valid) != 0 {
        return Err(EINVAL);
    }
    Ok(())
}

/// Validates `NVKMS_IOCTL_ALLOC_SWAP_GROUP` (`cmd = 46`, 40 B) against live disp/head counts.
pub const fn validate_alloc_swap_group_live(
    address: u64,
    size: u32,
    head_masks: &[u32; 8],
    num_disps: u32,
    num_heads: u32,
) -> Result<(), i32> {
    if address == 0 || size != 40 {
        return Err(EINVAL);
    }
    let valid_head_bits = if num_heads >= 32 {
        u32::MAX
    } else if num_heads == 0 {
        0
    } else {
        (1u32 << num_heads) - 1
    };
    let mut i = 0;
    while i < 8 {
        if (i as u32) >= num_disps {
            if head_masks[i] != 0 {
                return Err(EINVAL);
            }
        } else if (head_masks[i] & !valid_head_bits) != 0 {
            return Err(EINVAL);
        }
        i += 1;
    }
    Ok(())
}

/// Helper verifying `EBUSY` is re-exported cleanly (kept for ownership/state callers).
pub const fn _state_error_codes_check() -> i32 {
    EBUSY
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permissions_grant_acquire_revoke_lifecycle() {
        let mut pt = PermissionTable::new();
        let mut ms_payload = [0u8; PERM_PAYLOAD_BYTES];
        ms_payload[0] = 0x03; // two dpy/head bits set, rest zero
        let mut out_payload = [0u8; PERM_PAYLOAD_BYTES];

        assert_eq!(
            pt.grant(10, 1, 0, 20, PERM_TYPE_MODESET, &ms_payload),
            Ok(())
        );
        assert_eq!(pt.grant_rm_device(20), Ok(0));
        // Duplicate grant on same fd rejected.
        assert_eq!(
            pt.grant(10, 1, 0, 20, PERM_TYPE_FLIPPING, &ms_payload),
            Err(EINVAL)
        );
        // Wrong device fails acquire.
        assert_eq!(pt.acquire(30, 2, 1, 20, &mut out_payload), Err(EINVAL));
        // Matching device succeeds, preserves exact 128-byte union payload, and reserves slot.
        let (pt0, tok0) = pt.acquire(30, 2, 0, 20, &mut out_payload).unwrap();
        assert_eq!(pt0, PERM_TYPE_MODESET);
        assert_eq!(out_payload, ms_payload);
        // Tentative acquisition stays hidden until commit_acquire publishes it.
        assert!(!pt.has_permission(30, 0, PERM_TYPE_MODESET));
        // Reserved slot cannot be re-acquired while copyout is in progress.
        assert_eq!(pt.acquire(30, 2, 0, 20, &mut out_payload), Err(EINVAL));
        // Transactional rollback un-reserves exact slot even if other grants fill the table.
        pt.rollback_acquire(30, 2, 20, tok0);
        assert!(!pt.has_permission(30, 0, PERM_TYPE_MODESET));
        let (pt1, tok1) = pt.acquire(30, 2, 0, 20, &mut out_payload).unwrap();
        assert_eq!(pt1, PERM_TYPE_MODESET);
        pt.commit_acquire(20, tok1);
        assert!(pt.has_permission(30, 0, PERM_TYPE_MODESET));
        assert_eq!(pt.acquire(30, 2, 0, 20, &mut out_payload), Err(EINVAL));

        // FLIPPING byte-level layer mask (e.g. head 0 layer 0 = 0x01, head 1 layer 0 = 0x01,
        // upper words zero) preserved verbatim and subtracted bit-by-bit on explicit revoke.
        let mut flip_payload = [0u8; PERM_PAYLOAD_BYTES];
        flip_payload[0] = 0x01;
        flip_payload[1] = 0x01;
        assert_eq!(
            pt.grant(10, 2, 0, 21, PERM_TYPE_FLIPPING, &flip_payload),
            Ok(())
        );
        let (pt2, tok2) = pt.acquire(31, 3, 0, 21, &mut out_payload).unwrap();
        assert_eq!(pt2, PERM_TYPE_FLIPPING);
        pt.commit_acquire(21, tok2);
        assert_eq!(out_payload, flip_payload);

        // Freeing grantor device 1 clears acquired permissions from device 1 only.
        pt.release_device(10, 1);
        assert!(!pt.has_permission(30, 0, PERM_TYPE_MODESET));
        assert!(pt.has_permission(31, 0, PERM_TYPE_FLIPPING));

        // Explicit SUB_OWNER revocation rejected without modifying state.
        assert_eq!(
            pt.revoke_explicit(10, 0, PERM_TYPE_SUB_OWNERSHIP, &flip_payload),
            Err(EINVAL)
        );
        assert!(pt.has_permission(31, 0, PERM_TYPE_FLIPPING));

        // Explicit revocation subtracts head 0 bit while preserving head 1 bit.
        let mut sub_h0 = [0u8; PERM_PAYLOAD_BYTES];
        sub_h0[0] = 0x01;
        assert_eq!(
            pt.revoke_explicit(10, 0, PERM_TYPE_FLIPPING, &sub_h0),
            Ok(())
        );
        assert!(pt.has_permission(31, 0, PERM_TYPE_FLIPPING));
        let mut sub_h1 = [0u8; PERM_PAYLOAD_BYTES];
        sub_h1[1] = 0x01;
        assert_eq!(
            pt.revoke_explicit(10, 0, PERM_TYPE_FLIPPING, &sub_h1),
            Ok(())
        );
        assert!(!pt.has_permission(31, 0, PERM_TYPE_FLIPPING));

        // Tentative SUB_OWNER acquisition must not expose authority until commit_acquire.
        let zero_payload = [0u8; PERM_PAYLOAD_BYTES];
        assert_eq!(
            pt.grant(10, 2, 0, 23, PERM_TYPE_SUB_OWNERSHIP, &zero_payload),
            Ok(())
        );
        let (pt3, tok3) = pt.acquire(32, 3, 0, 23, &mut out_payload).unwrap();
        assert_eq!(pt3, PERM_TYPE_SUB_OWNERSHIP);
        assert!(!pt.has_permission(32, 0, PERM_TYPE_SUB_OWNERSHIP));
        pt.commit_acquire(23, tok3);
        assert!(pt.has_permission(32, 0, PERM_TYPE_SUB_OWNERSHIP));
        // Only the acquirer holds it: the granting file does not (IDLE_BASE_CHANNEL's SUB_OWNER gate relies on this).
        assert!(!pt.has_permission(10, 0, PERM_TYPE_SUB_OWNERSHIP));

        // Masked revoke during pending_commit reduces the reserved grant so rollback cannot restore revoked bits.
        let mut ms2 = [0u8; PERM_PAYLOAD_BYTES];
        ms2[0] = 0x03;
        assert_eq!(pt.grant(10, 2, 0, 24, PERM_TYPE_MODESET, &ms2), Ok(()));
        let (pt4, tok4) = pt.acquire(33, 4, 0, 24, &mut out_payload).unwrap();
        assert_eq!(pt4, PERM_TYPE_MODESET);
        assert_eq!(pt.revoke(10, 0, 1 << PERM_TYPE_MODESET, 0x01), Ok(()));
        pt.rollback_acquire(33, 4, 24, tok4);
        let (pt5, tok5) = pt.acquire(33, 4, 0, 24, &mut out_payload).unwrap();
        assert_eq!(pt5, PERM_TYPE_MODESET);
        assert_eq!(out_payload[0], 0x02);
        pt.commit_acquire(24, tok5);

        // Stale commit_acquire with an older token must NOT publish a newer tentative row
        // (tested on distinct acquirer file 34 so no prior committed grant masks the check).
        assert_eq!(pt.grant(10, 2, 0, 24, PERM_TYPE_MODESET, &ms2), Ok(()));
        let (pt6, tok6) = pt.acquire(34, 5, 0, 24, &mut out_payload).unwrap();
        assert_eq!(pt6, PERM_TYPE_MODESET);
        pt.commit_acquire(24, tok4);
        assert!(!pt.has_permission(34, 0, PERM_TYPE_MODESET));
        pt.rollback_acquire(34, 5, 24, tok6);
        assert!(!pt.has_permission(34, 0, PERM_TYPE_MODESET));
        assert!(pt.has_permission(33, 0, PERM_TYPE_MODESET));
        assert_eq!(pt.revoke(10, 0, 1 << PERM_TYPE_MODESET, 0), Ok(()));

        // Type-only revoke (dpy_mask == 0) removes all matching permissions regardless of payload.
        assert_eq!(
            pt.grant(10, 2, 0, 22, PERM_TYPE_MODESET, &ms_payload),
            Ok(())
        );
        let (pt7, tok7) = pt.acquire(30, 2, 0, 22, &mut out_payload).unwrap();
        assert_eq!(pt7, PERM_TYPE_MODESET);
        pt.commit_acquire(22, tok7);
        assert_eq!(pt.revoke(10, 0, 1 << PERM_TYPE_MODESET, 0), Ok(()));
        assert!(!pt.has_permission(30, 0, PERM_TYPE_MODESET));
        // Invalid revoke mask rejected.
        assert_eq!(pt.revoke(10, 0, 0x100, 0), Err(EINVAL));
    }

    #[test]
    fn permission_head_layer_scoping_and_multihead_dpy_revoke() {
        let mut pt = PermissionTable::new();
        let mut out_payload = [0u8; PERM_PAYLOAD_BYTES];

        // 1. FLIPPING grant on (disp=0, head=0, layerMask=0x01) authorizes only that head/disp.
        let mut flip = [0u8; PERM_PAYLOAD_BYTES];
        flip[0] = 0x01;
        assert_eq!(pt.grant(10, 2, 0, 40, PERM_TYPE_FLIPPING, &flip), Ok(()));
        let (pt_f, tok_f) = pt.acquire(30, 3, 0, 40, &mut out_payload).unwrap();
        assert_eq!(pt_f, PERM_TYPE_FLIPPING);
        pt.commit_acquire(40, tok_f);

        assert!(pt.has_head_layer_permission(30, 0, 0, 0, 0x01, 0x01));
        assert!(!pt.has_head_layer_permission(30, 0, 0, 1, 0x01, 0x01));
        assert!(!pt.has_head_layer_permission(30, 0, 1, 0, 0x01, 0x01));
        assert!(!pt.has_head_layer_permission(30, 0, 0, 0, 0x01, 0x02));

        // 2. MODESET grant on (disp=0, head=1, dpyIdList=0x02) + (disp=0, head=2, dpyIdList=0x08).
        let mut ms = [0u8; PERM_PAYLOAD_BYTES];
        ms[4] = 0x02; // disp 0, head 1
        ms[8] = 0x08; // disp 0, head 2
        assert_eq!(pt.grant(10, 2, 0, 41, PERM_TYPE_MODESET, &ms), Ok(()));
        let (pt_m, tok_m) = pt.acquire(31, 4, 0, 41, &mut out_payload).unwrap();
        assert_eq!(pt_m, PERM_TYPE_MODESET);
        pt.commit_acquire(41, tok_m);

        assert!(pt.has_head_layer_permission(31, 0, 0, 1, 0x02, 0x01));
        assert!(!pt.has_head_layer_permission(31, 0, 0, 0, 0x02, 0x01));
        assert!(!pt.has_head_layer_permission(31, 0, 0, 1, 0x04, 0x01));
        assert!(pt.has_head_layer_permission(31, 0, 0, 2, 0x08, 0x01));

        // Revoking dpy_mask=0x02 subtracts across all heads: head 1 is revoked while head 2 (0x08) survives.
        assert_eq!(pt.revoke(10, 0, 1 << PERM_TYPE_MODESET, 0x02), Ok(()));
        assert!(!pt.has_head_layer_permission(31, 0, 0, 1, 0x02, 0x01));
        assert!(pt.has_head_layer_permission(31, 0, 0, 2, 0x08, 0x01));
    }

    #[test]
    fn sub_owner_delegation_is_bounded_by_scope_and_revokes_with_parent() {
        let mut pt = PermissionTable::new();
        let mut out_payload = [0u8; PERM_PAYLOAD_BYTES];

        // Owner (10) grants SUB_OWNERSHIP scoped to dpy 0x01 to sub-owner (20).
        let mut sub_p = [0u8; PERM_PAYLOAD_BYTES];
        sub_p[0] = 0x01;
        assert_eq!(
            pt.grant(10, 1, 0, 50, PERM_TYPE_SUB_OWNERSHIP, &sub_p),
            Ok(())
        );
        let (_, tok_sub) = pt.acquire(20, 2, 0, 50, &mut out_payload).unwrap();
        pt.commit_acquire(50, tok_sub);

        // Sub-owner (20) MUST NOT delegate MODESET for another output (dpy 0x02).
        let mut widened = [0u8; PERM_PAYLOAD_BYTES];
        widened[0] = 0x02;
        assert_eq!(
            pt.grant(20, 2, 0, 51, PERM_TYPE_MODESET, &widened),
            Err(EPERM)
        );
        let mut mixed = [0u8; PERM_PAYLOAD_BYTES];
        mixed[4] = 0x03;
        assert_eq!(
            pt.grant(20, 2, 0, 52, PERM_TYPE_MODESET, &mixed),
            Err(EPERM)
        );

        // Sub-owner (20) MAY delegate MODESET within dpy 0x01 and FLIPPING on head 0.
        let mut scoped_ms = [0u8; PERM_PAYLOAD_BYTES];
        scoped_ms[0] = 0x01;
        assert_eq!(
            pt.grant(20, 2, 0, 53, PERM_TYPE_MODESET, &scoped_ms),
            Ok(())
        );
        let (_, tok_ms) = pt.acquire(30, 3, 0, 53, &mut out_payload).unwrap();
        pt.commit_acquire(53, tok_ms);

        let mut scoped_fl = [0u8; PERM_PAYLOAD_BYTES];
        scoped_fl[0] = 0x01;
        assert_eq!(
            pt.grant(20, 2, 0, 54, PERM_TYPE_FLIPPING, &scoped_fl),
            Ok(())
        );
        let (_, tok_fl) = pt.acquire(31, 4, 0, 54, &mut out_payload).unwrap();
        pt.commit_acquire(54, tok_fl);

        assert!(pt.has_head_layer_permission(30, 0, 0, 0, 0x01, 0x01));
        assert!(!pt.has_head_layer_permission(30, 0, 0, 0, 0x02, 0x01));
        assert!(pt.has_head_layer_permission(31, 0, 0, 0, 0x01, 0x01));
        assert!(
            !pt.has_head_layer_permission(31, 0, 0, 0, 0x02, 0x01),
            "FLIPPING delegated by display-limited SUB_OWNER must not authorize other outputs"
        );

        // Revoking the parent's SUB_OWNERSHIP cascades to delegated MODESET & FLIPPING grants.
        assert_eq!(pt.revoke(10, 0, 1 << PERM_TYPE_SUB_OWNERSHIP, 0x01), Ok(()));
        assert!(!pt.has_head_layer_permission(20, 0, 0, 0, 0x01, 0x01));
        assert!(!pt.has_head_layer_permission(30, 0, 0, 0, 0x01, 0x01));
        assert!(!pt.has_head_layer_permission(31, 0, 0, 0, 0x01, 0x01));
    }

    #[test]
    fn deferred_fifo_register_unregister_and_cleanup() {
        let mut reg = DeferredFifoRegistry::new();
        assert_eq!(reg.register(0, 1, 5), Err(EINVAL));
        assert_eq!(reg.register(10, 1, 5), Err(EOPNOTSUPP));
        assert!(!reg.exists(10, 1, 1));
        assert_eq!(reg.unregister(10, 1, 1), Err(EINVAL));
    }

    #[test]
    fn swap_group_full_lifecycle_and_sharing() {
        let mut sg = SwapGroupRegistry::new();
        let mut masks = [0u32; 8];
        masks[0] = 0x1;
        // Rejected when num_disps == 0.
        assert_eq!(sg.alloc(10, 1, 0, &masks, 0, 0), Err(EINVAL));
        // Accepted when num_disps == 1, num_heads == 1.
        let h = sg.alloc(10, 1, 0, &masks, 1, 1).unwrap();
        assert_eq!(sg.join(10, 1, h, 77), Ok(()));
        assert_eq!(sg.set_clip_list(10, 1, h, 4), Ok(()));
        assert_eq!(sg.grant(10, 1, h, 99), Ok(()));
        assert_eq!(sg.grant_rm_device(99), Ok(0));
        let (ah, tok0) = sg.acquire(20, 2, 0, 99).unwrap();
        // Reserved slot cannot be re-acquired before commit/rollback.
        assert_eq!(sg.acquire(20, 2, 0, 99), Err(EINVAL));
        // Rollback un-reserves exact slot for retry even if acquirer device tore down first.
        sg.release_device(20, 2);
        sg.rollback_acquire(99, 20, 2, ah, tok0);
        let (ah, tok1) = sg.acquire(20, 3, 0, 99).unwrap();
        sg.commit_acquire(99, tok1);
        assert_eq!(sg.join(20, 3, ah, 88), Ok(()));
        // Releasing acquired handle removes its memberships without needing explicit leave.
        assert_eq!(sg.release(20, 3, ah), Ok(()));
        assert_eq!(sg.leave(10, 1, h, 77), Ok(()));
        assert_eq!(sg.free(10, 1, h), Ok(()));
        assert_eq!(sg.free(10, 1, h), Err(EINVAL));
        // Freeing group during in-flight acquire copyout prevents rollback from resurrecting grant,
        // and stale rollback must not clear a newer acquisition's reservation on the same grant_file_id.
        let h2 = sg.alloc(10, 1, 0, &masks, 1, 1).unwrap();
        assert_eq!(sg.grant(10, 1, h2, 100), Ok(()));
        let (ah2, tok2) = sg.acquire(20, 2, 0, 100).unwrap();
        assert_eq!(sg.free(10, 1, h2), Ok(()));
        let h3 = sg.alloc(10, 1, 0, &masks, 1, 1).unwrap();
        assert_eq!(sg.grant(10, 1, h3, 100), Ok(()));
        let (_ah3, tok3) = sg.acquire(20, 3, 0, 100).unwrap();
        sg.rollback_acquire(100, 20, 2, ah2, tok2);
        // Reservation for tok3 must still be held (not cleared by stale tok2 rollback).
        assert_eq!(sg.acquire(20, 4, 0, 100), Err(EINVAL));
        sg.commit_acquire(100, tok3);
        assert_eq!(sg.grant_rm_device(100), Err(EINVAL));
    }

    #[test]
    fn dpms_table_holds_only_displays_away_from_the_default() {
        let mut st = DisplayControlState::new();
        let (on, _) = dpy_attr_spec(29).unwrap();
        let off = on + 2;
        // every slot in use, by distinct (device, display) pairs
        for i in 0..64u32 {
            assert_eq!(st.set_dpy_attr(i / 32, 1 << (i % 32), 29, off), Ok(()));
        }
        assert_eq!(st.set_dpy_attr(2, 1, 29, off), Err(ENOSPC));
        // the default needs no slot, and no write of it can fail for lack of one
        assert_eq!(st.set_dpy_attr(2, 1, 29, on), Ok(()));
        // a display put back to the default (a failed power call, or DPMS on) gives its slot to the next one
        assert_eq!(st.set_dpy_attr(0, 1, 29, on), Ok(()));
        assert_eq!(st.get_dpy_attr(0, 1, 29), Ok(on));
        assert_eq!(st.set_dpy_attr(2, 1, 29, off), Ok(()));
        assert_eq!(st.get_dpy_attr(2, 1, 29), Ok(off));
        assert_eq!(st.get_dpy_attr(0, 2, 29), Ok(off));
    }

    #[test]
    fn display_attrs_vblank_and_mux_state() {
        let mut st = DisplayControlState::new();
        assert_eq!(st.set_dpy_attr(0, 1, 0, 50), Err(EOPNOTSUPP)); // BacklightBrightness unsupported
        assert_eq!(st.get_dpy_attr(0, 1, 0), Ok(100)); // unchanged default
        assert_eq!(st.get_dpy_attr(0, 1, 17), Ok(0)); // CurrentColorRange
        assert_eq!(st.get_dpy_attr(0, 1, 19), Ok(2)); // DigitalSignal = DISPLAYPORT
        assert_eq!(st.get_dpy_attr(0, 1, 10), Ok(0)); // DigitalVibrance default
        assert_eq!(st.set_dpy_attr(0, 1, 10, 256), Err(EOPNOTSUPP));
        assert_eq!(st.get_dpy_attr(0, 1, 10), Ok(0)); // unchanged default
        assert_eq!(st.set_dpy_attr(0, 1, 10, 5000), Err(EINVAL)); // out of range
        assert_eq!(st.set_dpy_attr(0, 1, 1, 10), Err(EPERM)); // Scanline read-only
        assert_eq!(st.get_dpy_attr(0, 1, 99), Err(EINVAL));

        assert_eq!(st.get_disp_attr(0, 1, 1), Ok(0));
        assert_eq!(st.set_disp_attr(0, 1, 1, 42), Err(EOPNOTSUPP));
        assert_eq!(st.get_disp_attr(0, 1, 1), Ok(0)); // unchanged default
        assert_eq!(st.set_disp_attr(0, 1, 0, 1), Err(EPERM)); // Backlight read-only
        assert_eq!(st.set_disp_attr(0, 1, 1, -1), Err(EINVAL)); // out of range

        let vs = st.enable_vblank_sync(10, 1, 0, 0).unwrap();
        assert_eq!(st.disable_vblank_sync(10, 1, 0, vs), Ok(()));

        assert_eq!(st.get_mux_state(0), Ok(1));
        assert_eq!(st.switch_mux(0, 2), Err(EOPNOTSUPP));
        assert_eq!(st.get_mux_state(0), Ok(1));
        assert_eq!(st.switch_mux(0, 0), Ok(()));
        assert_eq!(st.get_mux_state(0), Ok(1));
        assert_eq!(st.switch_mux(0, 3), Err(EINVAL));
    }

    #[test]
    fn crc32_notifier_decoder_matches_stock_580_nvkms_dma() {
        // Exact stock 580.178.04 clc37dcrcnotif.h descriptors:
        // STATUS_0: DONE=0:0, OVERFLOW=5:3, COUNT=27:16; ENTRY0: words 11..=13, stride 10.
        let count_f = Crc32BitField {
            word_offset: 0,
            base_bit: 16,
            extent_bit: 27,
        };
        let overflow_f = Crc32BitField {
            word_offset: 0,
            base_bit: 3,
            extent_bit: 5,
        };
        let comp_f = Crc32BitField {
            word_offset: 11,
            base_bit: 0,
            extent_bit: 31,
        };
        let rg_f = Crc32BitField {
            word_offset: 12,
            base_bit: 0,
            extent_bit: 31,
        };
        let out_f = Crc32BitField {
            word_offset: 13,
            base_bit: 0,
            extent_bit: 31,
        };
        let mut words = [0u32; 16];
        words[0] = (1u32 << 16) | 1u32; // COUNT=1, DONE=1, OVERFLOW=0
        words[11] = 0x1122_3344;
        words[12] = 0x5566_7788;
        words[13] = 0x99aa_bbcc;
        let (cnt, snap) =
            decode_crc32_notifier(&words, 10, 1, 0, count_f, overflow_f, comp_f, rg_f, out_f)
                .unwrap();
        assert_eq!(cnt, 1);
        let snap = snap.unwrap();
        assert_eq!(snap.compositor_crc32, 0x1122_3344);
        assert_eq!(snap.raster_generator_crc32, 0x5566_7788);
        assert_eq!(snap.output_crc32, 0x99aa_bbcc);

        // Overflow flag (bits 5:3) aborts readout with count=0, matching nvkms-dma.c:428-438.
        let mut overflow_words = words;
        overflow_words[0] = (1u32 << 16) | (1u32 << 3) | 1u32; // COMPOSITOR_OVERFLOW
        assert_eq!(
            decode_crc32_notifier(
                &overflow_words,
                10,
                1,
                0,
                count_f,
                overflow_f,
                comp_f,
                rg_f,
                out_f,
            ),
            Ok((0, None))
        );
    }
    #[test]
    fn vblank_sync_and_sem_share_the_slot_and_handle_rules() {
        let mut state = DisplayControlState::new();
        // Sync: first handle is 1, a second is 2.
        assert_eq!(state.enable_vblank_sync(1, 2, 0, 3), Ok(1));
        assert_eq!(state.active_vblank_syncs_for_head(0, 3), 1);
        assert_eq!(state.enable_vblank_sync(1, 2, 0, 3), Ok(2));
        assert_eq!(state.active_vblank_syncs_for_head(0, 3), 2);
        // Wrong file/head/handle is EINVAL and does not free the slot.
        assert_eq!(state.disable_vblank_sync(9, 2, 3, 1), Err(EINVAL));
        assert_eq!(state.disable_vblank_sync(1, 2, 4, 1), Err(EINVAL));
        assert_eq!(state.disable_vblank_sync(1, 2, 3, 99), Err(EINVAL));
        assert_eq!(state.active_vblank_syncs_for_head(0, 3), 2);
        assert_eq!(state.disable_vblank_sync(1, 2, 3, 1), Ok(()));
        assert_eq!(state.active_vblank_syncs_for_head(0, 3), 1);
    }

    #[test]
    fn vblank_handles_wrap_without_zero_and_tables_exhaust() {
        let mut state = DisplayControlState::new();
        state.next_vblank_sync_handle = u32::MAX;
        assert_eq!(state.enable_vblank_sync(1, 2, 0, 0), Ok(u32::MAX));
        assert_eq!(state.enable_vblank_sync(1, 2, 0, 0), Ok(1));
        for _ in 2..MAX_VBLANK_SYNC_OBJS {
            assert!(state.enable_vblank_sync(1, 2, 0, 0).is_ok());
        }
        assert_eq!(state.enable_vblank_sync(1, 2, 0, 0), Err(ENOSPC));
    }

    #[test]
    fn exclusive_owner_grants_survive_coexisting_sub_owner_scope_and_revoke() {
        let mut perms = PermissionTable::new();
        let mut out = [0u8; PERM_PAYLOAD_BYTES];

        // DRM (file 1) grants SUB_OWNERSHIP limited to display bit 0x1 to exclusive owner A (file 2).
        let mut sub_pay = [0u8; PERM_PAYLOAD_BYTES];
        sub_pay[0] = 0x01;
        assert_eq!(
            perms.grant_with_authority(1, 10, 0, 100, PERM_TYPE_SUB_OWNERSHIP, &sub_pay, false),
            Ok(())
        );
        let (_, tok) = perms.acquire(2, 20, 0, 100, &mut out).unwrap();
        perms.commit_acquire(100, tok);

        // Exclusive owner A (file 2) grants MODESET on display bit 0x2 under owner authority (`from_sub_owner = false`):
        // must NOT be rejected by its narrower SUB_OWNER display scope.
        let mut ms_pay = [0u8; PERM_PAYLOAD_BYTES];
        ms_pay[0] = 0x02;
        assert_eq!(
            perms.grant_with_authority(2, 20, 0, 101, PERM_TYPE_MODESET, &ms_pay, false),
            Ok(())
        );
        let (_, tok2) = perms.acquire(3, 30, 0, 101, &mut out).unwrap();
        perms.commit_acquire(101, tok2);
        assert!(perms.has_head_layer_permission(3, 0, 0, 0, 0x02, 0));

        // Revoking A's SUB_OWNER acquisition must NOT wipe A's independently owner-issued MODESET acquisition.
        assert_eq!(
            perms.revoke(1, 0, 1u32 << PERM_TYPE_SUB_OWNERSHIP, 0),
            Ok(())
        );
        assert!(perms.has_head_layer_permission(3, 0, 0, 0, 0x02, 0));
    }

    #[test]
    fn sub_owner_partial_revoke_preserves_independent_issuer_and_blocks_reacquired_flipping() {
        let mut perms = PermissionTable::new();
        let mut out = [0u8; PERM_PAYLOAD_BYTES];

        // Issuer A (file 1) grants SUB_OWNERSHIP on display 0x01 to B (file 2).
        let mut sub_a = [0u8; PERM_PAYLOAD_BYTES];
        sub_a[0] = 0x01;
        assert_eq!(
            perms.grant_with_authority(1, 10, 0, 100, PERM_TYPE_SUB_OWNERSHIP, &sub_a, false),
            Ok(())
        );
        let (_, tok_a) = perms.acquire(2, 20, 0, 100, &mut out).unwrap();
        assert!(perms.commit_acquire(100, tok_a));

        // Independent issuer D (file 4) grants SUB_OWNERSHIP on display 0x02 to B (file 2).
        let mut sub_d = [0u8; PERM_PAYLOAD_BYTES];
        sub_d[0] = 0x02;
        assert_eq!(
            perms.grant_with_authority(4, 40, 0, 101, PERM_TYPE_SUB_OWNERSHIP, &sub_d, false),
            Ok(())
        );
        let (_, tok_d) = perms.acquire(2, 20, 0, 101, &mut out).unwrap();
        assert!(perms.commit_acquire(101, tok_d));

        // B delegates both MODESET (displays 0x01 | 0x02) and FLIPPING (head 0 layer 0x1) to C (file 3).
        let mut ms_pay = [0u8; PERM_PAYLOAD_BYTES];
        ms_pay[0] = 0x03;
        assert_eq!(
            perms.grant_with_authority(2, 20, 0, 102, PERM_TYPE_MODESET, &ms_pay, true),
            Ok(())
        );
        let (_, tok_ms) = perms.acquire(3, 30, 0, 102, &mut out).unwrap();
        assert!(perms.commit_acquire(102, tok_ms));

        let mut flip_pay = [0u8; PERM_PAYLOAD_BYTES];
        flip_pay[0] = 0x01;
        assert_eq!(
            perms.grant_with_authority(2, 20, 0, 103, PERM_TYPE_FLIPPING, &flip_pay, true),
            Ok(())
        );
        let (_, tok_fl) = perms.acquire(3, 30, 0, 103, &mut out).unwrap();
        assert!(perms.commit_acquire(103, tok_fl));

        assert!(perms.has_head_layer_permission(3, 0, 0, 0, 0x01, 0));
        assert!(perms.has_head_layer_permission(3, 0, 0, 0, 0x02, 0));
        assert!(perms.has_head_layer_permission(3, 0, 0, 0, 0x01, 0x01));
        assert!(perms.has_head_layer_permission(3, 0, 0, 0, 0x02, 0x01));

        // A revokes its entire SUB_OWNERSHIP (dpy_mask = 0). D's 0x02 grant still stands,
        // so C must lose 0x01 (both MODESET and FLIPPING) while keeping 0x02 intact.
        assert_eq!(
            perms.revoke(1, 0, 1u32 << PERM_TYPE_SUB_OWNERSHIP, 0),
            Ok(())
        );
        assert!(!perms.has_head_layer_permission(3, 0, 0, 0, 0x01, 0));
        assert!(perms.has_head_layer_permission(3, 0, 0, 0, 0x02, 0));
        assert!(!perms.has_head_layer_permission(3, 0, 0, 0, 0x01, 0x01));
        assert!(perms.has_head_layer_permission(3, 0, 0, 0, 0x02, 0x01));

        // Even if A later re-grants 0x01 to B, C's previously narrowed FLIPPING and MODESET
        // rows must NOT revive access to 0x01.
        assert_eq!(
            perms.grant_with_authority(1, 10, 0, 104, PERM_TYPE_SUB_OWNERSHIP, &sub_a, false),
            Ok(())
        );
        let (_, tok_a2) = perms.acquire(2, 20, 0, 104, &mut out).unwrap();
        assert!(perms.commit_acquire(104, tok_a2));
        assert!(!perms.has_head_layer_permission(3, 0, 0, 0, 0x01, 0));
        assert!(!perms.has_head_layer_permission(3, 0, 0, 0, 0x01, 0x01));
        assert!(perms.has_head_layer_permission(3, 0, 0, 0, 0x02, 0x01));

        // Closing D's file removes D's 0x02 sub-ownership and permanently drops C's remaining 0x02.
        perms.release_file(4);
        assert!(!perms.has_head_layer_permission(3, 0, 0, 0, 0x02, 0));
        assert!(!perms.has_head_layer_permission(3, 0, 0, 0, 0x02, 0x01));
    }

    #[test]
    fn commit_acquire_returns_false_when_parent_revoked_in_flight() {
        let mut perms = PermissionTable::new();
        let mut out = [0u8; PERM_PAYLOAD_BYTES];

        let mut sub_pay = [0u8; PERM_PAYLOAD_BYTES];
        sub_pay[0] = 0x01;
        assert_eq!(
            perms.grant_with_authority(1, 10, 0, 100, PERM_TYPE_SUB_OWNERSHIP, &sub_pay, false),
            Ok(())
        );
        let (_, tok_sub) = perms.acquire(2, 20, 0, 100, &mut out).unwrap();
        assert!(perms.commit_acquire(100, tok_sub));

        let mut ms_pay = [0u8; PERM_PAYLOAD_BYTES];
        ms_pay[0] = 0x01;
        assert_eq!(
            perms.grant_with_authority(2, 20, 0, 101, PERM_TYPE_MODESET, &ms_pay, true),
            Ok(())
        );
        let (_, tok_ms) = perms.acquire(3, 30, 0, 101, &mut out).unwrap();

        // Parent revokes B's SUB_OWNERSHIP before C commits the reply copyout.
        assert_eq!(
            perms.revoke(1, 0, 1u32 << PERM_TYPE_SUB_OWNERSHIP, 0),
            Ok(())
        );
        assert!(!perms.commit_acquire(101, tok_ms));
        assert!(!perms.has_head_layer_permission(3, 0, 0, 0, 0x01, 0));
    }

    #[test]
    fn commit_acquire_returns_false_when_parent_partially_revoked_in_flight() {
        let mut perms = PermissionTable::new();
        let mut out = [0u8; PERM_PAYLOAD_BYTES];

        let mut sub_pay = [0u8; PERM_PAYLOAD_BYTES];
        sub_pay[0] = 0x07;
        assert_eq!(
            perms.grant_with_authority(1, 10, 0, 200, PERM_TYPE_SUB_OWNERSHIP, &sub_pay, false),
            Ok(())
        );
        let (_, tok_sub) = perms.acquire(2, 20, 0, 200, &mut out).unwrap();
        assert!(perms.commit_acquire(200, tok_sub));

        // C starts acquiring MODESET for displays 0x03; D starts acquiring 0x04 (disjoint).
        let mut ms_c = [0u8; PERM_PAYLOAD_BYTES];
        ms_c[0] = 0x03;
        assert_eq!(
            perms.grant_with_authority(2, 20, 0, 201, PERM_TYPE_MODESET, &ms_c, true),
            Ok(())
        );
        let (_, tok_c) = perms.acquire(3, 30, 0, 201, &mut out).unwrap();

        let mut ms_d = [0u8; PERM_PAYLOAD_BYTES];
        ms_d[0] = 0x04;
        assert_eq!(
            perms.grant_with_authority(2, 20, 0, 202, PERM_TYPE_MODESET, &ms_d, true),
            Ok(())
        );
        let (_, tok_d) = perms.acquire(4, 40, 0, 202, &mut out).unwrap();

        // Parent partially revokes display 0x01 from B while C and D are pending commit.
        assert_eq!(
            perms.revoke(1, 0, 1u32 << PERM_TYPE_SUB_OWNERSHIP, 0x01),
            Ok(())
        );
        // C's tentative row overlapped revoked display 0x01 -> canceled so reply cannot overstate.
        assert!(!perms.commit_acquire(201, tok_c));
        assert!(!perms.has_head_layer_permission(3, 0, 0, 0, 0x01, 0));
        assert!(!perms.has_head_layer_permission(3, 0, 0, 0, 0x02, 0));
        // D's disjoint tentative row still commits cleanly.
        assert!(perms.commit_acquire(202, tok_d));
        assert!(perms.has_head_layer_permission(4, 0, 0, 0, 0x04, 0));
    }

    #[test]
    fn partial_revoke_preserves_unrevoked_displays_for_device_wide_sub_owner() {
        let mut perms = PermissionTable::new();
        let mut out = [0u8; PERM_PAYLOAD_BYTES];

        let zero_pay = [0u8; PERM_PAYLOAD_BYTES];
        assert_eq!(
            perms.grant_with_authority(1, 10, 0, 300, PERM_TYPE_SUB_OWNERSHIP, &zero_pay, false),
            Ok(())
        );
        let (_, tok_sub) = perms.acquire(2, 20, 0, 300, &mut out).unwrap();
        assert!(perms.commit_acquire(300, tok_sub));

        assert_eq!(
            perms.revoke(1, 0, 1u32 << PERM_TYPE_SUB_OWNERSHIP, 0x01),
            Ok(())
        );
        assert!(!perms.has_head_layer_permission(2, 0, 0, 0, 0x01, 0));
        assert!(perms.has_head_layer_permission(2, 0, 0, 0, 0x02, 0));
        // Full revoke of remaining authority clears the row.
        assert_eq!(
            perms.revoke(1, 0, 1u32 << PERM_TYPE_SUB_OWNERSHIP, 0),
            Ok(())
        );
        assert!(!perms.has_head_layer_permission(2, 0, 0, 0, 0x02, 0));
    }

    #[test]
    fn direct_modeset_partial_revoke_cancels_pending_acquire_and_preserves_narrowed_grant() {
        let mut perms = PermissionTable::new();
        let mut out = [0u8; PERM_PAYLOAD_BYTES];

        // Grant MODESET for displays 0x03 (overlapping revoke) and 0x04 (disjoint).
        let mut ms_overlap = [0u8; PERM_PAYLOAD_BYTES];
        ms_overlap[0] = 0x03;
        assert_eq!(
            perms.grant(1, 10, 0, 400, PERM_TYPE_MODESET, &ms_overlap),
            Ok(())
        );
        let (_, tok_overlap) = perms.acquire(2, 20, 0, 400, &mut out).unwrap();

        let mut ms_disjoint = [0u8; PERM_PAYLOAD_BYTES];
        ms_disjoint[0] = 0x04;
        assert_eq!(
            perms.grant(1, 10, 0, 401, PERM_TYPE_MODESET, &ms_disjoint),
            Ok(())
        );
        let (_, tok_disjoint) = perms.acquire(3, 30, 0, 401, &mut out).unwrap();

        // Direct masked MODESET revoke removes bit 0x01 while both acquires are pending commit.
        assert_eq!(perms.revoke(1, 0, 1u32 << PERM_TYPE_MODESET, 0x01), Ok(()));

        // Overlapping tentative acquire must cancel (its reply payload held 0x03), while its
        // grant stays narrowed to 0x02 and becomes un-reserved for a clean retry.
        assert!(!perms.commit_acquire(400, tok_overlap));
        assert!(!perms.has_head_layer_permission(2, 0, 0, 0, 0x01, 0));
        assert!(!perms.has_head_layer_permission(2, 0, 0, 0, 0x02, 0));

        // Disjoint tentative acquire still commits normally.
        assert!(perms.commit_acquire(401, tok_disjoint));
        assert!(perms.has_head_layer_permission(3, 0, 0, 0, 0x04, 0));

        // Retrying the narrowed grant acquires only remaining display 0x02.
        let mut retry_out = [0u8; PERM_PAYLOAD_BYTES];
        let (_, tok_retry) = perms.acquire(2, 20, 0, 400, &mut retry_out).unwrap();
        assert_eq!(retry_out[0], 0x02);
        assert!(perms.commit_acquire(400, tok_retry));
        assert!(!perms.has_head_layer_permission(2, 0, 0, 0, 0x01, 0));
        assert!(perms.has_head_layer_permission(2, 0, 0, 0, 0x02, 0));
    }

    #[test]
    fn head_layer_permission_rejects_heads_above_payload_stride_without_oob_or_aliasing() {
        let mut perms = PermissionTable::new();
        let mut out = [0u8; PERM_PAYLOAD_BYTES];

        let mut ms = [0u8; PERM_PAYLOAD_BYTES];
        ms[16] = 0x01; // (disp_idx = 1, head = 0)
        assert_eq!(perms.grant(1, 10, 0, 500, PERM_TYPE_MODESET, &ms), Ok(()));
        let (_, tok) = perms.acquire(2, 20, 0, 500, &mut out).unwrap();
        assert!(perms.commit_acquire(500, tok));

        // Valid slot (disp_idx=1, head=0) passes; out-of-stride heads 4..8 must NOT alias or panic.
        assert!(perms.has_head_layer_permission(2, 0, 1, 0, 0x01, 0));
        assert!(!perms.has_head_layer_permission(2, 0, 0, 4, 0x01, 0));
        assert!(!perms.has_head_layer_permission(2, 0, 7, 4, 0x01, 0));
        assert!(!perms.has_head_layer_permission(2, 0, 7, 7, 0x01, 0));
    }

    #[test]
    fn unresolved_head_display_zero_never_matches_scoped_grants() {
        let mut perms = PermissionTable::new();
        let mut out = [0u8; PERM_PAYLOAD_BYTES];

        // 1. Display-scoped SUB_OWNERSHIP must not match head_dpy_mask == 0.
        let mut sub_scoped = [0u8; PERM_PAYLOAD_BYTES];
        sub_scoped[0] = 0x01;
        assert_eq!(
            perms.grant_with_authority(1, 10, 0, 600, PERM_TYPE_SUB_OWNERSHIP, &sub_scoped, false),
            Ok(())
        );
        let (_, tok_sub) = perms.acquire(2, 20, 0, 600, &mut out).unwrap();
        assert!(perms.commit_acquire(600, tok_sub));
        assert!(!perms.has_head_layer_permission(2, 0, 0, 0, 0, 0));

        // 2. Display-scoped MODESET must not match head_dpy_mask == 0.
        let mut ms = [0u8; PERM_PAYLOAD_BYTES];
        ms[0] = 0x01;
        assert_eq!(
            perms.grant_with_authority(1, 10, 0, 601, PERM_TYPE_MODESET, &ms, false),
            Ok(())
        );
        let (_, tok_ms) = perms.acquire(3, 30, 0, 601, &mut out).unwrap();
        assert!(perms.commit_acquire(601, tok_ms));
        assert!(!perms.has_head_layer_permission(3, 0, 0, 0, 0, 0));

        // 3. Sub-owner-delegated FLIPPING under a scoped sub-owner must not match head_dpy_mask == 0.
        let mut flip = [0u8; PERM_PAYLOAD_BYTES];
        flip[0] = 0x01;
        assert_eq!(
            perms.grant_with_authority(2, 20, 0, 602, PERM_TYPE_FLIPPING, &flip, true),
            Ok(())
        );
        let (_, tok_fl) = perms.acquire(4, 40, 0, 602, &mut out).unwrap();
        assert!(perms.commit_acquire(602, tok_fl));
        assert!(!perms.has_head_layer_permission(4, 0, 0, 0, 0, 0x01));

        // 4. Direct owner FLIPPING (unscoped by display) and genuinely unscoped device-wide
        // SUB_OWNERSHIP DO authorize head_dpy_mask == 0, unless partially revoked.
        assert_eq!(
            perms.grant_with_authority(1, 10, 0, 603, PERM_TYPE_FLIPPING, &flip, false),
            Ok(())
        );
        let (_, tok_direct_fl) = perms.acquire(5, 50, 0, 603, &mut out).unwrap();
        assert!(perms.commit_acquire(603, tok_direct_fl));
        assert!(perms.has_head_layer_permission(5, 0, 0, 0, 0, 0x01));

        let zero_pay = [0u8; PERM_PAYLOAD_BYTES];
        assert_eq!(
            perms.grant_with_authority(1, 10, 0, 604, PERM_TYPE_SUB_OWNERSHIP, &zero_pay, false),
            Ok(())
        );
        let (_, tok_wide) = perms.acquire(6, 60, 0, 604, &mut out).unwrap();
        assert!(perms.commit_acquire(604, tok_wide));
        assert!(perms.has_head_layer_permission(6, 0, 0, 0, 0, 0));

        // Partial revoke narrows device-wide sub-owner -> no longer unscoped on head_dpy_mask == 0.
        assert_eq!(
            perms.revoke(1, 0, 1u32 << PERM_TYPE_SUB_OWNERSHIP, 0x01),
            Ok(())
        );
        assert!(!perms.has_head_layer_permission(6, 0, 0, 0, 0, 0));
    }

    #[test]
    fn partial_parent_revoke_keeps_narrowed_grant_and_cascades_nested_sub_ownership() {
        let mut perms = PermissionTable::new();
        let mut out = [0u8; PERM_PAYLOAD_BYTES];

        // 1. Partial parent revoke canceling an in-flight acquire preserves narrowed grant for retry.
        let mut sub_ab = [0u8; PERM_PAYLOAD_BYTES];
        sub_ab[0] = 0x03;
        assert_eq!(
            perms.grant_with_authority(1, 10, 0, 700, PERM_TYPE_SUB_OWNERSHIP, &sub_ab, false),
            Ok(())
        );
        let (_, tok_b) = perms.acquire(2, 20, 0, 700, &mut out).unwrap();
        assert!(perms.commit_acquire(700, tok_b));

        let mut ms_c = [0u8; PERM_PAYLOAD_BYTES];
        ms_c[0] = 0x03;
        assert_eq!(
            perms.grant_with_authority(2, 20, 0, 701, PERM_TYPE_MODESET, &ms_c, true),
            Ok(())
        );
        let (_, tok_c1) = perms.acquire(3, 30, 0, 701, &mut out).unwrap();
        assert_eq!(out[0], 0x03);
        assert_eq!(
            perms.revoke(1, 0, 1u32 << PERM_TYPE_SUB_OWNERSHIP, 0x01),
            Ok(())
        );
        // C's tentative acquire with old 0x03 payload is canceled and un-reserves the grant,
        // leaving narrowed 0x02 grant intact so C can retry and succeed for 0x02 only.
        assert!(!perms.commit_acquire(701, tok_c1));
        assert_eq!(perms.grant_rm_device(701), Ok(0));
        let (_, tok_c2) = perms.acquire(3, 30, 0, 701, &mut out).unwrap();
        assert_eq!(out[0], 0x02);
        assert!(perms.commit_acquire(701, tok_c2));
        assert!(!perms.has_head_layer_permission(3, 0, 0, 0, 0x01, 0));
        assert!(perms.has_head_layer_permission(3, 0, 0, 0, 0x02, 0));

        // 2. Two-level SUB_OWNERSHIP chain A(1) -> B(2) -> E(4) -> F(5): revoking B also
        // narrows E's SUB_OWNERSHIP and F's downstream MODESET.
        let mut sub_be = [0u8; PERM_PAYLOAD_BYTES];
        // Display 1 was revoked. A disjoint grant must not reserve the grant fd.
        sub_be[0] = 0x01;
        assert_eq!(
            perms.grant_with_authority(2, 20, 0, 702, PERM_TYPE_SUB_OWNERSHIP, &sub_be, true),
            Err(EPERM)
        );
        sub_be[0] = 0x02;
        assert_eq!(
            perms.grant_with_authority(2, 20, 0, 702, PERM_TYPE_SUB_OWNERSHIP, &sub_be, true),
            Ok(())
        );
        let (_, tok_e) = perms.acquire(4, 40, 0, 702, &mut out).unwrap();
        assert!(perms.commit_acquire(702, tok_e));
        assert!(perms.has_head_layer_permission(4, 0, 0, 0, 0x02, 0));

        let mut ms_ef = [0u8; PERM_PAYLOAD_BYTES];
        ms_ef[0] = 0x02;
        assert_eq!(
            perms.grant_with_authority(4, 40, 0, 703, PERM_TYPE_MODESET, &ms_ef, true),
            Ok(())
        );
        let (_, tok_f) = perms.acquire(5, 50, 0, 703, &mut out).unwrap();
        assert!(perms.commit_acquire(703, tok_f));
        assert!(perms.has_head_layer_permission(5, 0, 0, 0, 0x02, 0));

        // Now A revokes remaining 0x02 from B: must cascade through E and F.
        assert_eq!(
            perms.revoke(1, 0, 1u32 << PERM_TYPE_SUB_OWNERSHIP, 0x02),
            Ok(())
        );
        assert!(!perms.has_head_layer_permission(4, 0, 0, 0, 0x02, 0));
        assert!(!perms.has_head_layer_permission(5, 0, 0, 0, 0x02, 0));
        assert!(!perms.has_permission(5, 0, PERM_TYPE_MODESET));
    }

    #[test]
    fn nested_scope_requires_a_root_and_an_effective_display() {
        let mut p = PermissionTable::new();
        let mut out = [0; PERM_PAYLOAD_BYTES];
        let kind = PERM_TYPE_SUB_OWNERSHIP;
        for (owner, user, fd, mask, delegated) in [
            (1, 2, 101, 3, false),
            (2, 3, 102, 3, true),
            (3, 2, 103, 3, true),
            (4, 3, 104, 2, false),
            (2, 5, 105, 1, true),
        ] {
            let mut payload = [0; PERM_PAYLOAD_BYTES];
            if user == 5 {
                // The parent holds 0x03. A mixed mask must not reach acquire.
                payload[0] = 0x05;
                assert_eq!(
                    p.grant_with_authority(owner, 1, 0, fd, kind, &payload, delegated),
                    Err(EPERM)
                );
            }
            payload[0] = mask;
            p.grant_with_authority(owner, 1, 0, fd, kind, &payload, delegated)
                .unwrap();
            let (_, token) = p.acquire(user, 1, 0, fd, &mut out).unwrap();
            assert_eq!(out[0], mask);
            assert!(p.commit_acquire(fd, token));
        }
        p.revoke(1, 0, 1 << kind, 1).unwrap();
        assert!(!p.has_permission(5, 0, kind));
        p.revoke(1, 0, 1 << kind, 0).unwrap();
        for user in [2, 3] {
            assert_eq!(p.sub_owner_dpy_scope(user, 0), Some(2));
        }
        p.revoke(4, 0, 1 << kind, 0).unwrap();
        for user in [2, 3] {
            assert!(!p.has_permission(user, 0, kind));
        }
    }

    #[test]
    fn wildcard_grant_survives_partial_revoke_during_acquire() {
        let mut p = PermissionTable::new();
        let mut out = [0; PERM_PAYLOAD_BYTES];
        let kind = PERM_TYPE_SUB_OWNERSHIP;
        p.grant_with_authority(1, 1, 0, 101, kind, &out, false)
            .unwrap();
        let (_, token) = p.acquire(2, 1, 0, 101, &mut out).unwrap();
        assert_eq!(crate::le::idx::u32(&out, 0), 0);
        p.revoke(1, 0, 1 << kind, 1).unwrap();
        assert!(!p.commit_acquire(101, token));
        let (_, retry) = p.acquire(2, 1, 0, 101, &mut out).unwrap();
        assert_eq!(crate::le::idx::u32(&out, 0), !1);
        assert!(p.commit_acquire(101, retry));
        assert_eq!(p.sub_owner_dpy_scope(2, 0), Some(!1));
    }

    #[test]
    fn effective_acquire_dpy_scope_intersects_live_parent_for_modeset_and_flipping() {
        let mut p = PermissionTable::new();
        let mut out = [0u8; PERM_PAYLOAD_BYTES];
        let mut sub_pay = [0u8; PERM_PAYLOAD_BYTES];
        let mut ms_pay = [0u8; PERM_PAYLOAD_BYTES];
        let mut fl_pay = [0u8; PERM_PAYLOAD_BYTES];
        sub_pay[0] = 0x03;
        ms_pay[0] = 0x03;
        fl_pay[0] = 0x01;
        p.grant_with_authority(1, 10, 0, 900, PERM_TYPE_SUB_OWNERSHIP, &sub_pay, false)
            .unwrap();
        let (_, tok_sub) = p.acquire(2, 20, 0, 900, &mut out).unwrap();
        assert!(p.commit_acquire(900, tok_sub));
        p.grant_with_authority(2, 20, 0, 901, PERM_TYPE_MODESET, &ms_pay, true)
            .unwrap();
        let (_, tok_ms) = p.acquire(3, 30, 0, 901, &mut out).unwrap();
        assert!(p.commit_acquire(901, tok_ms));
        p.grant_with_authority(2, 20, 0, 902, PERM_TYPE_FLIPPING, &fl_pay, true)
            .unwrap();
        let (_, tok_fl) = p.acquire(4, 40, 0, 902, &mut out).unwrap();
        assert!(p.commit_acquire(902, tok_fl));

        // Narrow parent sub-owner scope directly to exercise query-time defense-in-depth.
        p.acquires[0].dpy_scope_mask = 0x02;
        assert!(!p.has_head_layer_permission(3, 0, 0, 0, 0x01, 0));
        assert!(p.has_head_layer_permission(3, 0, 0, 0, 0x02, 0));
        assert!(!p.has_head_layer_permission(4, 0, 0, 0, 0x01, 0x01));
        assert!(p.has_head_layer_permission(4, 0, 0, 0, 0x02, 0x01));
    }

    #[test]
    fn wildcard_dpy_mask_checks_candidate_head_authority() {
        let mut p = PermissionTable::new();
        let mut payload = [0u8; PERM_PAYLOAD_BYTES];
        let mut out = [0u8; PERM_PAYLOAD_BYTES];
        // Head 0 on disp 0 granted display 1 only.
        payload[0] = 0x01;
        p.grant_with_authority(1, 1, 0, 101, PERM_TYPE_MODESET, &payload, false)
            .unwrap();
        let (_, tok) = p.acquire(2, 1, 0, 101, &mut out).unwrap();
        assert!(p.commit_acquire(101, tok));
        // Wildcard head_dpy_mask identifies candidate authority on head 0, but rejects
        // ungranted head 1 and unrelated file 3.
        assert!(p.has_head_layer_permission(2, 0, 0, 0, u32::MAX, 1));
        assert!(!p.has_head_layer_permission(2, 0, 0, 1, u32::MAX, 1));
        assert!(!p.has_head_layer_permission(3, 0, 0, 0, u32::MAX, 1));
        // After revoking display 1, even wildcard candidate authority disappears.
        p.revoke(1, 0, 1 << PERM_TYPE_MODESET, 0x01).unwrap();
        assert!(!p.has_head_layer_permission(2, 0, 0, 0, u32::MAX, 1));
    }

    #[test]
    fn direct_flipping_display_revoke_uses_dpy_scope_without_corrupting_layer_masks() {
        let mut p = PermissionTable::new();
        let mut flip = [0u8; PERM_PAYLOAD_BYTES];
        let mut out = [0u8; PERM_PAYLOAD_BYTES];
        // Layer 0 (0x01) granted on (disp=0, head=0), (disp=0, head=1), and (disp=1, head=0).
        flip[0] = 0x01;
        flip[1] = 0x01;
        flip[4] = 0x01;
        p.grant_with_authority(1, 10, 0, 801, PERM_TYPE_FLIPPING, &flip, false)
            .unwrap();
        let (_, tok) = p.acquire(2, 20, 0, 801, &mut out).unwrap();
        assert!(p.commit_acquire(801, tok));

        // Direct display-masked FLIPPING revoke for display 0x01 must revoke display 0x01
        // on every head without touching per-head layerMask bytes (so display 0x02 stays intact).
        p.revoke(1, 0, 1 << PERM_TYPE_FLIPPING, 0x01).unwrap();
        assert!(!p.has_head_layer_permission(2, 0, 0, 0, 0x01, 0x01));
        assert!(!p.has_head_layer_permission(2, 0, 0, 1, 0x01, 0x01));
        assert!(!p.has_head_layer_permission(2, 0, 1, 0, 0x01, 0x01));
        assert!(!p.has_head_layer_permission(2, 0, 0, 0, 0, 0x01));
        assert!(p.has_head_layer_permission(2, 0, 0, 0, 0x02, 0x01));
        assert!(p.has_head_layer_permission(2, 0, 0, 1, 0x02, 0x01));
        assert!(p.has_head_layer_permission(2, 0, 1, 0, 0x02, 0x01));
        // Ungranted head (disp=0, head=2) remains denied even on unaffected display 0x02.
        assert!(!p.has_head_layer_permission(2, 0, 0, 2, 0x02, 0x01));

        // Revoking all remaining displays clears the row completely.
        p.revoke(1, 0, 1 << PERM_TYPE_FLIPPING, !0x01u32).unwrap();
        assert!(!p.has_permission(2, 0, PERM_TYPE_FLIPPING));
        assert!(!p.has_head_layer_permission(2, 0, 0, 0, 0x02, 0x01));
    }

    #[test]
    fn explicit_revoke_rejects_sub_ownership_while_masked_revoke_prevents_child_revival() {
        let mut p = PermissionTable::new();
        let mut sub_pay = [0u8; PERM_PAYLOAD_BYTES];
        let mut ms_pay = [0u8; PERM_PAYLOAD_BYTES];
        let mut out = [0u8; PERM_PAYLOAD_BYTES];
        sub_pay[0] = 0x03;
        ms_pay[0] = 0x01;

        p.grant_with_authority(1, 10, 0, 810, PERM_TYPE_SUB_OWNERSHIP, &sub_pay, false)
            .unwrap();
        let (_, tok_b) = p.acquire(2, 20, 0, 810, &mut out).unwrap();
        assert!(p.commit_acquire(810, tok_b));

        p.grant_with_authority(2, 20, 0, 811, PERM_TYPE_MODESET, &ms_pay, true)
            .unwrap();
        let (_, tok_c) = p.acquire(3, 30, 0, 811, &mut out).unwrap();
        assert!(p.commit_acquire(811, tok_c));

        // Explicit payload revocation rejects SUB_OWNERSHIP with EINVAL without mutating state.
        assert_eq!(
            p.revoke_explicit(1, 0, PERM_TYPE_SUB_OWNERSHIP, &sub_pay),
            Err(EINVAL)
        );
        assert!(p.has_head_layer_permission(2, 0, 0, 0, 0x01, 0));
        assert!(p.has_head_layer_permission(3, 0, 0, 0, 0x01, 0));

        // Masked SUB_OWNERSHIP revoke cascades and clears child grant so reacquiring parent
        // scope does not revive the revoked child grant.
        p.revoke(1, 0, 1 << PERM_TYPE_SUB_OWNERSHIP, 0x01).unwrap();
        assert!(!p.has_head_layer_permission(3, 0, 0, 0, 0x01, 0));
        p.grant_with_authority(1, 10, 0, 812, PERM_TYPE_SUB_OWNERSHIP, &sub_pay, false)
            .unwrap();
        let (_, tok_b2) = p.acquire(2, 20, 0, 812, &mut out).unwrap();
        assert!(p.commit_acquire(812, tok_b2));
        assert!(p.has_head_layer_permission(2, 0, 0, 0, 0x01, 0));
        assert!(!p.has_head_layer_permission(3, 0, 0, 0, 0x01, 0));
    }

    #[test]
    fn partial_sub_owner_wildcard_revoke_blocks_dpy_scope_check_for_revoked_dpy() {
        let mut p = PermissionTable::new();
        let zero_pay = [0u8; PERM_PAYLOAD_BYTES];
        let mut out = [0u8; PERM_PAYLOAD_BYTES];

        // Owner grants an all-zero wildcard SUB_OWNERSHIP row, then partially revokes display 0x01.
        p.grant_with_authority(1, 10, 0, 820, PERM_TYPE_SUB_OWNERSHIP, &zero_pay, false)
            .unwrap();
        let (_, tok) = p.acquire(2, 20, 0, 820, &mut out).unwrap();
        assert!(p.commit_acquire(820, tok));
        p.revoke(1, 0, 1 << PERM_TYPE_SUB_OWNERSHIP, 0x01).unwrap();

        // Display-scoped authorization (required_layers == 0, as used by DPMS) must reject
        // revoked display 0x01 on every head while keeping unrevoked display 0x02 authorized.
        for head in 0..4 {
            assert!(!p.has_head_layer_permission(2, 0, 0, head, 0x01, 0));
        }
        assert!(p.has_head_layer_permission(2, 0, 0, 0, 0x02, 0));

        // MODESET granted on (disp=0, head=2) authorizes display 0x04 on head 2 only.
        let mut ms_pay = [0u8; PERM_PAYLOAD_BYTES];
        ms_pay[8] = 0x04;
        p.grant_with_authority(1, 10, 0, 821, PERM_TYPE_MODESET, &ms_pay, false)
            .unwrap();
        let (_, tok_ms) = p.acquire(3, 30, 0, 821, &mut out).unwrap();
        assert!(p.commit_acquire(821, tok_ms));
        assert!(!p.has_head_layer_permission(3, 0, 0, 0, 0x04, 0));
        assert!(p.has_head_layer_permission(3, 0, 0, 2, 0x04, 0));
        assert!(!p.has_head_layer_permission(3, 0, 0, 2, 0x01, 0));

        // FLIPPING-only grants never satisfy display-only (required_layers == 0) checks.
        let mut flip_pay = [0u8; PERM_PAYLOAD_BYTES];
        flip_pay[0] = 0x01;
        p.grant_with_authority(1, 10, 0, 822, PERM_TYPE_FLIPPING, &flip_pay, false)
            .unwrap();
        let (_, tok_fl) = p.acquire(4, 40, 0, 822, &mut out).unwrap();
        assert!(p.commit_acquire(822, tok_fl));
        assert!(!p.has_head_layer_permission(4, 0, 0, 0, 0x02, 0));
    }
}
