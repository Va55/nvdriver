//! GP104 GDDR5 4-FBP host clock-latch and safe-to-P0 rank sequencing.
//!
//! Derived from 580.178.04 `nv-kernel.o_binary` (`chip HAL 0x1f`, GP104):
//! - OBJBIF (`_nv005948rm`/`_nv005949rm`): `0x328` `_nv017309rm` (`0x88150[26:25]`),
//!   `0x728` `_nv017074rm` (`0x8b980[23:16]`), `0x538` `_nv017833rm` (`0x8b900[31:26]`),
//!   `0x630` `_nv017819rm` (`0x88a10` substate timing + `0x88a20[0]` trigger/poll).
//! - OBJFB (`_nv005936rm`): `0x6d0` `_nv045584rm` (unicast `0x900000 + fbp*0x4000`,
//!   broadcast `0x9a0000`), `0x790` `_nv045532rm` (per-active-FBP `0x50` rank `[12:8]`).

use super::bar0_poll::{read32_checked, Wait, WaitError};
use super::gp106_mclk::{
    latch_rmw, substate_timing_value, CLOCK_LATCH_RMW, CLOCK_RESTORE_RMW, LATCH_SUBSTATE_88A10,
    LATCH_SUBSTATE_88A20, SUBSTATE_TIMING_FIELDS, SUBSTATE_TIMING_P8_FIELDS,
};
use super::pcie_bif::NV_XVE_PRIV_XV_0;
use super::registers::RegisterIo;
use crate::rmapi::status::{INVALID_STATE, NOT_SUPPORTED, OK, TIMEOUT};
use nv_rs_abi::NvStatus;

pub const GP104_MAX_FBP_COUNT: usize = 4;
pub const GP104_FULL_FBP_MASK: u32 = 0x0f;
pub const NV_XP_B900: u32 = 0x0008_b900;
pub const NV_XP_B980: u32 = 0x0008_b980;
pub const NV_XVE_XV_0_TRANSITION_GATE_MASK: u32 = 0x0600_0000;
pub const NV_XP_B980_LINK_GATE_MASK: u32 = 0x00ff_0000;
pub const NV_XP_B980_LINK_GATE_BIT: u32 = 0x0002_0000;
pub const NV_XP_B900_LATCH_MASK: u32 = 0xfc00_0000;
pub const SUBSTATE_TRIGGER_BIT: u32 = 0x0000_0001;
pub const FBPA_BROADCAST_050: u32 = 0x009a_0050;
pub const FBPA_RANK_FIELD_MASK: u32 = 0x0000_1f00;
pub const FBPA_RANK_SAFE_VALUE: u32 = 0x0000_0400;
pub const FBPA_RANK_P0_VALUE: u32 = 0x0000_1000;
const MAX_ROLLBACK_ENTRIES: usize = 12;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FbpaAddrMode {
    Broadcast,
    Unicast(u8),
    UnicastAlt(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MclkTransitionDirection {
    SafeToP0,
    P0ToSafe,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gp104LatchConfig {
    pub fbp_mask: u32,
    pub broadcast_rank: bool,
    pub substate_supported: bool,
    pub poll_max_iters: u32,
    pub poll_delay_us: u32,
}

impl Default for Gp104LatchConfig {
    fn default() -> Self {
        Self {
            fbp_mask: GP104_FULL_FBP_MASK,
            broadcast_rank: false,
            substate_supported: true,
            poll_max_iters: 1000,
            poll_delay_us: 1,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gp104LatchOutcome {
    pub direction: MclkTransitionDirection,
    pub fbp_mask: u32,
    pub substate_ctrl_after: u32,
    pub rank_bits_written: u32,
    pub steps_written: usize,
}

/// Computes the FBPA register address per `_nv045584rm` (`0x4f8ea0`) for up to 4 GP104 FBPs.
pub const fn fbpa_reg_addr(mode: FbpaAddrMode, reg_offset: u32) -> Result<u32, NvStatus> {
    let off = reg_offset & 0x3fff;
    match mode {
        FbpaAddrMode::Broadcast => Ok(0x009a_0000 + off),
        FbpaAddrMode::Unicast(fbp) if (fbp as usize) < GP104_MAX_FBP_COUNT => {
            Ok((((fbp as u32) + 0x240) << 14) + off)
        }
        FbpaAddrMode::UnicastAlt(fbp) if (fbp as usize) < GP104_MAX_FBP_COUNT => {
            Ok((((fbp as u32) + 0x260) << 14) + off)
        }
        _ => Err(NvStatus::INVALID_ARGUMENT),
    }
}

/// Validates a non-empty GP104 4-FBP active partition mask (`bits 0..4`).
pub const fn validate_gp104_fbp_mask(fbp_mask: u32) -> Result<u32, NvStatus> {
    if fbp_mask == 0 || (fbp_mask & !GP104_FULL_FBP_MASK) != 0 {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    Ok(fbp_mask)
}

/// Encodes `_nv017833rm` fallback fields into `NV_XP_B900[31:26]`.
pub const fn xp_b900_latch_bits(hi_nibble: u8, lo_2bits: u8) -> u32 {
    (((lo_2bits as u32) << 26) & 0x0c00_0000) | ((hi_nibble as u32) << 28)
}

/// Selects the FBPA `0x50` rank field `[12:8]` per `_nv045532rm` (`0x4f8abc`).
pub const fn fbpa_rank_value(pstate_level: u32) -> u32 {
    if pstate_level >= 1 && pstate_level <= 32 {
        FBPA_RANK_P0_VALUE
    } else {
        FBPA_RANK_SAFE_VALUE
    }
}

/// Applies the rank field `[12:8]` while preserving all other FBPA `0x50` bits.
pub const fn apply_fbpa_rank(old: u32, rank_bits: u32) -> u32 {
    latch_rmw(old, FBPA_RANK_FIELD_MASK, rank_bits & FBPA_RANK_FIELD_MASK)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RollbackFailure {
    pub addr: u32,
    pub status: NvStatus,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gp104LatchError {
    pub status: NvStatus,
    rollback_failures: [RollbackFailure; MAX_ROLLBACK_ENTRIES],
    rollback_failed_count: usize,
}

impl Gp104LatchError {
    pub const fn clean(status: NvStatus) -> Self {
        Self {
            status,
            rollback_failures: [RollbackFailure {
                addr: 0,
                status: OK,
            }; MAX_ROLLBACK_ENTRIES],
            rollback_failed_count: 0,
        }
    }

    pub const fn rollback_incomplete(&self) -> bool {
        self.rollback_failed_count > 0
    }

    pub const fn rollback_failed_count(&self) -> usize {
        self.rollback_failed_count
    }

    pub fn failed_restorations(&self) -> &[RollbackFailure] {
        &self.rollback_failures[..self.rollback_failed_count.min(MAX_ROLLBACK_ENTRIES)]
    }
}

struct RollbackLog {
    entries: [(u32, u32); MAX_ROLLBACK_ENTRIES],
    len: usize,
    writes: usize,
}

impl RollbackLog {
    const fn new() -> Self {
        Self {
            entries: [(0, 0); MAX_ROLLBACK_ENTRIES],
            len: 0,
            writes: 0,
        }
    }

    fn reserve_slot(&self, addr: u32) -> Result<Option<usize>, NvStatus> {
        if self.entries.iter().take(self.len).any(|&(a, _)| a == addr) {
            return Ok(None);
        }
        if self.len >= MAX_ROLLBACK_ENTRIES {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        Ok(Some(self.len))
    }

    fn commit_slot(&mut self, slot: Option<usize>, addr: u32, prev: u32) {
        if let Some(idx) = slot {
            self.entries[idx] = (addr, prev);
            self.len = idx + 1;
        }
        self.writes += 1;
    }

    fn rollback<R: RegisterIo>(&self, io: &mut R, orig: NvStatus) -> Gp104LatchError {
        // stock divergence SD-5070: stock keeps partial writes on failure; this restores
        // journaled writes in reverse order. See docs/STOCK_DIVERGENCES.md.
        let mut err = Gp104LatchError::clean(orig);
        for &(addr, prev) in self.entries.iter().take(self.len).rev() {
            if let Err(status) = io.write32(addr, prev) {
                if err.rollback_failed_count < MAX_ROLLBACK_ENTRIES {
                    err.rollback_failures[err.rollback_failed_count] =
                        RollbackFailure { addr, status };
                    err.rollback_failed_count += 1;
                }
            }
        }
        err
    }
}

fn with_rollback<R: RegisterIo, T, F>(io: &mut R, op: F) -> Result<(T, usize), Gp104LatchError>
where
    F: FnOnce(&mut R, &mut RollbackLog) -> Result<T, NvStatus>,
{
    let mut log = RollbackLog::new();
    match op(io, &mut log) {
        Ok(val) => Ok((val, log.writes)),
        Err(status) => Err(log.rollback(io, status)),
    }
}

fn write_rmw_with_prev<R: RegisterIo>(
    io: &mut R,
    log: Option<&mut RollbackLog>,
    addr: u32,
    prev: u32,
    clear: u32,
    set: u32,
) -> Result<u32, NvStatus> {
    let slot = match log.as_deref() {
        Some(journal) => Some(journal.reserve_slot(addr)?),
        None => None,
    };
    io.write32(addr, latch_rmw(prev, clear, set))?;
    if let (Some(journal), Some(slot)) = (log, slot) {
        journal.commit_slot(slot, addr, prev);
    }
    Ok(prev)
}

fn rmw_tracked<R: RegisterIo>(
    io: &mut R,
    log: Option<&mut RollbackLog>,
    addr: u32,
    clear: u32,
    set: u32,
) -> Result<u32, NvStatus> {
    let prev = read32_checked(io, addr)?;
    write_rmw_with_prev(io, log, addr, prev, clear, set)
}

/// `_nv017309rm` (`0x106a10`, GP104 slot `0x328`): RMW `NV_XVE_PRIV_XV_0` bits `[26:25]`.
pub fn set_xv_transition_gate<R: RegisterIo>(io: &mut R, enable: bool) -> Result<u32, NvStatus> {
    let m = NV_XVE_XV_0_TRANSITION_GATE_MASK;
    rmw_tracked(io, None, NV_XVE_PRIV_XV_0, m, if enable { m } else { 0 })
}

/// `_nv017074rm` (`0x10b950`, GP104 slot `0x728`): RMW `NV_XP_B980` bits `[23:16]`.
pub fn set_xp_link_gate<R: RegisterIo>(io: &mut R, keep_enabled: bool) -> Result<u32, NvStatus> {
    let set = if keep_enabled {
        0
    } else {
        NV_XP_B980_LINK_GATE_BIT
    };
    rmw_tracked(io, None, NV_XP_B980, NV_XP_B980_LINK_GATE_MASK, set)
}

/// `_nv017833rm` (`0x10c550`, GP104 slot `0x538`): RMW `NV_XP_B900` bits `[31:26]`.
pub fn set_xp_latch_mode<R: RegisterIo>(io: &mut R, hi: u8, lo: u8) -> Result<u32, NvStatus> {
    let set = xp_b900_latch_bits(hi, lo);
    rmw_tracked(io, None, NV_XP_B900, NV_XP_B900_LATCH_MASK, set)
}

fn validate_substate_cfg(cfg: &Gp104LatchConfig) -> Result<(), NvStatus> {
    if !cfg.substate_supported {
        return Err(NOT_SUPPORTED);
    }
    if cfg.poll_max_iters == 0 {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    Ok(())
}

// stock divergence SD-5070: stock `_nv017819rm` writes `0x88a20 | 1` without a busy check;
// this fails closed with `INVALID_STATE` when `0x88a20[0]` is already set. See
// docs/STOCK_DIVERGENCES.md.
fn substate_step<R: RegisterIo, D: FnMut(u32)>(
    io: &mut R,
    log: &mut RollbackLog,
    cfg: &Gp104LatchConfig,
    f: (u32, u32, u32, u32),
    mut delay: D,
) -> Result<u32, NvStatus> {
    let ctrl_before = read32_checked(io, LATCH_SUBSTATE_88A20)?;
    if (ctrl_before & SUBSTATE_TRIGGER_BIT) != 0 {
        return Err(INVALID_STATE);
    }
    let timing = substate_timing_value(0, f.0, f.1, f.2, f.3);
    rmw_tracked(io, Some(log), LATCH_SUBSTATE_88A10, 0x1fff_1fff, timing)?;
    write_rmw_with_prev(
        io,
        Some(log),
        LATCH_SUBSTATE_88A20,
        ctrl_before,
        0,
        SUBSTATE_TRIGGER_BIT,
    )?;
    Wait {
        tries: cfg.poll_max_iters,
        step_us: cfg.poll_delay_us,
    }
    .until(
        io,
        |io| Ok(read32_checked(io, LATCH_SUBSTATE_88A20)?),
        |_, us| delay(us),
        |w| (w & SUBSTATE_TRIGGER_BIT) == 0,
    )
    .map_err(|error| match error {
        WaitError::Status(status) => status,
        WaitError::TimeOver(_) => TIMEOUT,
        WaitError::ReadFailed(_) | WaitError::GpuGone => INVALID_STATE,
    })
}

/// `_nv017819rm` (`0x10a330`, GP104 slot `0x630`): write `0x88a10`, trigger `0x88a20[0]`, and poll.
///
/// Unlike stock `_nv017819rm`, this port first checks that `0x88a20[0]` is idle and rolls back
/// journaled writes on failure (stock divergence SD-5070; see `docs/STOCK_DIVERGENCES.md`).
pub fn program_substate_timing<R: RegisterIo, D: FnMut(u32)>(
    io: &mut R,
    cfg: &Gp104LatchConfig,
    fields: (u32, u32, u32, u32),
    delay: D,
) -> Result<u32, Gp104LatchError> {
    validate_substate_cfg(cfg).map_err(Gp104LatchError::clean)?;
    Ok(with_rollback(io, |io, log| substate_step(io, log, cfg, fields, delay))?.0)
}

fn fbpa_rank_step<R: RegisterIo>(
    io: &mut R,
    log: &mut RollbackLog,
    fbp_mask: u32,
    rank_bits: u32,
    broadcast: bool,
) -> Result<(), NvStatus> {
    let set = rank_bits & FBPA_RANK_FIELD_MASK;
    if broadcast {
        let mut entries = [(0u32, 0u32); GP104_MAX_FBP_COUNT];
        for (fbp, slot) in entries.iter_mut().enumerate() {
            let addr = fbpa_reg_addr(FbpaAddrMode::Unicast(fbp as u8), 0x50)?;
            *slot = (addr, read32_checked(io, addr)?);
        }
        let first = entries[0].1;
        if entries[1..].iter().all(|&(_, v)| v == first) {
            let addr = fbpa_reg_addr(FbpaAddrMode::Broadcast, 0x50)?;
            write_rmw_with_prev(io, Some(log), addr, first, FBPA_RANK_FIELD_MASK, set)?;
            return Ok(());
        }
        for &(addr, prev) in &entries {
            write_rmw_with_prev(io, Some(log), addr, prev, FBPA_RANK_FIELD_MASK, set)?;
        }
        return Ok(());
    }
    for fbp in 0..GP104_MAX_FBP_COUNT {
        if (fbp_mask & (1 << fbp)) != 0 {
            let addr = fbpa_reg_addr(FbpaAddrMode::Unicast(fbp as u8), 0x50)?;
            rmw_tracked(io, Some(log), addr, FBPA_RANK_FIELD_MASK, set)?;
        }
    }
    Ok(())
}

fn validate_fbpa_rank_target(fbp_mask: u32, broadcast: bool) -> Result<u32, NvStatus> {
    let mask = validate_gp104_fbp_mask(fbp_mask)?;
    if broadcast && mask != GP104_FULL_FBP_MASK {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    Ok(mask)
}

/// `_nv045532rm` (`0x4f8a90`): updates FBPA `0x50` rank `[12:8]` across up to 4 active GP104 FBPs.
///
/// Broadcast mode (`0x9a0050`) requires the full 4-FBP mask (`GP104_FULL_FBP_MASK`); sparse masks
/// are rejected before any register access so unselected partitions are never implicitly targeted.
pub fn program_fbpa_rank<R: RegisterIo>(
    io: &mut R,
    fbp_mask: u32,
    rank_bits: u32,
    broadcast: bool,
) -> Result<(), Gp104LatchError> {
    let mask = validate_fbpa_rank_target(fbp_mask, broadcast).map_err(Gp104LatchError::clean)?;
    with_rollback(io, |io, log| {
        fbpa_rank_step(io, log, mask, rank_bits, broadcast)
    })
    .map(|_| ())
}

/// Executes the full GP104 GDDR5 host clock-latch, substate poll, and 4-FBP rank sequence.
///
/// Any read/write failure, PRI fault (`0xbad*` / `0xffff_ffff`), or substate poll timeout attempts
/// to roll back all previously modified registers in reverse order. If any restoration write
/// fails, remaining restorations are still attempted and every failed restoration is reported in
/// [`Gp104LatchError::failed_restorations`] alongside the original transition error.
/// Broadcast rank updates (`broadcast_rank: true`) require `fbp_mask == GP104_FULL_FBP_MASK`
/// and reject sparse masks before any register access.
pub fn execute_latch_and_rank_sequence<R: RegisterIo, D: FnMut(u32)>(
    io: &mut R,
    direction: MclkTransitionDirection,
    cfg: &Gp104LatchConfig,
    delay: D,
) -> Result<Gp104LatchOutcome, Gp104LatchError> {
    let mask = validate_fbpa_rank_target(cfg.fbp_mask, cfg.broadcast_rank)
        .map_err(Gp104LatchError::clean)?;
    validate_substate_cfg(cfg).map_err(Gp104LatchError::clean)?;
    let (rmw, timing, rank_bits) = match direction {
        MclkTransitionDirection::SafeToP0 => {
            (&CLOCK_LATCH_RMW, SUBSTATE_TIMING_FIELDS, FBPA_RANK_P0_VALUE)
        }
        MclkTransitionDirection::P0ToSafe => (
            &CLOCK_RESTORE_RMW,
            SUBSTATE_TIMING_P8_FIELDS,
            FBPA_RANK_SAFE_VALUE,
        ),
    };
    let (substate_ctrl_after, steps_written) = with_rollback(io, |io, log| {
        for &(addr, clear, set) in rmw.iter() {
            rmw_tracked(io, Some(log), addr, clear, set)?;
        }
        let a20 = substate_step(io, log, cfg, timing, delay)?;
        fbpa_rank_step(io, log, mask, rank_bits, cfg.broadcast_rank)?;
        Ok(a20)
    })?;
    Ok(Gp104LatchOutcome {
        direction,
        fbp_mask: mask,
        substate_ctrl_after,
        rank_bits_written: rank_bits,
        steps_written,
    })
}

/// Convenience wrapper for the GP104 safe/P8 -> P0 clock-latch and 4-FBP rank sequence.
pub fn latch_safe_to_p0<R: RegisterIo, D: FnMut(u32)>(
    io: &mut R,
    cfg: &Gp104LatchConfig,
    delay: D,
) -> Result<Gp104LatchOutcome, Gp104LatchError> {
    execute_latch_and_rank_sequence(io, MclkTransitionDirection::SafeToP0, cfg, delay)
}

/// Convenience wrapper for the GP104 P0 -> safe/P8 clock un-latch and 4-FBP safe rank restore.
pub fn unlatch_p0_to_safe<R: RegisterIo, D: FnMut(u32)>(
    io: &mut R,
    cfg: &Gp104LatchConfig,
    delay: D,
) -> Result<Gp104LatchOutcome, Gp104LatchError> {
    execute_latch_and_rank_sequence(io, MclkTransitionDirection::P0ToSafe, cfg, delay)
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::rmapi::status::GENERIC;
    use std::collections::BTreeMap;
    use std::vec::Vec;

    #[derive(Default)]
    struct MockLatchIo {
        regs: BTreeMap<u32, u32>,
        reads: Vec<u32>,
        writes: Vec<(u32, u32)>,
        write_attempts: usize,
        auto_clear_a20_on_poll: Option<u32>,
        a20_poll_reads: u32,
        fail_write_attempts: Vec<(usize, NvStatus)>,
        pri_fault_on_read: Option<(u32, u32)>,
    }

    impl MockLatchIo {
        fn safe_defaults() -> Self {
            let regs = BTreeMap::from([
                (NV_XVE_PRIV_XV_0, 0xe000_0195),
                (NV_XP_B980, 0x0200_a043),
                (NV_XP_B900, 0x53ff_0000),
                (LATCH_SUBSTATE_88A10, 0x0864_0864),
                (LATCH_SUBSTATE_88A20, 0x0000_0600),
                (FBPA_BROADCAST_050, 0xff00_04e3),
                (0x900050, 0xff00_04e3),
                (0x904050, 0xff00_04e7),
                (0x908050, 0xff00_04f1),
                (0x90c050, 0xff00_04f5),
            ]);
            Self {
                regs,
                auto_clear_a20_on_poll: Some(1),
                ..Default::default()
            }
        }
    }

    impl RegisterIo for MockLatchIo {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            if let Some((off, fault)) = self.pri_fault_on_read {
                if off == offset {
                    self.reads.push(offset);
                    return Ok(fault);
                }
            }
            let mut val = *self.regs.get(&offset).unwrap_or(&0);
            if offset == LATCH_SUBSTATE_88A20 && (val & SUBSTATE_TRIGGER_BIT) != 0 {
                self.a20_poll_reads += 1;
                if let Some(n) = self.auto_clear_a20_on_poll {
                    if self.a20_poll_reads >= n {
                        val &= !SUBSTATE_TRIGGER_BIT;
                        self.regs.insert(offset, val);
                    }
                }
            }
            self.reads.push(offset);
            Ok(val)
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            let attempt = self.write_attempts;
            self.write_attempts += 1;
            if let Some(&(_, status)) = self
                .fail_write_attempts
                .iter()
                .find(|&&(i, _)| i == attempt)
            {
                return Err(status);
            }
            self.regs.insert(offset, value);
            if offset == FBPA_BROADCAST_050 {
                for fbp in 0..GP104_MAX_FBP_COUNT {
                    let uaddr = fbpa_reg_addr(FbpaAddrMode::Unicast(fbp as u8), 0x50).unwrap();
                    self.regs.insert(uaddr, value);
                }
            }
            self.writes.push((offset, value));
            Ok(())
        }
    }

    #[test]
    fn fbpa_address_and_mask_validation_match_nv045584rm() {
        let einval = Err(NvStatus::INVALID_ARGUMENT);
        assert_eq!(fbpa_reg_addr(FbpaAddrMode::Broadcast, 0x50), Ok(0x9a0050));
        for fbp in 0..4u8 {
            let s = (fbp as u32) * 0x4000;
            let (u, ua) = (FbpaAddrMode::Unicast(fbp), FbpaAddrMode::UnicastAlt(fbp));
            assert_eq!(fbpa_reg_addr(u, 0x50), Ok(0x900050 + s));
            assert_eq!(fbpa_reg_addr(ua, 0x50), Ok(0x980050 + s));
        }
        assert_eq!(fbpa_reg_addr(FbpaAddrMode::Unicast(4), 0x50), einval);
        assert_eq!(validate_gp104_fbp_mask(0), einval);
        assert_eq!(validate_gp104_fbp_mask(0x1f), einval);
        assert_eq!(validate_gp104_fbp_mask(0x0d), Ok(0x0d));
        assert_eq!(fbpa_rank_value(0), FBPA_RANK_SAFE_VALUE);
        assert_eq!(fbpa_rank_value(1), FBPA_RANK_P0_VALUE);
        assert_eq!(fbpa_rank_value(32), FBPA_RANK_P0_VALUE);
        assert_eq!(fbpa_rank_value(33), FBPA_RANK_SAFE_VALUE);
    }

    #[test]
    fn leaf_primitives_match_580_178_04_bif_handlers() {
        let mut io = MockLatchIo::safe_defaults();
        assert_eq!(set_xv_transition_gate(&mut io, true), Ok(0xe000_0195));
        assert_eq!(io.regs[&NV_XVE_PRIV_XV_0], 0xe600_0195);
        assert_eq!(set_xv_transition_gate(&mut io, false), Ok(0xe600_0195));
        assert_eq!(io.regs[&NV_XVE_PRIV_XV_0], 0xe000_0195);
        io.regs.insert(NV_XP_B980, 0x02a5_a043);
        assert_eq!(set_xp_link_gate(&mut io, false), Ok(0x02a5_a043));
        assert_eq!(io.regs[&NV_XP_B980], 0x0202_a043);
        io.regs.insert(NV_XP_B980, 0x02a5_a043);
        assert_eq!(set_xp_link_gate(&mut io, true), Ok(0x02a5_a043));
        assert_eq!(io.regs[&NV_XP_B980], 0x0200_a043);
        assert_eq!(set_xp_latch_mode(&mut io, 0x0a, 0x02), Ok(0x53ff_0000));
        assert_eq!(io.regs[&NV_XP_B900], 0xabff_0000);
        assert_eq!(
            apply_fbpa_rank(0xff00_04e3, FBPA_RANK_P0_VALUE),
            0xff00_10e3
        );
        let cfg = Gp104LatchConfig::default();
        let sub = program_substate_timing(&mut io, &cfg, SUBSTATE_TIMING_FIELDS, |_| {});
        assert_eq!(sub, Ok(0x600));
        assert!(program_fbpa_rank(&mut io, 0x0f, FBPA_RANK_P0_VALUE, false).is_ok());
    }

    #[test]
    fn safe_to_p0_writes_exact_latch_and_4fbp_rank_order() {
        let mut io = MockLatchIo::safe_defaults();
        let mut delays = Vec::new();
        let cfg = Gp104LatchConfig::default();
        let out = latch_safe_to_p0(&mut io, &cfg, |us| delays.push(us)).unwrap();
        assert_eq!(out.direction, MclkTransitionDirection::SafeToP0);
        assert_eq!(out.fbp_mask, 0x0f);
        assert_eq!(out.substate_ctrl_after, 0x600);
        assert_eq!(out.rank_bits_written, FBPA_RANK_P0_VALUE);
        assert_eq!(out.steps_written, io.writes.len());
        assert_eq!(out.steps_written, 10);
        assert!(delays.is_empty());
        let r = [
            0x88150, 0x8b980, 0x88150, 0x8b900, 0x88a20, 0x88a10, 0x88a20, 0x900050, 0x904050,
            0x908050, 0x90c050,
        ];
        assert_eq!(io.reads, r);
        let w = [
            (0x88150, 0xe000_0195),
            (0x8b980, 0x0200_a043),
            (0x88150, 0xe000_0195),
            (0x8b900, 0xabff_0000),
            (0x88a10, 0x081e_081e),
            (0x88a20, 0x0000_0601),
            (0x900050, 0xff00_10e3),
            (0x904050, 0xff00_10e7),
            (0x908050, 0xff00_10f1),
            (0x90c050, 0xff00_10f5),
        ];
        assert_eq!(io.writes, w);
    }

    #[test]
    fn p0_to_safe_round_trip_and_sparse_or_broadcast_fbp_masks() {
        let mut io = MockLatchIo::safe_defaults();
        let cfg = Gp104LatchConfig {
            fbp_mask: 0b1010,
            ..Default::default()
        };
        let p0_out = latch_safe_to_p0(&mut io, &cfg, |_| {}).unwrap();
        assert_eq!(p0_out.steps_written, io.writes.len());
        assert_eq!(p0_out.steps_written, 8);
        assert_eq!(io.regs[&0x900050], 0xff00_04e3);
        assert_eq!(io.regs[&0x904050], 0xff00_10e7);
        assert_eq!(io.regs[&0x908050], 0xff00_04f1);
        assert_eq!(io.regs[&0x90c050], 0xff00_10f5);
        io.a20_poll_reads = 0;
        let writes_before = io.writes.len();
        let out = unlatch_p0_to_safe(&mut io, &cfg, |_| {}).unwrap();
        assert_eq!(out.direction, MclkTransitionDirection::P0ToSafe);
        assert_eq!(out.steps_written, io.writes.len() - writes_before);
        assert_eq!(out.steps_written, 8);
        assert_eq!(io.regs[&NV_XP_B900], 0x53ff_0000);
        assert_eq!(io.regs[&LATCH_SUBSTATE_88A10], 0x0864_0864);
        assert_eq!(io.regs[&0x904050], 0xff00_04e7);
        assert_eq!(io.regs[&0x90c050], 0xff00_04f5);

        // Broadcast with differing per-FBP copies falls back to unicast writes to preserve bits.
        let mut bc_diff = MockLatchIo::safe_defaults();
        let bc_cfg = Gp104LatchConfig {
            broadcast_rank: true,
            ..Default::default()
        };
        let bc_diff_out = latch_safe_to_p0(&mut bc_diff, &bc_cfg, |_| {}).unwrap();
        assert_eq!(bc_diff_out.steps_written, bc_diff.writes.len());
        assert_eq!(bc_diff_out.steps_written, 10);
        assert!(!bc_diff.writes.iter().any(|&(a, _)| a == FBPA_BROADCAST_050));
        assert_eq!(bc_diff.regs[&0x900050], 0xff00_10e3);
        assert_eq!(bc_diff.regs[&0x904050], 0xff00_10e7);
        assert_eq!(bc_diff.regs[&0x908050], 0xff00_10f1);
        assert_eq!(bc_diff.regs[&0x90c050], 0xff00_10f5);

        // Even if only the rank field differs on one FBP, fall back to unicast so rollback is exact.
        let mut bc_rank_diff = MockLatchIo::safe_defaults();
        for addr in [0x900050, 0x904050, 0x908050] {
            bc_rank_diff.regs.insert(addr, 0xff00_04e3);
        }
        bc_rank_diff.regs.insert(0x90c050, 0xff00_08e3);
        assert!(program_fbpa_rank(
            &mut bc_rank_diff,
            GP104_FULL_FBP_MASK,
            FBPA_RANK_P0_VALUE,
            true
        )
        .is_ok());
        assert!(!bc_rank_diff
            .writes
            .iter()
            .any(|&(a, _)| a == FBPA_BROADCAST_050));

        // Broadcast writes 0x9a0050 only when all four unicast words are equal.
        let mut bc = MockLatchIo::safe_defaults();
        for addr in [0x900050, 0x904050, 0x908050, 0x90c050] {
            bc.regs.insert(addr, 0xff00_04e3);
        }
        let bc_out = latch_safe_to_p0(&mut bc, &bc_cfg, |_| {}).unwrap();
        assert_eq!(bc_out.steps_written, bc.writes.len());
        assert_eq!(bc_out.steps_written, 7);
        assert!(bc.writes.contains(&(FBPA_BROADCAST_050, 0xff00_10e3)));
        for addr in [0x900050, 0x904050, 0x908050, 0x90c050] {
            assert_eq!(bc.regs[&addr], 0xff00_10e3);
        }
        assert!(
            program_fbpa_rank(&mut bc, GP104_FULL_FBP_MASK, FBPA_RANK_SAFE_VALUE, true).is_ok()
        );
        assert_eq!(bc.regs[&FBPA_BROADCAST_050], 0xff00_04e3);
        for addr in [0x900050, 0x904050, 0x908050, 0x90c050] {
            assert_eq!(bc.regs[&addr], 0xff00_04e3);
        }
    }

    #[test]
    fn substate_poll_delays_and_timeout_triggers_reverse_rollback() {
        let mut io = MockLatchIo::safe_defaults();
        io.auto_clear_a20_on_poll = Some(3);
        let mut cfg = Gp104LatchConfig {
            poll_max_iters: 4,
            poll_delay_us: 7,
            ..Default::default()
        };
        let mut delays = Vec::new();
        latch_safe_to_p0(&mut io, &cfg, |us| delays.push(us)).unwrap();
        assert_eq!(delays, std::vec![7, 7]);

        let mut to = MockLatchIo::safe_defaults();
        to.auto_clear_a20_on_poll = None;
        cfg.poll_max_iters = 3;
        cfg.poll_delay_us = 5;
        let mut d = Vec::new();
        assert_eq!(
            latch_safe_to_p0(&mut to, &cfg, |us| d.push(us)),
            Err(Gp104LatchError::clean(TIMEOUT))
        );
        assert_eq!(d, std::vec![5, 5]);
        assert_eq!(to.regs[&NV_XP_B900], 0x53ff_0000);
        assert_eq!(to.regs[&LATCH_SUBSTATE_88A10], 0x0864_0864);
        assert_eq!(to.regs[&LATCH_SUBSTATE_88A20], 0x600);
        let rb = [
            (0x88a20, 0x600),
            (0x88a10, 0x0864_0864),
            (0x8b900, 0x53ff_0000),
            (0x8b980, 0x0200_a043),
            (0x88150, 0xe000_0195),
        ];
        assert_eq!(&to.writes[to.writes.len() - 5..], &rb);

        // Fail closed before touching 0x88a10 when 0x88a20[0] is already busy.
        let mut busy = MockLatchIo::safe_defaults();
        busy.auto_clear_a20_on_poll = None;
        busy.regs.insert(LATCH_SUBSTATE_88A20, 0x0000_0601);
        assert_eq!(
            program_substate_timing(&mut busy, &cfg, SUBSTATE_TIMING_FIELDS, |_| {}),
            Err(Gp104LatchError::clean(INVALID_STATE))
        );
        assert!(busy.writes.is_empty());
        assert_eq!(busy.regs[&LATCH_SUBSTATE_88A10], 0x0864_0864);
        assert_eq!(busy.regs[&LATCH_SUBSTATE_88A20], 0x0000_0601);

        assert_eq!(
            latch_safe_to_p0(&mut busy, &cfg, |_| {}),
            Err(Gp104LatchError::clean(INVALID_STATE))
        );
        assert!(!busy
            .writes
            .iter()
            .any(|&(a, _)| a == LATCH_SUBSTATE_88A10 || a == LATCH_SUBSTATE_88A20));
        assert_eq!(busy.regs[&NV_XVE_PRIV_XV_0], 0xe000_0195);
        assert_eq!(busy.regs[&NV_XP_B980], 0x0200_a043);
        assert_eq!(busy.regs[&NV_XP_B900], 0x53ff_0000);
        assert_eq!(busy.regs[&LATCH_SUBSTATE_88A10], 0x0864_0864);
        assert_eq!(busy.regs[&LATCH_SUBSTATE_88A20], 0x0000_0601);
    }

    #[test]
    fn validation_pri_fault_and_rollback_failure_reporting() {
        let p0 = |io: &mut MockLatchIo, c: &Gp104LatchConfig| latch_safe_to_p0(io, c, |_| {});
        let einval = Err(Gp104LatchError::clean(NvStatus::INVALID_ARGUMENT));
        let mut io = MockLatchIo::safe_defaults();
        let mut bad = Gp104LatchConfig {
            substate_supported: false,
            ..Default::default()
        };
        assert_eq!(
            p0(&mut io, &bad),
            Err(Gp104LatchError::clean(NOT_SUPPORTED))
        );
        bad.substate_supported = true;
        bad.fbp_mask = 0x10;
        assert_eq!(p0(&mut io, &bad), einval);
        bad.fbp_mask = 0x0f;
        bad.poll_max_iters = 0;
        assert_eq!(p0(&mut io, &bad), einval);
        bad.poll_max_iters = 1000;
        bad.fbp_mask = 0b1010;
        bad.broadcast_rank = true;
        assert_eq!(p0(&mut io, &bad), einval);
        assert_eq!(
            program_fbpa_rank(&mut io, 0b1010, FBPA_RANK_P0_VALUE, true),
            Err(Gp104LatchError::clean(NvStatus::INVALID_ARGUMENT))
        );
        assert!(io.reads.is_empty() && io.writes.is_empty());

        let mut f_io = MockLatchIo::safe_defaults();
        f_io.pri_fault_on_read = Some((0x908050, 0xbadf_5000));
        let cfg = Gp104LatchConfig::default();
        assert_eq!(
            p0(&mut f_io, &cfg),
            Err(Gp104LatchError::clean(INVALID_STATE))
        );
        assert_eq!(
            (f_io.regs[&0x900050], f_io.regs[&0x904050]),
            (0xff00_04e3, 0xff00_04e7)
        );
        assert_eq!(
            (f_io.regs[&NV_XP_B900], f_io.regs[&LATCH_SUBSTATE_88A10]),
            (0x53ff_0000, 0x0864_0864)
        );
        assert!(!f_io.reads.contains(&0x90c050));

        // Fail forward write #5 (0x88a20) and rollback writes for 0x88a10 (#6) and 0x8b980 (#8):
        // reverse rollback must still attempt 0x8b900 and 0x88150 and report every failed restore.
        let mut w_io = MockLatchIo::safe_defaults();
        w_io.fail_write_attempts = std::vec![(5, GENERIC), (6, TIMEOUT), (8, INVALID_STATE)];
        let err = p0(&mut w_io, &cfg).unwrap_err();
        assert_eq!(err.status, GENERIC);
        assert!(err.rollback_incomplete());
        assert_eq!(err.rollback_failed_count(), 2);
        assert_eq!(
            err.failed_restorations(),
            &[
                RollbackFailure {
                    addr: LATCH_SUBSTATE_88A10,
                    status: TIMEOUT
                },
                RollbackFailure {
                    addr: NV_XP_B980,
                    status: INVALID_STATE
                },
            ]
        );
        assert_eq!(w_io.regs[&LATCH_SUBSTATE_88A10], 0x081e_081e);
        assert_eq!(w_io.regs[&NV_XP_B900], 0x53ff_0000);
        assert_eq!(w_io.regs[&NV_XVE_PRIV_XV_0], 0xe000_0195);

        // Full rollback journal fails before writing the overflow register and reports restore errors.
        let mut full = MockLatchIo {
            fail_write_attempts: std::vec![(MAX_ROLLBACK_ENTRIES, GENERIC)],
            ..Default::default()
        };
        let jerr = with_rollback(&mut full, |io, log| {
            for i in 0..=MAX_ROLLBACK_ENTRIES {
                rmw_tracked(io, Some(log), 0x1000 + (i as u32) * 4, 0, 1)?;
            }
            Ok(())
        })
        .unwrap_err();
        assert_eq!(jerr.status, NvStatus::INVALID_ARGUMENT);
        assert!(!full
            .regs
            .contains_key(&(0x1000 + (MAX_ROLLBACK_ENTRIES as u32) * 4)));
        assert_eq!(
            jerr.failed_restorations(),
            &[RollbackFailure {
                addr: 0x1000 + ((MAX_ROLLBACK_ENTRIES - 1) as u32) * 4,
                status: GENERIC,
            }]
        );
    }
}
