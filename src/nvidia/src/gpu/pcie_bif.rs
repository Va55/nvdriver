//! PCIe Gen1–Gen5 Link Speed Switching & ASPM Controller (`OBJBIF`).
//!
//! Implements GV100–Blackwell XVE/XP PCIe link status inspection, dynamic Gen1–Gen5
//! target link speed programming, and ASPM L0s/L1 control (`RMEnableASPMAtLoad`,
//! `RMDisableGpuASPMFlags`, `RMBifAggressiveAspm`, `RMAspmL1War3729821`).

use crate::gpu::registers::RegisterIo;
use nv_rs_abi::NvStatus;

/// `NV_XVE_LINK_CONTROL_STATUS` (PCIe capability Link Control/Status mirrored in BAR0).
pub const NV_XVE_LINK_CONTROL_STATUS: u32 = 0x0008_8088;
/// `NV_XVE_LINK_CONTROL_STATUS_2` (Target Link Speed in bits `[3:0]`).
pub const NV_XVE_LINK_CONTROL_STATUS_2: u32 = 0x0008_80a8;
/// `NV_XVE_PRIV_XV_0` (ASPM CYAs / L0s & L1 hardware disables).
pub const NV_XVE_PRIV_XV_0: u32 = 0x0008_8150;
/// PEX link-training command register (BAR0 `0x0008c040`) programmed by stock's
/// link-speed change (`_nv017105`).
pub const NV_XVE_PEX_LINK_CONTROL: u32 = 0x0008_c040;
/// XVE link-speed control word (BAR0 `0x0008b8c0`) whose bit 2 is held while the
/// link-speed change runs and restored afterwards.
pub const NV_XVE_LINK_SPEED_CONTROL: u32 = 0x0008_b8c0;

/// PEX command bits `19:18`: generation target (`3 - generation`, so Gen3 = 0).
const PEX_SPEED_SHIFT: u32 = 18;
const PEX_SPEED_MASK: u32 = 0x3 << PEX_SPEED_SHIFT;
/// PEX command bits `22:20`: lane-width selector.
const PEX_WIDTH_SHIFT: u32 = 20;
const PEX_WIDTH_MASK: u32 = 0x7 << PEX_WIDTH_SHIFT;
/// Low five bits of the command are the trigger/status field; zero means idle.
const PEX_COMMAND_MASK: u32 = 31;
/// Total poll budget shared by all eleven PEX training retries (one stock BIF
/// timeout interval of 200 polls at 500 µs each).
const PEX_TRAIN_POLL_BUDGET: u32 = 200;
const PEX_POLL_DELAY_US: u32 = 500;
/// `NV_ERR_TIMEOUT` reported when a PEX command or link-training poll does
/// not complete.
const PEX_LINK_TRAIN_TIMEOUT: NvStatus = NvStatus(0x65);

/// Reads the PEX link-training command register and rejects PRI/bus-loss words
/// before they can be treated as an idle command or folded into a write.
fn read_pex_link_control(io: &mut impl RegisterIo) -> Result<u32, NvStatus> {
    let value = io.read32(NV_XVE_PEX_LINK_CONTROL)?;
    if super::bar0_poll::is_pri_fault_word(value) {
        return Err(super::stage::GPU_IS_LOST);
    }
    Ok(value)
}

/// Confirms a previous PEX link-training command completed (command field idle)
/// before accepting a matching-speed result or clearing a retained restore target.
fn confirm_pex_idle(io: &mut impl RegisterIo) -> Result<(), NvStatus> {
    if read_pex_link_control(io)? & PEX_COMMAND_MASK != 0 {
        return Err(PEX_LINK_TRAIN_TIMEOUT); // NV_ERR_TIMEOUT
    }
    Ok(())
}

/// Reads `NV_XVE_LINK_SPEED_CONTROL` and rejects PRI/bus-loss words.
fn read_link_speed_control(io: &mut impl RegisterIo) -> Result<u32, NvStatus> {
    let current = io.read32(NV_XVE_LINK_SPEED_CONTROL)?;
    if super::bar0_poll::is_pri_fault_word(current) {
        return Err(super::stage::GPU_IS_LOST);
    }
    Ok(current)
}

/// Clears a pending bit-2 hold from an already-read control word and returns
/// the restored word.
fn clear_link_speed_control_hold(io: &mut impl RegisterIo, current: u32) -> Result<u32, NvStatus> {
    // Bit 2 is the link-change hold bit (stock load clears it before touching
    // the link). A prior call whose restore write failed leaves it set: clear
    // it now to complete that pending restoration before a new operation.
    let saved = current & !4;
    if current & 4 != 0 {
        io.write32(NV_XVE_LINK_SPEED_CONTROL, saved)?;
    }
    Ok(saved)
}

/// Reads `NV_XVE_LINK_SPEED_CONTROL`, rejects PRI/bus-loss words, and clears a
/// pending bit-2 hold left by an earlier failed control-word restore. Returns
/// the restored word with bit 2 clear.
fn restore_link_speed_control_hold(io: &mut impl RegisterIo) -> Result<u32, NvStatus> {
    let current = read_link_speed_control(io)?;
    clear_link_speed_control_hold(io, current)
}

/// Clears a readable pending link-speed control hold, retrying a failed restore
/// write once. An unreadable control word does not establish a pending hold.
fn clear_pending_link_speed_control_hold(
    io: &mut impl RegisterIo,
) -> Result<(), PcieOverrideError> {
    match read_link_speed_control(io) {
        Ok(current) => clear_link_speed_control_hold_word(io, current),
        Err(_) => Ok(()),
    }
}

/// Clears a known pending link-speed control hold, requiring the control word
/// to be readable and retrying a failed restore write once.
fn clear_known_pending_link_speed_control_hold(
    io: &mut impl RegisterIo,
) -> Result<(), PcieOverrideError> {
    let current = read_link_speed_control(io).map_err(PcieOverrideError::LinkSpeedControl)?;
    clear_link_speed_control_hold_word(io, current)
}

/// Retries the hold restore write once and maps its failure to the hold error.
fn clear_link_speed_control_hold_word(
    io: &mut impl RegisterIo,
    current: u32,
) -> Result<(), PcieOverrideError> {
    let mut cleared = clear_link_speed_control_hold(io, current);
    if cleared.is_err() {
        cleared = clear_link_speed_control_hold(io, current);
    }
    cleared
        .map_err(PcieOverrideError::LinkSpeedControl)
        .map(|_| ())
}

pub const LINK_CTRL_RETRAIN_BIT: u32 = 1 << 5;
pub const LINK_STATUS_TRAINING_BIT: u32 = 1 << 27;
pub const LINK_CTRL_ASPM_MASK: u32 = 0x3;

/// Standard PCIe link generations (encoded 1..=5 in `LINK_STATUS[19:16]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum PcieSpeed {
    Gen1 = 1,
    Gen2 = 2,
    Gen3 = 3,
    Gen4 = 4,
    Gen5 = 5,
}

impl PcieSpeed {
    pub const fn from_raw(raw: u8) -> Option<Self> {
        match raw {
            1 => Some(Self::Gen1),
            2 => Some(Self::Gen2),
            3 => Some(Self::Gen3),
            4 => Some(Self::Gen4),
            5 => Some(Self::Gen5),
            _ => None,
        }
    }

    pub const fn from_u32(raw: u32) -> Option<Self> {
        if raw > u8::MAX as u32 {
            return None;
        }
        Self::from_raw(raw as u8)
    }

    /// Raw transfer rate per lane in MT/s.
    pub const fn mega_transfers_per_second(self) -> u32 {
        match self {
            Self::Gen1 => 2_500,
            Self::Gen2 => 5_000,
            Self::Gen3 => 8_000,
            Self::Gen4 => 16_000,
            Self::Gen5 => 32_000,
        }
    }

    /// Whole GT/s per lane, rounded down. Use `mega_transfers_per_second` for Gen1's 2.5 GT/s.
    pub const fn gts(self) -> u8 {
        (self.mega_transfers_per_second() / 1_000) as u8
    }
}

/// Resolves the upstream root port / bridge maximum supported PCIe generation (`PCI_EXP_LNKCAP_SLS`),
/// falling back to `fallback` when no upstream PCIe bridge is present (e.g. a virtualized root bus).
#[inline]
pub const fn resolve_upstream_max_speed(upstream_raw: u32, fallback: PcieSpeed) -> PcieSpeed {
    if upstream_raw >= 1 && upstream_raw <= 5 {
        match PcieSpeed::from_raw(upstream_raw as u8) {
            Some(s) => s,
            None => fallback,
        }
    } else {
        fallback
    }
}

/// Resolves the effective `force_pcie_gen` setting for `(domain, bus, dev, func)`:
/// returns a matching entry from `force_pcie_gen_map` (including explicit `0` to disable on
/// a specific GPU/riser), otherwise falls back to the global `force_pcie_gen` parameter (#168).
#[inline]
pub fn effective_pcie_gen_for_bdf(
    global_gen: u32,
    map_spec: &[u8],
    domain: u16,
    bus: u8,
    dev: u8,
    func: u8,
) -> u32 {
    if !map_spec.is_empty() {
        if let Some(val) =
            crate::gpu::hbm_clock::parse_bdf_clock_override_bytes(map_spec, domain, bus, dev, func)
        {
            return val;
        }
    }
    global_gen
}

/// A completed config-mirror retrain: the negotiated speeds and the endpoint
/// target word (`NV_XVE_LINK_CONTROL_STATUS_2`) the retrain replaced, kept for
/// a following PEX fallback rollback.
struct RetrainOutcome {
    before: PcieSpeed,
    after: PcieSpeed,
    /// Endpoint target replaced by this retrain; `None` when it was already at or above
    /// the requested speed and no target write happened.
    saved_lcs2: Option<u32>,
}

/// Outcome of a failed config-mirror retrain, distinguishing a clean endpoint
/// rollback from a failed endpoint target or rollback-strobe restoration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RetrainFailure {
    /// The endpoint target was restored and no rollback strobe failed.
    Clean(NvStatus),
    /// Restoring the endpoint target or issuing the rollback retrain strobe
    /// failed after the retrain error.
    Rollback {
        retrain: NvStatus,
        rollback: NvStatus,
    },
}

impl RetrainFailure {
    /// The original retrain error, preserved when rollback also failed.
    fn retrain(self) -> NvStatus {
        match self {
            Self::Clean(status)
            | Self::Rollback {
                retrain: status, ..
            } => status,
        }
    }
}

/// A failed state restoration after an opt-in PCIe link-speed override
/// attempt left host or GPU link state changed. The failing restore has
/// already been retried once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PcieOverrideError {
    /// Restoring the upstream bridge's original Target Link Speed failed with
    /// the kernel helper's nonzero status (a negative errno on config-space
    /// write failure, or `-EINVAL` when the saved target exceeds `LNKCAP`).
    UpstreamTarget(i32),
    /// Clearing the pending XVE link-speed control hold bit failed after its
    /// retry, or a known pending hold's control word could not be read.
    LinkSpeedControl(NvStatus),
    /// Restoring the endpoint `NV_XVE_LINK_CONTROL_STATUS_2` target after a
    /// retrain error or a failed PEX fallback, or issuing its rollback retrain
    /// strobe, failed. The variant is only returned when the rollback itself
    /// failed: `retrain` keeps the original retrain/PEX or triggering late
    /// status (diagnostic), while `rollback` is the failed endpoint restoration
    /// (the primary status callers should map). When upstream restoration also
    /// fails, [`PcieOverrideError::UpstreamTarget`] takes precedence and this
    /// variant is not returned.
    EndpointTarget {
        retrain: NvStatus,
        rollback: NvStatus,
    },
    /// After a failed PEX link-training command the negotiated link speed
    /// differed from the pre-attempt baseline.
    LinkChanged {
        before: PcieSpeed,
        observed: PcieSpeed,
    },
    /// Reading `NV_XVE_LINK_CONTROL_STATUS` to verify the pre-attempt baseline
    /// after a failed PEX link-training command failed.
    LinkStatusUnreadable(NvStatus),
    /// After a failed PEX link-training command the command register still
    /// reported busy or could not be read, so training completion was not
    /// confirmed and the attempt is not reported as a clean rollback.
    PexTrainingUnconfirmed(NvStatus),
}

/// Completes a no-op override return: on Pascal confirms any prior PEX command
/// is idle, then clears a readable pending link-speed control hold (retrying a
/// failed restore write once). An unreadable control word does not establish a
/// pending hold and does not fail a no-transition path.
fn finish_no_op_pcie_override<R: RegisterIo>(
    io: &mut R,
    pex_fallback: bool,
) -> Result<(), PcieOverrideError> {
    if pex_fallback {
        confirm_pex_idle(io).map_err(PcieOverrideError::PexTrainingUnconfirmed)?;
    }
    clear_pending_link_speed_control_hold(io)
}

/// Applies an opt-in PCIe link-speed override with upstream bridge coordination:
/// - Validates `req_gen` in `u32` before narrowing (rejecting out-of-range values like `258`).
/// - Clamps to `min(device_max, upstream_max)`.
/// - On Pascal (`pex_fallback`), a no-op request or an unreadable entry link
///   status still confirms any prior PEX command is idle before returning
///   `Ok(None)`; a readable pending link-speed control hold is cleared (and a
///   failed clear is retried once) even when no transition is requested. The
///   below-target retry confirms idle and resamples the baseline before raising
///   targets; if that pending command already reached `effective`, it is accepted
///   without a new target write.
/// - Saves the upstream bridge's original `PCI_EXP_LNKCTL2_TLS` before raising it, raising it
///   only when the saved target is a valid generation in `1..=5`, and restores the saved
///   upstream target if link retraining or the Pascal PEX fallback fails, retrying the restore
///   once, verifying the target reads back, and reporting [`PcieOverrideError::UpstreamTarget`]
///   when restoration is unconfirmed.
/// - On Pascal (`pex_fallback`), a retrain that leaves the link below `effective` is followed
///   by the PEX link-training command (`_nv017105`), which is what actually switches the
///   GP102 PHY. The original endpoint target replaced by the config-mirror retrain is
///   retained across the handoff and restored on PEX failure
///   ([`PcieOverrideError::EndpointTarget`] if that restore fails). A failed PEX attempt also
///   restores the original upstream target and retries clearing any pending link-speed
///   control hold; a hold that still cannot be cleared is reported as
///   [`PcieOverrideError::LinkSpeedControl`]. Before reporting a clean rollback, the PEX
///   command register must read idle (otherwise [`PcieOverrideError::PexTrainingUnconfirmed`])
///   and the negotiated speed must match the pre-attempt baseline
///   ([`PcieOverrideError::LinkChanged`] or [`PcieOverrideError::LinkStatusUnreadable`]
///   otherwise). On Pascal, the matching-speed retry, mirror-only success and clean mirror
///   rollback exits also confirm the PEX command is idle and resample the speed before
///   reporting success or a clean rollback.
/// - Clears a pending link-speed control hold before accepting a no-op or already-at-target
///   speed, reporting a mirror retrain success, or reporting a clean mirror rollback, retrying
///   a failed restore write once. An unreadable control word does not establish a pending
///   hold and does not fail a path that needs no transition.
/// - Reports a failed endpoint target or rollback-strobe restoration after a retrain error
///   as [`PcieOverrideError::EndpointTarget`] while keeping the original retrain error.
/// - Returns `Ok(Some(..))` only for a link-speed transition that succeeded with all state
///   restored (or an already-at-target transition), `Ok(None)` when no override was
///   attempted or a failed attempt rolled back cleanly, and `Err(..)` when a required
///   restoration or baseline verification failed.
/// - Any failure after the endpoint or upstream target was written (including late
///   PEX idle/link-status/hold-clear failures) attempts to restore the upstream
///   target, the endpoint target with a retrain strobe, and the link-speed control
///   hold before returning. A PEX fallback that completes below `effective` is not
///   rolled back: the observed lower speed is returned in the `Ok(Some(..))` tuple.
pub fn apply_pcie_gen_override_with_upstream<R: RegisterIo>(
    req_gen: u32,
    device_max: PcieSpeed,
    upstream_raw: u32,
    mut get_upstream_tls: impl FnMut() -> u32,
    mut set_upstream_tls: impl FnMut(u32) -> i32,
    pex_fallback: bool,
    io: &mut R,
    mut delay_us: impl FnMut(u32),
) -> Result<Option<(PcieSpeed, PcieSpeed, PcieSpeed)>, PcieOverrideError> {
    let requested = PcieSpeed::from_u32(req_gen);
    if !matches!(requested, Some(speed) if speed >= PcieSpeed::Gen2) {
        // An earlier override attempt may have left PEX busy (Pascal) or a
        // readable link-speed hold pending even though this open requests no
        // transition. Confirm idle where applicable and clear/report the
        // pending hold before accepting the no-op so it cannot move the link or
        // retain bit 2 during later adapter initialization.
        finish_no_op_pcie_override(io, pex_fallback)?;
    }
    let Some(requested) = requested else {
        return Ok(None);
    };
    if requested < PcieSpeed::Gen2 {
        return Ok(None);
    }
    let upstream_max = resolve_upstream_max_speed(upstream_raw, device_max);
    let effective = requested.min(device_max).min(upstream_max);
    if effective < PcieSpeed::Gen2 {
        // Same no-op recovery when the upstream/device clamp leaves no
        // effective transition to request.
        finish_no_op_pcie_override(io, pex_fallback)?;
        return Ok(None);
    }
    let bif = PcieBifState::new(device_max);
    let mut before = match bif.read_link_status(io) {
        Ok(status) => status.speed,
        Err(_) => {
            // Accepting an unreadable entry sample must still confirm a prior
            // Pascal PEX command is idle and recover a readable pending hold
            // before later adapter initialization can continue.
            finish_no_op_pcie_override(io, pex_fallback)?;
            return Ok(None);
        }
    };
    let mut pex_idle_confirmed = false;
    if before >= effective {
        // A previous PEX attempt whose control-word restore write failed leaves
        // the link-speed hold bit pending; clear it before reporting success so
        // the caller does not continue with a retained link-change hold. An
        // unreadable control word does not establish a pending hold and must
        // not fail a path (e.g. GA10x/Volta) that needs no transition. A failed
        // cleanup write is retried once.
        clear_pending_link_speed_control_hold(io)?;
        if pex_fallback {
            // A timed-out PEX command from an earlier attempt can still be busy
            // while the sampled speed already matches: confirm completion and
            // resample before accepting the matching speed as restored.
            confirm_pex_idle(io).map_err(PcieOverrideError::PexTrainingUnconfirmed)?;
            pex_idle_confirmed = true;
            let settled = match bif.read_link_status(io) {
                Ok(status) => status.speed,
                Err(status) => return Err(PcieOverrideError::LinkStatusUnreadable(status)),
            };
            if settled >= effective {
                return Ok(Some((before, effective, settled)));
            }
            before = settled;
        } else {
            return Ok(Some((before, effective, before)));
        }
    }
    if pex_fallback && !pex_idle_confirmed {
        // A previous PEX attempt that timed out can still own the link while a
        // retry samples a speed below the target. Confirm it has settled before
        // raising the bridge target or strobing the mirror retrain, then
        // resample the baseline that rollback comparisons use.
        confirm_pex_idle(io).map_err(PcieOverrideError::PexTrainingUnconfirmed)?;
        let settled = bif
            .read_link_status(io)
            .map_err(PcieOverrideError::LinkStatusUnreadable)?
            .speed;
        if settled >= effective {
            // The pending command already reached the target; accept it without
            // raising the bridge or strobing a retrain, clearing a readable hold.
            clear_pending_link_speed_control_hold(io)?;
            return Ok(Some((before, effective, settled)));
        }
        before = settled;
    }
    let prev_upstream = get_upstream_tls();
    // Raising a bridge whose current target could not be read could leave it
    // with no restorable baseline; skip the raise instead.
    let upstream_restorable = (1..=5).contains(&prev_upstream);
    let set_rc = if upstream_restorable {
        set_upstream_tls(effective as u32)
    } else {
        0
    };
    let mut restore_upstream = || -> Result<(), i32> {
        if set_rc != 0 || !upstream_restorable || prev_upstream == effective as u32 {
            return Ok(());
        }
        // A zero return from the kernel helper also covers a bridge that is
        // gone or whose capability reads failed before the write; verify the
        // target actually reads back as the saved value before reporting a
        // completed restoration.
        // `-EIO` (-5) reports a zero return whose readback does not show the
        // saved target.
        let mut last = -5;
        for _ in 0..2 {
            let status = set_upstream_tls(prev_upstream);
            if status == 0 && get_upstream_tls() == prev_upstream {
                return Ok(());
            }
            last = if status != 0 { status } else { -5 };
        }
        Err(last)
    };
    match bif.force_link_speed_with_retrain_checked(io, requested, upstream_max, &mut delay_us) {
        Ok(outcome) => {
            let mut after = outcome.after;
            if pex_fallback && outcome.after >= effective {
                // A pending PEX command can still complete and move the link
                // after the mirror retrain reached the target: confirm it is
                // idle and resample before reporting the transition.
                if let Err(status) = confirm_pex_idle(io) {
                    return rollback_override_targets(
                        io,
                        &bif,
                        before,
                        outcome.saved_lcs2,
                        pex_fallback,
                        status,
                        false,
                        &mut restore_upstream,
                        &mut delay_us,
                    )
                    .map(|()| None);
                }
                match bif.read_link_status(io) {
                    Ok(status) => after = status.speed,
                    Err(status) => {
                        return rollback_override_targets(
                            io,
                            &bif,
                            before,
                            outcome.saved_lcs2,
                            pex_fallback,
                            status,
                            false,
                            &mut restore_upstream,
                            &mut delay_us,
                        )
                        .map(|()| None);
                    }
                }
            }
            // `outcome.before` is the helper's entry sample; the outer `before`
            // stays the function-entry baseline the failed-fallback cleanup
            // below verifies against, so keep the two samples apart.
            let (helper_before, after) = (outcome.before, after);
            if !pex_fallback || after >= effective {
                // A previous PEX attempt may have left the link-speed hold bit
                // pending; clear a readable hold before reporting the mirror
                // success instead of leaving the obligation for a later call.
                if let Err(error) = clear_pending_link_speed_control_hold(io) {
                    let late_status = override_error_status(&error);
                    return rollback_override_targets(
                        io,
                        &bif,
                        before,
                        outcome.saved_lcs2,
                        pex_fallback,
                        late_status,
                        true,
                        &mut restore_upstream,
                        &mut delay_us,
                    )
                    .map(|()| None);
                }
                return Ok(Some((helper_before, effective, after)));
            }
            match bif.force_link_speed_with_pex(io, effective, &mut delay_us) {
                Ok(observed) => Ok(Some((helper_before, effective, observed))),
                Err(pex_error) => {
                    // Deliberately no retrain strobe on this path: the PEX engine
                    // reported an error, so restore the saved endpoint target
                    // without strobing, clear the hold, and report LinkChanged if
                    // the link moved. The rollback path above now confirms PEX
                    // idle before strobing; unifying this arm still needs hardware
                    // evidence and is a #2180 follow-up.
                    let upstream = restore_upstream();
                    // The config-mirror retrain raised the endpoint target to
                    // `effective`; restore the target it replaced so a failed
                    // PEX fallback does not leave it for a future retrain.
                    let endpoint = match outcome.saved_lcs2 {
                        Some(saved) => io.write32(NV_XVE_LINK_CONTROL_STATUS_2, saved),
                        None => Ok(()),
                    };
                    // `force_link_speed_with_pex` already attempted the restore on its
                    // error path; retry clearing a still-pending hold once so a single
                    // failed restore write does not leave the link-change hold behind.
                    let hold = restore_link_speed_control_hold(io);
                    match upstream {
                        Err(status) => Err(PcieOverrideError::UpstreamTarget(status)),
                        Ok(()) => {
                            if let Err(status) = endpoint {
                                return Err(PcieOverrideError::EndpointTarget {
                                    retrain: pex_error,
                                    rollback: status,
                                });
                            }
                            hold.map_err(PcieOverrideError::LinkSpeedControl)?;
                            confirm_pex_idle(io)
                                .map_err(PcieOverrideError::PexTrainingUnconfirmed)?;
                            // A failed PEX command may have moved the link before
                            // its polling or readback failed; do not report a
                            // clean rollback while the link is not at baseline.
                            match bif.read_link_status(io) {
                                Ok(status) if status.speed == before => Ok(None),
                                Ok(status) => Err(PcieOverrideError::LinkChanged {
                                    before,
                                    observed: status.speed,
                                }),
                                Err(status) => Err(PcieOverrideError::LinkStatusUnreadable(status)),
                            }
                        }
                    }
                }
            }
        }
        Err(failure) => {
            restore_upstream().map_err(PcieOverrideError::UpstreamTarget)?;
            match failure {
                RetrainFailure::Clean(_) => {
                    // A previous PEX attempt may have left the link-speed hold bit
                    // pending; clear a readable hold before reporting a clean
                    // rollback instead of leaving the obligation for a later call.
                    clear_pending_link_speed_control_hold(io)?;
                    if pex_fallback {
                        // A pending PEX command can still complete and move the
                        // link after the clean rollback: confirm it is idle and
                        // recheck the baseline before reporting the rollback.
                        confirm_pex_idle(io).map_err(PcieOverrideError::PexTrainingUnconfirmed)?;
                        match bif.read_link_status(io) {
                            Ok(status) if status.speed == before => Ok(None),
                            Ok(status) => Err(PcieOverrideError::LinkChanged {
                                before,
                                observed: status.speed,
                            }),
                            Err(status) => Err(PcieOverrideError::LinkStatusUnreadable(status)),
                        }
                    } else {
                        Ok(None)
                    }
                }
                RetrainFailure::Rollback { retrain, rollback } => {
                    Err(PcieOverrideError::EndpointTarget { retrain, rollback })
                }
            }
        }
    }
}

/// Writes the saved endpoint target word without triggering a retrain.
fn write_endpoint_target<R: RegisterIo>(io: &mut R, saved_lcs2: u32) -> Result<(), NvStatus> {
    io.write32(NV_XVE_LINK_CONTROL_STATUS_2, saved_lcs2)
}

/// Triggers an endpoint retrain and waits for link training to settle. Returns
/// the first register or training timeout.
fn retrain_endpoint_link<R: RegisterIo>(
    io: &mut R,
    delay_us: &mut impl FnMut(u32),
) -> Result<(), NvStatus> {
    let cur1 = io.read32(NV_XVE_LINK_CONTROL_STATUS)?;
    if super::bar0_poll::is_pri_fault_word(cur1) {
        return Err(super::stage::GPU_IS_LOST);
    }
    io.write32(NV_XVE_LINK_CONTROL_STATUS, cur1 | LINK_CTRL_RETRAIN_BIT)?;
    PcieBifState::wait_for_link_training_clear(io, delay_us)
}

/// Restores the upstream and endpoint targets, clears a pending hold, confirms
/// PEX idle when applicable, retrains the endpoint only after idle is confirmed,
/// and verifies the link returned to `before`.
fn rollback_override_targets<R: RegisterIo>(
    io: &mut R,
    bif: &PcieBifState,
    before: PcieSpeed,
    saved_lcs2: Option<u32>,
    pex_fallback: bool,
    late_status: NvStatus,
    hold_known_pending: bool,
    restore_upstream: &mut impl FnMut() -> Result<(), i32>,
    delay_us: &mut impl FnMut(u32),
) -> Result<(), PcieOverrideError> {
    // Restore the bridge and endpoint targets even when PEX has not been
    // confirmed idle: leaving both targets raised is worse. Do not issue the
    // endpoint retrain strobe until the PEX command register is confirmed
    // idle (or PEX fallback was not used), so a busy PEX command is never
    // raced by a retrain. The final idle and speed checks below gate the clean
    // rollback result.
    let upstream = restore_upstream();
    let endpoint = match saved_lcs2 {
        Some(saved) => write_endpoint_target(io, saved),
        None => Ok(()),
    };
    let hold = if hold_known_pending {
        clear_known_pending_link_speed_control_hold(io)
    } else {
        clear_pending_link_speed_control_hold(io)
    };
    let pex_idle = if pex_fallback {
        confirm_pex_idle(io)
    } else {
        Ok(())
    };
    let retrain = if saved_lcs2.is_some() && endpoint.is_ok() && pex_idle.is_ok() {
        retrain_endpoint_link(io, delay_us)
    } else {
        Ok(())
    };
    if let Err(status) = upstream {
        return Err(PcieOverrideError::UpstreamTarget(status));
    }
    if let Err(status) = endpoint {
        return Err(PcieOverrideError::EndpointTarget {
            retrain: late_status,
            rollback: status,
        });
    }
    if let Err(status) = retrain {
        return Err(PcieOverrideError::EndpointTarget {
            retrain: late_status,
            rollback: status,
        });
    }
    hold?;
    pex_idle.map_err(PcieOverrideError::PexTrainingUnconfirmed)?;
    match bif.read_link_status(io) {
        Ok(status) if status.speed == before => Ok(()),
        Ok(status) => Err(PcieOverrideError::LinkChanged {
            before,
            observed: status.speed,
        }),
        Err(status) => Err(PcieOverrideError::LinkStatusUnreadable(status)),
    }
}

/// Maps a rollback error to the diagnostic `late_status` used when a late
/// hold-clear failure triggers rollback. Caller-facing errno mapping lives in
/// `adapter_start::apply_opt_in_pcie_gen_override`.
fn override_error_status(error: &PcieOverrideError) -> NvStatus {
    match *error {
        PcieOverrideError::UpstreamTarget(_) | PcieOverrideError::LinkChanged { .. } => {
            PEX_LINK_TRAIN_TIMEOUT
        }
        PcieOverrideError::LinkSpeedControl(status)
        | PcieOverrideError::LinkStatusUnreadable(status)
        | PcieOverrideError::PexTrainingUnconfirmed(status) => status,
        PcieOverrideError::EndpointTarget { rollback, .. } => rollback,
    }
}

/// PCIe Active State Power Management (ASPM) mode (`LINK_CONTROL[1:0]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum AspmMode {
    Disabled = 0,
    L0s = 1,
    L1 = 2,
    L0sL1 = 3,
}

/// Live PCIe link telemetry (`0x208018*` `NV2080_CTRL_CMD_BUS_GET_PCI_INFO`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PcieLinkStatus {
    pub speed: PcieSpeed,
    pub width: u8,
    pub aspm: AspmMode,
}

/// Per-GPU `OBJBIF` PCIe link & ASPM state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PcieBifState {
    pub max_speed: PcieSpeed,
    pub aspm_l1_war_3729821: bool,
    pub disable_aspm_flags: u32,
}

impl Default for PcieBifState {
    fn default() -> Self {
        Self::new(PcieSpeed::Gen3)
    }
}

impl PcieBifState {
    pub const fn new(max_speed: PcieSpeed) -> Self {
        Self {
            max_speed,
            aspm_l1_war_3729821: false,
            disable_aspm_flags: 0,
        }
    }

    /// Reads current PCIe link speed, negotiated lane width, and ASPM mode from `NV_XVE_LINK_CONTROL_STATUS`.
    ///
    /// A PRI/bus-loss readback (`0xffff_ffff` or `0xbadxxxxx`) is rejected instead of
    /// decoding its invalid speed field as Gen1.
    pub fn read_link_status(&self, io: &mut impl RegisterIo) -> Result<PcieLinkStatus, NvStatus> {
        let reg = io.read32(NV_XVE_LINK_CONTROL_STATUS)?;
        if super::bar0_poll::is_pri_fault_word(reg) {
            return Err(super::stage::GPU_IS_LOST);
        }
        let raw_speed = ((reg >> 16) & 0xf) as u8;
        let width = ((reg >> 20) & 0x3f) as u8;
        let aspm = match (reg & LINK_CTRL_ASPM_MASK) as u8 {
            1 => AspmMode::L0s,
            2 => AspmMode::L1,
            3 => AspmMode::L0sL1,
            _ => AspmMode::Disabled,
        };
        let speed = PcieSpeed::from_raw(raw_speed).unwrap_or(PcieSpeed::Gen1);
        Ok(PcieLinkStatus { speed, width, aspm })
    }

    /// Forces the link to `target` through the PEX link-training command register
    /// (`NV_XVE_PEX_LINK_CONTROL`), the register protocol of stock `_nv017105`. The GV100
    /// load path (`gpu::gv100_link`) drives the same protocol through its load timers and
    /// BIF policy callbacks; this compact helper serves the opt-in link override outside
    /// that load context.
    ///
    /// Returns the speed observed after the attempt: a link that never reaches `target`
    /// is reported as the lower speed, not as an error. The XVE link-speed control word
    /// (`NV_XVE_LINK_SPEED_CONTROL` bit 2) is held for the attempt and its restore is
    /// attempted on both success and every error path. A restore write that fails keeps the original word
    /// (the hold bit stays visible in the register) so the next call retries clearing it
    /// before touching the link again; the restore failure is returned even when the
    /// link operation also failed.
    ///
    /// Deliberately omitted from the full `_nv017105` sequence (stock divergence SD-64):
    /// the `NV_XVE_PRIV_XV_0` bits 7/8 force-and-restore (the controls are already set on
    /// this board and the helper has no BIF policy callbacks to restore them) and the
    /// `0x137450 = 3` write when `gpu_4de5` is present.
    pub fn force_link_speed_with_pex(
        &self,
        io: &mut impl RegisterIo,
        target: PcieSpeed,
        mut delay_us: impl FnMut(u32),
    ) -> Result<PcieSpeed, NvStatus> {
        if !matches!(target, PcieSpeed::Gen1 | PcieSpeed::Gen2 | PcieSpeed::Gen3) {
            return Err(NvStatus(0x1f)); // NV_ERR_INVALID_ARGUMENT
        }
        let saved = restore_link_speed_control_hold(io)?;
        let result = (|| -> Result<PcieSpeed, NvStatus> {
            io.write32(NV_XVE_LINK_SPEED_CONTROL, saved | 4)?;
            let mut initial = read_pex_link_control(io)?;
            for _ in 0..200 {
                if initial & PEX_COMMAND_MASK == 0 {
                    break;
                }
                delay_us(PEX_POLL_DELAY_US);
                initial = read_pex_link_control(io)?;
            }
            if initial & PEX_COMMAND_MASK != 0 {
                return Err(PEX_LINK_TRAIN_TIMEOUT); // NV_ERR_TIMEOUT
            }
            let width = match self.read_link_status(io)?.width {
                1 => 7,
                2 => 6,
                4 => 5,
                8 => 4,
                _ => 0,
            };
            let speed = (3 - target as u32) << PEX_SPEED_SHIFT;
            let command = (initial & !(PEX_SPEED_MASK | PEX_WIDTH_MASK))
                | (speed & PEX_SPEED_MASK)
                | ((width << PEX_WIDTH_SHIFT) & PEX_WIDTH_MASK);
            let mut accepted = false;
            for _ in 0..200 {
                io.write32(NV_XVE_PEX_LINK_CONTROL, command)?;
                if read_pex_link_control(io)? == command {
                    accepted = true;
                    break;
                }
                delay_us(PEX_POLL_DELAY_US);
            }
            if !accepted {
                return Err(PEX_LINK_TRAIN_TIMEOUT); // NV_ERR_TIMEOUT
            }
            // Stock clears bits[3:0] only before setting the trigger bit (gv100_link.rs).
            let trigger = (command & !15) | 1;
            let mut observed = self.read_link_status(io)?.speed;
            let mut budget = PEX_TRAIN_POLL_BUDGET;
            let mut expired = false;
            for _ in 0..11 {
                // A final idle poll that consumes the last budget slot must not
                // be followed by another trigger that gets no completion poll.
                if budget == 0 {
                    break;
                }
                io.write32(NV_XVE_PEX_LINK_CONTROL, trigger)?;
                loop {
                    if budget == 0 {
                        expired = true;
                        break;
                    }
                    budget -= 1;
                    let value = read_pex_link_control(io)?;
                    if value & PEX_COMMAND_MASK == 0 {
                        break;
                    }
                    delay_us(PEX_POLL_DELAY_US);
                }
                observed = self.read_link_status(io)?.speed;
                if observed == target || expired {
                    break;
                }
            }
            if expired {
                // The shared poll budget ran out with the command still busy:
                // the sampled speed is not a completed observation, and the
                // command word must not be rewritten while it is busy.
                return Err(PEX_LINK_TRAIN_TIMEOUT);
            }
            if observed != target {
                let value = read_pex_link_control(io)?;
                let speed = match observed {
                    PcieSpeed::Gen2 => 1,
                    PcieSpeed::Gen3 => 0,
                    _ => 2,
                } << PEX_SPEED_SHIFT;
                io.write32(NV_XVE_PEX_LINK_CONTROL, (value & !PEX_SPEED_MASK) | speed)?;
            }
            Ok(observed)
        })();
        // Attempt the control-word restore on every path. Its failure is the
        // status returned even when the link operation also failed: the hold bit
        // was not cleared and remains pending in the register.
        io.write32(NV_XVE_LINK_SPEED_CONTROL, saved)?;
        result
    }

    /// Programs target PCIe generation in `NV_XVE_LINK_CONTROL_STATUS_2` and triggers link retrain.
    pub fn set_target_speed(
        &self,
        io: &mut impl RegisterIo,
        target: PcieSpeed,
    ) -> Result<(), NvStatus> {
        if target > self.max_speed {
            return Err(NvStatus(0x1f)); // NV_ERR_INVALID_ARGUMENT
        }
        let cur2 = io.read32(NV_XVE_LINK_CONTROL_STATUS_2)?;
        let next2 = (cur2 & !0xf) | (target as u32);
        io.write32(NV_XVE_LINK_CONTROL_STATUS_2, next2)?;
        let cur1 = io.read32(NV_XVE_LINK_CONTROL_STATUS)?;
        io.write32(NV_XVE_LINK_CONTROL_STATUS, cur1 | LINK_CTRL_RETRAIN_BIT)
    }

    fn wait_for_link_training_clear(
        io: &mut impl RegisterIo,
        delay_us: &mut impl FnMut(u32),
    ) -> Result<(), NvStatus> {
        for _ in 0..200 {
            let st = io.read32(NV_XVE_LINK_CONTROL_STATUS)?;
            if (st & LINK_STATUS_TRAINING_BIT) == 0 {
                return Ok(());
            }
            delay_us(500);
        }
        Err(PEX_LINK_TRAIN_TIMEOUT) // NV_ERR_TIMEOUT
    }

    fn retrain_to_effective_speed(
        &self,
        io: &mut impl RegisterIo,
        before: PcieSpeed,
        effective: PcieSpeed,
        mut delay_us: impl FnMut(u32),
    ) -> Result<RetrainOutcome, RetrainFailure> {
        let saved_lcs2 = io
            .read32(NV_XVE_LINK_CONTROL_STATUS_2)
            .map_err(RetrainFailure::Clean)?;
        if super::bar0_poll::is_pri_fault_word(saved_lcs2) {
            return Err(RetrainFailure::Clean(super::stage::GPU_IS_LOST));
        }
        io.write32(
            NV_XVE_LINK_CONTROL_STATUS_2,
            (saved_lcs2 & !0xf) | (effective as u32),
        )
        .map_err(RetrainFailure::Clean)?;
        let mut retrain_triggered = false;
        let result: Result<PcieSpeed, NvStatus> = (|| {
            let cur1 = io.read32(NV_XVE_LINK_CONTROL_STATUS)?;
            if super::bar0_poll::is_pri_fault_word(cur1) {
                return Err(super::stage::GPU_IS_LOST);
            }
            io.write32(NV_XVE_LINK_CONTROL_STATUS, cur1 | LINK_CTRL_RETRAIN_BIT)?;
            retrain_triggered = true;
            Self::wait_for_link_training_clear(io, &mut delay_us)?;
            Ok(self.read_link_status(io)?.speed)
        })();
        let retrain = match result {
            Ok(after) => {
                return Ok(RetrainOutcome {
                    before,
                    after,
                    saved_lcs2: Some(saved_lcs2),
                })
            }
            Err(status) => status,
        };
        // Once the target write succeeds, restore the original target on
        // any subsequent error; issue a rollback retrain strobe only if
        // restoring `orig_lcs2` succeeded and a retrain was already kicked off.
        let rollback = match io.write32(NV_XVE_LINK_CONTROL_STATUS_2, saved_lcs2) {
            Ok(()) if retrain_triggered => match io.read32(NV_XVE_LINK_CONTROL_STATUS) {
                Ok(cur1) if !super::bar0_poll::is_pri_fault_word(cur1) => io
                    .write32(NV_XVE_LINK_CONTROL_STATUS, cur1 | LINK_CTRL_RETRAIN_BIT)
                    .err(),
                Ok(_) => Some(super::stage::GPU_IS_LOST),
                Err(error) => Some(error),
            },
            Ok(()) => None,
            Err(error) => Some(error),
        };
        match rollback {
            None => Err(RetrainFailure::Clean(retrain)),
            Some(rollback) => Err(RetrainFailure::Rollback { retrain, rollback }),
        }
    }

    /// Forces a target PCIe generation (`#168`: mining card Gen1->Gen2 / legacy host Gen3),
    /// clamping to `min(self.max_speed, upstream_max)`, polling `LINK_STATUS_TRAINING_BIT` to
    /// completion, and attempting to restore the original target on subsequent failure.
    pub fn force_link_speed_with_retrain(
        &self,
        io: &mut impl RegisterIo,
        requested: PcieSpeed,
        upstream_max: PcieSpeed,
        delay_us: impl FnMut(u32),
    ) -> Result<(PcieSpeed, PcieSpeed), NvStatus> {
        self.force_link_speed_with_retrain_checked(io, requested, upstream_max, delay_us)
            .map(|outcome| (outcome.before, outcome.after))
            .map_err(RetrainFailure::retrain)
    }

    fn force_link_speed_with_retrain_checked(
        &self,
        io: &mut impl RegisterIo,
        requested: PcieSpeed,
        upstream_max: PcieSpeed,
        delay_us: impl FnMut(u32),
    ) -> Result<RetrainOutcome, RetrainFailure> {
        let before = self
            .read_link_status(io)
            .map_err(RetrainFailure::Clean)?
            .speed;
        let effective = requested.min(self.max_speed).min(upstream_max);
        if before >= effective {
            return Ok(RetrainOutcome {
                before,
                after: before,
                saved_lcs2: None,
            });
        }
        self.retrain_to_effective_speed(io, before, effective, delay_us)
    }

    /// Transitions the PCIe link in EITHER direction (`Gen3 -> Gen1` on P8 idle or
    /// `Gen1 -> Gen3` on wake, `#397`), clamping to `min(self.max_speed, upstream_max)`.
    /// Confirms the PEX command register is idle before strobing a retrain and
    /// resamples after each idle confirmation. Also returns the single baseline
    /// speed read on entry (`Some(before)`) when a subsequent step fails so callers
    /// never lose the restoration baseline.
    pub fn transition_link_speed_with_retrain_tracked(
        &self,
        io: &mut impl RegisterIo,
        requested: PcieSpeed,
        upstream_max: PcieSpeed,
        mut delay_us: impl FnMut(u32),
    ) -> Result<(PcieSpeed, PcieSpeed), (NvStatus, Option<PcieSpeed>)> {
        let lcs0 = io
            .read32(NV_XVE_LINK_CONTROL_STATUS)
            .map_err(|st| (st, None))?;
        if super::bar0_poll::is_pri_fault_word(lcs0) {
            return Err((super::stage::GPU_IS_LOST, None));
        }
        let entry_speed =
            PcieSpeed::from_raw(((lcs0 >> 16) & 0xf) as u8).unwrap_or(PcieSpeed::Gen1);
        let effective = requested.min(self.max_speed).min(upstream_max);
        let before = if (lcs0 & LINK_STATUS_TRAINING_BIT) != 0 {
            // Never report a no-op match or mid-training baseline while an earlier
            // (e.g. rollback) retrain is still in flight: wait for training to settle
            // and use the settled pre-change speed as `before`.
            Self::wait_for_link_training_clear(io, &mut delay_us)
                .map_err(|st| (st, Some(entry_speed)))?;
            self.read_link_status(io)
                .map_err(|st| (st, Some(entry_speed)))?
                .speed
        } else {
            entry_speed
        };
        // A settled speed readback does not complete a pending control-word
        // restore left by an earlier failed PEX attempt; finish it before
        // accepting the matching-speed result, retraining, or reporting the
        // saved target as restored.
        restore_link_speed_control_hold(io).map_err(|st| (st, Some(before)))?;
        // A previous PEX command left busy by a timeout can still complete and
        // move the link after this readback. Confirm it is idle, then resample
        // before comparing against `effective` or retraining so a completion in
        // that window is reflected in both the comparison and returned baseline.
        confirm_pex_idle(io).map_err(|st| (st, Some(before)))?;
        let before = self
            .read_link_status(io)
            .map_err(|st| (st, Some(before)))?
            .speed;
        if before == effective {
            let settled = self
                .read_link_status(io)
                .map_err(|st| (st, Some(before)))?
                .speed;
            return Ok((before, settled));
        }
        self.retrain_to_effective_speed(io, before, effective, delay_us)
            .map_err(|failure| (failure.retrain(), Some(before)))?;
        // An earlier PEX command left busy by a timeout can still complete and
        // move the link after the mirror retrain: confirm it is idle and
        // re-sample the negotiated speed before reporting the transition.
        confirm_pex_idle(io).map_err(|st| (st, Some(before)))?;
        let settled = self
            .read_link_status(io)
            .map_err(|st| (st, Some(before)))?
            .speed;
        Ok((before, settled))
    }

    /// Transitions the PCIe link in EITHER direction (`Gen3 -> Gen1` on P8 idle or
    /// `Gen1 -> Gen3` on wake, `#397`), clamping to `min(self.max_speed, upstream_max)`.
    pub fn transition_link_speed_with_retrain(
        &self,
        io: &mut impl RegisterIo,
        requested: PcieSpeed,
        upstream_max: PcieSpeed,
        delay_us: impl FnMut(u32),
    ) -> Result<(PcieSpeed, PcieSpeed), NvStatus> {
        self.transition_link_speed_with_retrain_tracked(io, requested, upstream_max, delay_us)
            .map_err(|(st, _)| st)
    }

    /// Configures PCIe ASPM mode while respecting `RMDisableGpuASPMFlags` and `RMAspmL1War3729821`.
    pub fn configure_aspm(
        &self,
        io: &mut impl RegisterIo,
        requested: AspmMode,
    ) -> Result<AspmMode, NvStatus> {
        let mut bits = requested as u32;
        if self.aspm_l1_war_3729821 || (self.disable_aspm_flags & 0x2) != 0 {
            bits &= !0x2; // mask L1
        }
        if (self.disable_aspm_flags & 0x1) != 0 {
            bits &= !0x1; // mask L0s
        }
        let cur = io.read32(NV_XVE_LINK_CONTROL_STATUS)?;
        io.write32(
            NV_XVE_LINK_CONTROL_STATUS,
            (cur & !LINK_CTRL_ASPM_MASK) | bits,
        )?;
        Ok(match bits {
            1 => AspmMode::L0s,
            2 => AspmMode::L1,
            3 => AspmMode::L0sL1,
            _ => AspmMode::Disabled,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transfer_rates_preserve_gen1_precision_and_whole_gts() {
        for (speed, mt_s, gt_s) in [
            (PcieSpeed::Gen1, 2_500, 2),
            (PcieSpeed::Gen2, 5_000, 5),
            (PcieSpeed::Gen3, 8_000, 8),
            (PcieSpeed::Gen4, 16_000, 16),
            (PcieSpeed::Gen5, 32_000, 32),
        ] {
            assert_eq!(speed.mega_transfers_per_second(), mt_s);
            assert_eq!(speed.gts(), gt_s);
        }
    }

    struct MockBifRegs {
        lcs: u32,
        lcs2: u32,
    }

    impl RegisterIo for MockBifRegs {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            match offset {
                NV_XVE_LINK_CONTROL_STATUS => Ok(self.lcs),
                NV_XVE_LINK_CONTROL_STATUS_2 => Ok(self.lcs2),
                _ => Ok(0),
            }
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            match offset {
                NV_XVE_LINK_CONTROL_STATUS => self.lcs = value,
                NV_XVE_LINK_CONTROL_STATUS_2 => self.lcs2 = value,
                _ => {}
            }
            Ok(())
        }
    }

    struct FaultBifRegs {
        inner: MockBifRegs,
        fail_at: usize,
        calls: usize,
        rollback_writes: usize,
        fail_rollback: bool,
    }

    impl FaultBifRegs {
        fn new(fail_at: usize) -> Self {
            Self {
                inner: MockBifRegs {
                    lcs: (16 << 20) | (1 << 16),
                    lcs2: 0xa1,
                },
                fail_at,
                calls: 0,
                rollback_writes: 0,
                fail_rollback: false,
            }
        }
        fn check(&mut self) -> Result<(), NvStatus> {
            self.calls += 1;
            if self.calls == self.fail_at {
                Err(NvStatus(0x56))
            } else {
                Ok(())
            }
        }
    }

    impl RegisterIo for FaultBifRegs {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            self.check()?;
            self.inner.read32(offset)
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.check()?;
            if offset == NV_XVE_LINK_CONTROL_STATUS_2 && value == 0xa1 {
                self.rollback_writes += 1;
                if self.fail_rollback {
                    return Err(NvStatus(0x1f));
                }
            }
            self.inner.write32(offset, value)
        }
    }

    #[test]
    fn retrain_restores_endpoint_target_after_register_errors() {
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        // LCS read, retrain write, first poll read, final status read.
        for fail_at in 4..=7 {
            let mut regs = FaultBifRegs::new(fail_at);
            assert_eq!(
                bif.force_link_speed_with_retrain(
                    &mut regs,
                    PcieSpeed::Gen3,
                    PcieSpeed::Gen3,
                    |_| {},
                ),
                Err(NvStatus(0x56)),
            );
            assert_eq!(regs.inner.lcs2, 0xa1, "failure at operation {fail_at}");
            assert_eq!(regs.rollback_writes, 1);
        }
    }

    #[test]
    fn retrain_preserves_original_error_if_rollback_also_fails() {
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        let mut regs = FaultBifRegs::new(6);
        regs.fail_rollback = true;
        assert_eq!(
            bif.force_link_speed_with_retrain(&mut regs, PcieSpeed::Gen3, PcieSpeed::Gen3, |_| {},),
            Err(NvStatus(0x56)),
        );
        assert_eq!(regs.rollback_writes, 1);
    }

    #[test]
    fn retrain_does_not_rollback_before_target_write_succeeds() {
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        for fail_at in 1..=3 {
            let mut regs = FaultBifRegs::new(fail_at);
            assert_eq!(
                bif.force_link_speed_with_retrain(
                    &mut regs,
                    PcieSpeed::Gen3,
                    PcieSpeed::Gen3,
                    |_| {},
                ),
                Err(NvStatus(0x56)),
            );
            assert_eq!(regs.inner.lcs2, 0xa1);
            assert_eq!(regs.rollback_writes, 0);
        }
    }

    #[test]
    fn retrain_register_failure_restores_endpoint_and_bridge_targets() {
        let mut regs = FaultBifRegs::new(7);
        let mut bridge_tls = 1u32;
        let res = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || 1,
            |v| {
                bridge_tls = v;
                0
            },
            false,
            &mut regs,
            |_| {},
        );
        assert_eq!(res, Ok(None));
        assert_eq!(bridge_tls, 1);
        assert_eq!(regs.inner.lcs2, 0xa1);
        assert_eq!(regs.rollback_writes, 1);
    }

    #[test]
    fn override_propagates_a_failed_endpoint_target_restore() {
        let mut regs = FaultBifRegs::new(6);
        regs.fail_rollback = true;
        let mut bridge_tls = 1u32;
        let res = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || 1,
            |v| {
                bridge_tls = v;
                0
            },
            false,
            &mut regs,
            |_| {},
        );
        assert_eq!(
            res,
            Err(PcieOverrideError::EndpointTarget {
                retrain: NvStatus(0x56),
                rollback: NvStatus(0x1f),
            })
        );
        assert_eq!(bridge_tls, 1, "upstream target still restored");
        assert_eq!(regs.rollback_writes, 1);
        assert_eq!(
            regs.inner.lcs2 & 0xf,
            3,
            "raised endpoint target remains after the failed restore"
        );
    }

    struct StrobeFailBifRegs {
        inner: MockBifRegs,
        retrain_strobes: u32,
        fail_strobe: bool,
    }

    impl RegisterIo for StrobeFailBifRegs {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            self.inner.read32(offset)
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            if offset == NV_XVE_LINK_CONTROL_STATUS && (value & LINK_CTRL_RETRAIN_BIT) != 0 {
                self.retrain_strobes += 1;
                if self.fail_strobe && self.retrain_strobes == 2 {
                    return Err(NvStatus(0x20));
                }
            }
            self.inner.write32(offset, value)
        }
    }

    #[test]
    fn override_propagates_a_failed_rollback_retrain_strobe() {
        let mut regs = StrobeFailBifRegs {
            inner: MockBifRegs {
                lcs: LINK_STATUS_TRAINING_BIT | (1 << 16),
                lcs2: 0xa1,
            },
            retrain_strobes: 0,
            fail_strobe: true,
        };
        let mut bridge_tls = 1u32;
        let res = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || 1,
            |v| {
                bridge_tls = v;
                0
            },
            false,
            &mut regs,
            |_| {},
        );
        assert_eq!(
            res,
            Err(PcieOverrideError::EndpointTarget {
                retrain: PEX_LINK_TRAIN_TIMEOUT,
                rollback: NvStatus(0x20),
            })
        );
        assert_eq!(bridge_tls, 1, "upstream target restored");
        assert_eq!(regs.inner.lcs2, 0xa1, "endpoint target restored");
        assert_eq!(regs.retrain_strobes, 2);

        // The public retrain helper preserves the original retrain error when
        // the rollback strobe also fails.
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        let mut raw = StrobeFailBifRegs {
            inner: MockBifRegs {
                lcs: LINK_STATUS_TRAINING_BIT | (1 << 16),
                lcs2: 0xa1,
            },
            retrain_strobes: 0,
            fail_strobe: true,
        };
        assert_eq!(
            bif.force_link_speed_with_retrain(&mut raw, PcieSpeed::Gen3, PcieSpeed::Gen3, |_| {}),
            Err(PEX_LINK_TRAIN_TIMEOUT)
        );
        assert_eq!(raw.inner.lcs2, 0xa1);
        assert_eq!(raw.retrain_strobes, 2);
    }

    #[test]
    fn read_link_status_rejects_pri_fault_readback() {
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        for fault in [u32::MAX, 0xbad0_0000, 0xbadf_1100] {
            let mut regs = MockBifRegs {
                lcs: fault,
                lcs2: 3,
            };
            assert_eq!(
                bif.read_link_status(&mut regs),
                Err(crate::gpu::stage::GPU_IS_LOST),
                "{fault:#x}"
            );
        }
        // A valid Gen1 link status is still decoded as Gen1.
        let mut gen1 = MockBifRegs {
            lcs: (16 << 20) | (1 << 16),
            lcs2: 1,
        };
        assert_eq!(
            bif.read_link_status(&mut gen1).unwrap().speed,
            PcieSpeed::Gen1
        );
    }

    #[test]
    fn tracked_transition_rejects_pri_fault_entry_word_without_a_baseline() {
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        for fault in [u32::MAX, 0xbad0_0000, 0xbadf_1100] {
            let mut regs = MockBifRegs {
                lcs: fault,
                lcs2: 3,
            };
            assert_eq!(
                bif.transition_link_speed_with_retrain_tracked(
                    &mut regs,
                    PcieSpeed::Gen1,
                    PcieSpeed::Gen3,
                    |_| {},
                ),
                Err((crate::gpu::stage::GPU_IS_LOST, None)),
                "{fault:#x}"
            );
        }
    }

    #[test]
    fn pex_force_rejects_a_pri_fault_link_speed_control_before_any_write() {
        struct FaultedControl {
            fault: u32,
            writes: usize,
        }
        impl RegisterIo for FaultedControl {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                Ok(if offset == NV_XVE_LINK_SPEED_CONTROL {
                    self.fault
                } else {
                    0
                })
            }
            fn write32(&mut self, _offset: u32, _value: u32) -> Result<(), NvStatus> {
                self.writes += 1;
                Ok(())
            }
        }
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        for fault in [u32::MAX, 0xbadf_1100] {
            let mut regs = FaultedControl { fault, writes: 0 };
            assert_eq!(
                bif.force_link_speed_with_pex(&mut regs, PcieSpeed::Gen1, |_| {}),
                Err(crate::gpu::stage::GPU_IS_LOST),
                "{fault:#x}"
            );
            assert_eq!(
                regs.writes, 0,
                "{fault:#x}: a faulted control word must not be written"
            );
        }
    }

    #[test]
    fn pex_force_rejects_an_unreadable_link_status() {
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        let mut regs = MockBifRegs {
            lcs: u32::MAX,
            lcs2: 1,
        };
        assert_eq!(
            bif.force_link_speed_with_pex(&mut regs, PcieSpeed::Gen1, |_| {}),
            Err(crate::gpu::stage::GPU_IS_LOST)
        );
    }

    #[test]
    fn pex_force_rejects_pri_fault_link_status_before_programming_pex() {
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        for fault in [u32::MAX, 0xbad0_0000, 0xbadf_1100] {
            let mut regs = MockPexRegs::new(fault, 0x0064_0003);
            let initial_pex = regs.pex;
            assert_eq!(
                bif.force_link_speed_with_pex(&mut regs, PcieSpeed::Gen3, |_| {}),
                Err(crate::gpu::stage::GPU_IS_LOST),
                "{fault:#x}"
            );
            assert_eq!(regs.trigger_writes, 0, "{fault:#x}: no PEX trigger write");
            assert_eq!(regs.pex, initial_pex, "{fault:#x}: no PEX command write");
            assert_eq!(
                regs.link_control, 0x0064_0003,
                "{fault:#x}: hold word restored"
            );
        }
    }

    #[test]
    fn bif_reads_gen3_x16_switches_speed_and_applies_aspm_war() {
        let mut regs = MockBifRegs {
            lcs: (16 << 20) | (3 << 16), // Gen3 x16
            lcs2: 3,
        };
        let mut bif = PcieBifState::new(PcieSpeed::Gen3);
        let st = bif.read_link_status(&mut regs).unwrap();
        assert_eq!(st.speed, PcieSpeed::Gen3);
        assert_eq!(st.width, 16);

        assert_eq!(
            bif.set_target_speed(&mut regs, PcieSpeed::Gen4),
            Err(NvStatus(0x1f))
        );
        bif.set_target_speed(&mut regs, PcieSpeed::Gen1).unwrap();
        assert_eq!(regs.lcs2 & 0xf, 1);
        assert_ne!(regs.lcs & LINK_CTRL_RETRAIN_BIT, 0);

        bif.aspm_l1_war_3729821 = true;
        let eff = bif.configure_aspm(&mut regs, AspmMode::L0sL1).unwrap();
        assert_eq!(eff, AspmMode::L0s); // L1 masked by WAR 3729821
    }

    #[test]
    fn force_link_speed_upgrades_gen1_to_gen2_and_rolls_back_on_timeout() {
        let mut regs = MockBifRegs {
            lcs: (16 << 20) | (1 << 16), // Gen1 x16
            lcs2: 1,
        };
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        let (before, _after) = bif
            .force_link_speed_with_retrain(&mut regs, PcieSpeed::Gen2, PcieSpeed::Gen2, |_| {})
            .unwrap();
        assert_eq!(before, PcieSpeed::Gen1);
        assert_eq!(regs.lcs2 & 0xf, 2);

        // Stuck LINK_STATUS_TRAINING_BIT must time out and roll back lcs2.
        let mut stuck = MockBifRegs {
            lcs: LINK_STATUS_TRAINING_BIT | (1 << 16),
            lcs2: 1,
        };
        assert_eq!(
            bif.force_link_speed_with_retrain(&mut stuck, PcieSpeed::Gen3, PcieSpeed::Gen3, |_| {}),
            Err(PEX_LINK_TRAIN_TIMEOUT)
        );
        assert_eq!(stuck.lcs2 & 0xf, 1);
    }

    #[test]
    fn upstream_cap_clamps_target_and_per_bdf_map_overrides_global() {
        // Upstream root port advertising Gen2 clamps a Gen4 request safely to Gen2 (#168).
        let upstream = resolve_upstream_max_speed(2, PcieSpeed::Gen4);
        assert_eq!(upstream, PcieSpeed::Gen2);
        assert_eq!(
            resolve_upstream_max_speed(0, PcieSpeed::Gen3),
            PcieSpeed::Gen3
        );
        assert_eq!(
            resolve_upstream_max_speed(99, PcieSpeed::Gen3),
            PcieSpeed::Gen3
        );

        let mut regs = MockBifRegs {
            lcs: (4 << 20) | (1 << 16), // Gen1 x4 mining card
            lcs2: 1,
        };
        let bif = PcieBifState::new(PcieSpeed::Gen4);
        let (before, _) = bif
            .force_link_speed_with_retrain(&mut regs, PcieSpeed::Gen4, upstream, |_| {})
            .unwrap();
        assert_eq!(before, PcieSpeed::Gen1);
        assert_eq!(regs.lcs2 & 0xf, 2);

        // Per-BDF force_pcie_gen_map overrides global setting, including explicit '=0' opt-out.
        let map = b"0000:01:00.0=2, 02:00.0=0, 0001:81:00.0=3";
        assert_eq!(effective_pcie_gen_for_bdf(3, map, 0, 0x01, 0, 0), 2);
        assert_eq!(effective_pcie_gen_for_bdf(3, map, 0, 0x02, 0, 0), 0);
        assert_eq!(effective_pcie_gen_for_bdf(0, map, 1, 0x81, 0, 0), 3);
        assert_eq!(effective_pcie_gen_for_bdf(2, map, 0, 0x03, 0, 0), 2);
    }

    #[test]
    fn override_rejects_u32_overflow_and_restores_upstream_tls_on_retrain_timeout() {
        // Out-of-range u32 (258 -> 2 if truncated to u8) must be rejected without touching regs.
        let mut regs = MockBifRegs {
            lcs: (16 << 20) | (1 << 16),
            lcs2: 1,
        };
        let mut upstream_tls = 1u32;
        let mut writes = 0u32;
        let init_tls = upstream_tls;
        let res = apply_pcie_gen_override_with_upstream(
            258,
            PcieSpeed::Gen3,
            3,
            || init_tls,
            |v| {
                upstream_tls = v;
                writes += 1;
                0
            },
            false,
            &mut regs,
            |_| {},
        );
        assert_eq!(res, Ok(None));
        assert_eq!(writes, 0);
        assert_eq!(upstream_tls, 1);
        assert_eq!(regs.lcs2, 1);

        // Link already running faster than effective target (e.g. Gen5 with Gen4 device_max)
        // must not lower the upstream bridge target speed.
        let mut gen5_regs = MockBifRegs {
            lcs: (16 << 20) | (5 << 16), // Gen5 x16
            lcs2: 5,
        };
        let mut gen5_upstream_tls = 5u32;
        let mut gen5_writes = 0u32;
        let gen5_res = apply_pcie_gen_override_with_upstream(
            5,
            PcieSpeed::Gen4,
            5,
            || 5,
            |v| {
                gen5_upstream_tls = v;
                gen5_writes += 1;
                0
            },
            false,
            &mut gen5_regs,
            |_| {},
        );
        assert_eq!(
            gen5_res,
            Ok(Some((PcieSpeed::Gen5, PcieSpeed::Gen4, PcieSpeed::Gen5)))
        );
        assert_eq!(gen5_writes, 0);
        assert_eq!(gen5_upstream_tls, 5);
        assert_eq!(gen5_regs.lcs2, 5);

        // Timed-out retrain must roll back both GPU lcs2 and upstream bridge TLS to Gen1.
        let mut stuck = MockBifRegs {
            lcs: LINK_STATUS_TRAINING_BIT | (1 << 16),
            lcs2: 1,
        };
        let mut bridge_tls = 1u32;
        let init_bridge = bridge_tls;
        let res = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || init_bridge,
            |v| {
                bridge_tls = v;
                0
            },
            false,
            &mut stuck,
            |_| {},
        );
        assert_eq!(res, Ok(None));
        assert_eq!(stuck.lcs2 & 0xf, 1);
        assert_eq!(bridge_tls, 1);

        // Successful retrain retains the new upstream bridge TLS.
        let mut ok_regs = MockBifRegs {
            lcs: (16 << 20) | (1 << 16),
            lcs2: 1,
        };
        let mut ok_bridge_tls = 1u32;
        let init_ok_bridge = ok_bridge_tls;
        let res = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || init_ok_bridge,
            |v| {
                ok_bridge_tls = v;
                0
            },
            false,
            &mut ok_regs,
            |_| {},
        );
        assert!(matches!(res, Ok(Some(_))));
        assert_eq!(ok_bridge_tls, 3);
        assert_eq!(ok_regs.lcs2 & 0xf, 3);
    }

    #[test]
    fn override_clears_a_pending_hold_before_reporting_matching_speed() {
        let mut regs = LinkSpeedHoldRegs {
            lcs: (16 << 20) | (3 << 16),
            lcs2: 3,
            link_control: 0x0064_0003 | 4,
            speed_control_writes: 0,
            fail_control_read: false,
            fail_control_write: false,
            fail_control_write_once: false,
        };
        let res = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || 1,
            |_| 0,
            false,
            &mut regs,
            |_| {},
        );
        assert_eq!(
            res,
            Ok(Some((PcieSpeed::Gen3, PcieSpeed::Gen3, PcieSpeed::Gen3)))
        );
        assert_eq!(regs.link_control, 0x0064_0003);
        assert_eq!(regs.speed_control_writes, 1);

        // A failed cleanup write is retried once and succeeds.
        let mut retried = LinkSpeedHoldRegs {
            lcs: (16 << 20) | (3 << 16),
            lcs2: 3,
            link_control: 0x0064_0003 | 4,
            speed_control_writes: 0,
            fail_control_read: false,
            fail_control_write: false,
            fail_control_write_once: true,
        };
        assert_eq!(
            apply_pcie_gen_override_with_upstream(
                3,
                PcieSpeed::Gen3,
                3,
                || 1,
                |_| 0,
                false,
                &mut retried,
                |_| {},
            ),
            Ok(Some((PcieSpeed::Gen3, PcieSpeed::Gen3, PcieSpeed::Gen3)))
        );
        assert_eq!(retried.link_control, 0x0064_0003);
        assert_eq!(retried.speed_control_writes, 2, "cleanup retried once");

        // Two failed cleanup writes surface instead of reporting success.
        let mut failing = LinkSpeedHoldRegs {
            lcs: (16 << 20) | (3 << 16),
            lcs2: 3,
            link_control: 0x0064_0003 | 4,
            speed_control_writes: 0,
            fail_control_read: false,
            fail_control_write: true,
            fail_control_write_once: false,
        };
        assert_eq!(
            apply_pcie_gen_override_with_upstream(
                3,
                PcieSpeed::Gen3,
                3,
                || 1,
                |_| 0,
                false,
                &mut failing,
                |_| {},
            ),
            Err(PcieOverrideError::LinkSpeedControl(NvStatus(0x20)))
        );
        assert_eq!(failing.link_control & 4, 4, "hold bit remains pending");
        assert_eq!(failing.speed_control_writes, 2);

        // An unreadable hold register does not establish a pending hold and
        // must not fail an override already at or above its target.
        let mut unreadable = LinkSpeedHoldRegs {
            lcs: (16 << 20) | (3 << 16),
            lcs2: 3,
            link_control: 0x0064_0003 | 4,
            speed_control_writes: 0,
            fail_control_read: true,
            fail_control_write: false,
            fail_control_write_once: false,
        };
        assert_eq!(
            apply_pcie_gen_override_with_upstream(
                3,
                PcieSpeed::Gen3,
                3,
                || 1,
                |_| 0,
                false,
                &mut unreadable,
                |_| {},
            ),
            Ok(Some((PcieSpeed::Gen3, PcieSpeed::Gen3, PcieSpeed::Gen3)))
        );
        assert_eq!(unreadable.speed_control_writes, 0);
    }

    #[test]
    fn override_clears_a_pending_hold_before_a_mirror_success_return() {
        for pex_fallback in [false, true] {
            let mut regs = LinkSpeedHoldRegs {
                lcs: (16 << 20) | (1 << 16),
                lcs2: 1,
                link_control: 0x0064_0003 | 4,
                speed_control_writes: 0,
                fail_control_read: false,
                fail_control_write: false,
                fail_control_write_once: false,
            };
            assert_eq!(
                apply_pcie_gen_override_with_upstream(
                    3,
                    PcieSpeed::Gen3,
                    3,
                    || 1,
                    |_| 0,
                    pex_fallback,
                    &mut regs,
                    |_| {},
                ),
                Ok(Some((PcieSpeed::Gen1, PcieSpeed::Gen3, PcieSpeed::Gen3)))
            );
            assert_eq!(regs.link_control, 0x0064_0003);
            assert_eq!(regs.speed_control_writes, 1);
        }

        // A failed cleanup write is retried once and succeeds before the retrain.
        let mut retried = LinkSpeedHoldRegs {
            lcs: (16 << 20) | (1 << 16),
            lcs2: 1,
            link_control: 0x0064_0003 | 4,
            speed_control_writes: 0,
            fail_control_read: false,
            fail_control_write: false,
            fail_control_write_once: true,
        };
        assert_eq!(
            apply_pcie_gen_override_with_upstream(
                3,
                PcieSpeed::Gen3,
                3,
                || 1,
                |_| 0,
                true,
                &mut retried,
                |_| {},
            ),
            Ok(Some((PcieSpeed::Gen1, PcieSpeed::Gen3, PcieSpeed::Gen3)))
        );
        assert_eq!(retried.link_control, 0x0064_0003);
        assert_eq!(retried.speed_control_writes, 2);

        // A persistently failing cleanup restores the targets and propagates the hold error.
        let mut failing = LinkSpeedHoldRegs {
            lcs: (16 << 20) | (1 << 16),
            lcs2: 1,
            link_control: 0x0064_0003 | 4,
            speed_control_writes: 0,
            fail_control_read: false,
            fail_control_write: true,
            fail_control_write_once: false,
        };
        assert_eq!(
            apply_pcie_gen_override_with_upstream(
                3,
                PcieSpeed::Gen3,
                3,
                || 1,
                |_| 0,
                true,
                &mut failing,
                |_| {},
            ),
            Err(PcieOverrideError::LinkSpeedControl(NvStatus(0x20)))
        );
        assert_eq!(failing.link_control & 4, 4, "hold bit remains pending");
        assert_eq!(
            failing.lcs2 & 0xf,
            1,
            "late cleanup failure rolls the endpoint target back"
        );
        assert_eq!(
            (failing.lcs >> 16) & 0xf,
            1,
            "late cleanup failure retrains the link back to baseline"
        );
        assert_eq!(
            failing.speed_control_writes, 4,
            "cleanup and its rollback retry"
        )
    }

    #[test]
    fn rollback_after_hold_clear_failure_reports_unreadable_known_hold() {
        struct KnownHoldReadFail {
            lcs: u32,
            lcs2: u32,
            link_control: u32,
            control_reads: u32,
            control_writes: u32,
        }
        impl RegisterIo for KnownHoldReadFail {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS => Ok(self.lcs),
                    NV_XVE_LINK_CONTROL_STATUS_2 => Ok(self.lcs2),
                    NV_XVE_LINK_SPEED_CONTROL => {
                        self.control_reads += 1;
                        if self.control_reads >= 2 {
                            return Err(NvStatus(0x21));
                        }
                        Ok(self.link_control)
                    }
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS => {
                        if value & LINK_CTRL_RETRAIN_BIT != 0 {
                            self.lcs = (self.lcs & !(0xf << 16)) | ((self.lcs2 & 0xf) << 16);
                        } else {
                            self.lcs = value;
                        }
                    }
                    NV_XVE_LINK_CONTROL_STATUS_2 => self.lcs2 = value,
                    NV_XVE_LINK_SPEED_CONTROL => {
                        self.control_writes += 1;
                        return Err(NvStatus(0x20));
                    }
                    _ => {}
                }
                Ok(())
            }
        }
        let mut regs = KnownHoldReadFail {
            lcs: (16 << 20) | (1 << 16),
            lcs2: 1,
            link_control: 0x0064_0003 | 4,
            control_reads: 0,
            control_writes: 0,
        };
        let res = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || 1,
            |_| 0,
            true,
            &mut regs,
            |_| {},
        );
        assert_eq!(
            res,
            Err(PcieOverrideError::LinkSpeedControl(NvStatus(0x21))),
            "an unreadable known pending hold must not become a clean rollback"
        );
        assert_eq!(
            regs.control_reads, 2,
            "late cleanup and rollback hold reads"
        );
        assert_eq!(regs.control_writes, 2, "failed cleanup writes were retried");
        assert_eq!(regs.lcs2 & 0xf, 1, "rollback restored the endpoint target");
    }

    #[test]
    fn pex_fallback_failure_restores_upstream_target_and_hold_word() {
        // Retrain leaves the link at Gen1 (after the target was set); the PEX
        // fallback fails before training. The original upstream target and the
        // endpoint control word must both be restored.
        let mut regs = FailingSpeedControl {
            inner: MockPexRegs::new((16 << 20) | (1 << 16), 0x0064_0003),
            fail_writes: &[],
            speed_writes: 0,
            fail_pex_read: true,
            allowed_pex_reads: 1,
        };
        let mut bridge_tls = 1u32;
        let res = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || 1,
            |v| {
                bridge_tls = v;
                0
            },
            true,
            &mut regs,
            |_| {},
        );
        assert_eq!(
            res,
            Err(PcieOverrideError::PexTrainingUnconfirmed(
                PEX_LINK_TRAIN_TIMEOUT
            )),
            "an unreadable PEX command register cannot confirm a clean rollback"
        );
        assert_eq!(bridge_tls, 1, "PEX failure restores the upstream target");
        assert_eq!(regs.inner.link_control, 0x0064_0003, "hold word restored");
    }

    #[test]
    fn pex_fallback_retries_a_failed_hold_restore_and_restores_upstream_target() {
        // The PEX operation and its control-word restore both fail once. The
        // combined helper restores the upstream target and retries clearing the
        // still-pending hold bit before returning failure.
        let mut regs = FailingSpeedControl {
            inner: MockPexRegs::new((16 << 20) | (1 << 16), 0x0064_0003),
            fail_writes: &[2],
            speed_writes: 0,
            fail_pex_read: true,
            allowed_pex_reads: 1,
        };
        let mut bridge_tls = 1u32;
        let res = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || 1,
            |v| {
                bridge_tls = v;
                0
            },
            true,
            &mut regs,
            |_| {},
        );
        assert_eq!(
            res,
            Err(PcieOverrideError::PexTrainingUnconfirmed(
                PEX_LINK_TRAIN_TIMEOUT
            ))
        );
        assert_eq!(bridge_tls, 1, "PEX failure restores the upstream target");
        assert_eq!(
            regs.inner.link_control, 0x0064_0003,
            "pending hold bit cleared by the retry"
        );
    }

    #[test]
    fn pex_fallback_surfaces_a_failed_hold_restore_after_retry() {
        // The link operation fails and both control-word restores (the initial
        // restore and its retry) fail. The retry error must surface instead of
        // returning a silent no-op.
        let mut regs = FailingSpeedControl {
            inner: MockPexRegs::new((16 << 20) | (1 << 16), 0x0064_0003),
            fail_writes: &[2, 3],
            speed_writes: 0,
            fail_pex_read: true,
            allowed_pex_reads: 1,
        };
        let mut bridge_tls = 1u32;
        let res = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || 1,
            |v| {
                bridge_tls = v;
                0
            },
            true,
            &mut regs,
            |_| {},
        );
        assert_eq!(
            res,
            Err(PcieOverrideError::LinkSpeedControl(NvStatus(0x20)))
        );
        assert_eq!(bridge_tls, 1, "upstream target still restored");
        assert_eq!(regs.inner.link_control & 4, 4, "hold bit remains pending");
    }

    #[test]
    fn retrain_failure_retries_the_upstream_restore_once() {
        let mut stuck = MockBifRegs {
            lcs: LINK_STATUS_TRAINING_BIT | (1 << 16),
            lcs2: 1,
        };
        let mut bridge_tls = 1u32;
        let mut restore_attempts = 0u32;
        let res = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || 1,
            |v| {
                if v == 1 {
                    restore_attempts += 1;
                    if restore_attempts == 1 {
                        return -22;
                    }
                }
                bridge_tls = v;
                0
            },
            false,
            &mut stuck,
            |_| {},
        );
        assert_eq!(res, Ok(None));
        assert_eq!(restore_attempts, 2, "failed restore is retried once");
        assert_eq!(bridge_tls, 1);
        assert_eq!(stuck.lcs2 & 0xf, 1);
    }

    #[test]
    fn retrain_failure_clears_a_pending_link_speed_hold_before_clean_rollback() {
        let mut regs = FailingSpeedControl {
            inner: MockPexRegs::new((16 << 20) | (1 << 16), 0x0064_0003 | 4),
            fail_writes: &[],
            speed_writes: 0,
            fail_pex_read: false,
            allowed_pex_reads: 0,
        };
        regs.inner.lcs2 = 0xbadf_1100;
        let mut bridge_tls = 1u32;
        let res = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || 1,
            |v| {
                bridge_tls = v;
                0
            },
            false,
            &mut regs,
            |_| {},
        );
        assert_eq!(res, Ok(None));
        assert_eq!(bridge_tls, 1);
        assert_eq!(
            regs.inner.link_control, 0x0064_0003,
            "a readable pending hold is cleared before reporting clean rollback"
        );
        assert_eq!(regs.speed_writes, 1);

        // A failed hold clear is propagated instead of reporting a clean rollback.
        let mut regs = FailingSpeedControl {
            inner: MockPexRegs::new((16 << 20) | (1 << 16), 0x0064_0003 | 4),
            fail_writes: &[1, 2],
            speed_writes: 0,
            fail_pex_read: false,
            allowed_pex_reads: 0,
        };
        regs.inner.lcs2 = 0xbadf_1100;
        let mut bridge_tls = 1u32;
        let res = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || 1,
            |v| {
                bridge_tls = v;
                0
            },
            false,
            &mut regs,
            |_| {},
        );
        assert_eq!(
            res,
            Err(PcieOverrideError::LinkSpeedControl(NvStatus(0x20)))
        );
        assert_eq!(bridge_tls, 1);
        assert_eq!(regs.inner.link_control & 4, 4, "hold bit remains pending");
    }

    #[test]
    fn retrain_failure_surfaces_an_upstream_restore_error_after_retry() {
        let mut stuck = MockBifRegs {
            lcs: LINK_STATUS_TRAINING_BIT | (1 << 16),
            lcs2: 1,
        };
        let mut bridge_tls = 1u32;
        let mut restore_attempts = 0u32;
        let res = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || 1,
            |v| {
                if v == 1 {
                    restore_attempts += 1;
                    return -22;
                }
                bridge_tls = v;
                0
            },
            false,
            &mut stuck,
            |_| {},
        );
        assert_eq!(res, Err(PcieOverrideError::UpstreamTarget(-22)));
        assert_eq!(restore_attempts, 2, "restore is retried once");
        assert_eq!(bridge_tls, 3, "bridge keeps the raised target");
    }

    #[test]
    fn pex_fallback_surfaces_an_upstream_restore_error_after_retry() {
        let mut regs = FailingSpeedControl {
            inner: MockPexRegs::new((16 << 20) | (1 << 16), 0x0064_0003),
            fail_writes: &[],
            speed_writes: 0,
            fail_pex_read: true,
            allowed_pex_reads: 1,
        };
        let mut bridge_tls = 1u32;
        let mut restore_attempts = 0u32;
        let res = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || 1,
            |v| {
                if v == 1 {
                    restore_attempts += 1;
                    return -22;
                }
                bridge_tls = v;
                0
            },
            true,
            &mut regs,
            |_| {},
        );
        assert_eq!(res, Err(PcieOverrideError::UpstreamTarget(-22)));
        assert_eq!(restore_attempts, 2, "restore is retried once");
        assert_eq!(bridge_tls, 3, "bridge keeps the raised target");
        assert_eq!(regs.inner.link_control, 0x0064_0003, "hold restored");
    }

    struct LateLinkStatusRegs {
        lcs: u32,
        lcs2: u32,
        link_control: u32,
        pex: u32,
        lcs_reads: u32,
        pex_reads: u32,
        retrain_writes: u32,
        lcs2_writes: u32,
        fail_lcs2_restore: bool,
        late_lcs_fault_armed: bool,
        late_lcs_fault_seen: bool,
        late_lcs_fault_after_pex_read: u32,
        late_lcs_fault_at_lcs_read: u32,
    }

    impl LateLinkStatusRegs {
        fn new() -> Self {
            Self {
                lcs: (16 << 20) | (1 << 16),
                lcs2: 1,
                link_control: 0x0064_0003,
                pex: 0,
                lcs_reads: 0,
                pex_reads: 0,
                retrain_writes: 0,
                lcs2_writes: 0,
                fail_lcs2_restore: false,
                late_lcs_fault_armed: false,
                late_lcs_fault_seen: false,
                late_lcs_fault_after_pex_read: 0,
                late_lcs_fault_at_lcs_read: 0,
            }
        }

        fn assert_late_fault_phase(&self) {
            assert!(self.late_lcs_fault_seen, "late link-status fault fired");
            assert_eq!(
                self.late_lcs_fault_after_pex_read, 2,
                "fault follows the post-retrain PEX idle check"
            );
            assert_eq!(
                self.late_lcs_fault_at_lcs_read, 7,
                "fault targets the post-retrain link-status read"
            );
        }
    }

    impl RegisterIo for LateLinkStatusRegs {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            match offset {
                NV_XVE_LINK_CONTROL_STATUS => {
                    self.lcs_reads += 1;
                    if self.late_lcs_fault_armed {
                        self.late_lcs_fault_armed = false;
                        self.late_lcs_fault_seen = true;
                        self.late_lcs_fault_at_lcs_read = self.lcs_reads;
                        return Err(NvStatus(0x20));
                    }
                    Ok(self.lcs)
                }
                NV_XVE_LINK_CONTROL_STATUS_2 => Ok(self.lcs2),
                NV_XVE_LINK_SPEED_CONTROL => Ok(self.link_control),
                NV_XVE_PEX_LINK_CONTROL => {
                    self.pex_reads += 1;
                    // Arm the late fault on the post-retrain PEX idle check,
                    // after the mirror retrain wrote LCS2 and strobed LCS.
                    if !self.late_lcs_fault_seen
                        && !self.late_lcs_fault_armed
                        && self.lcs2_writes >= 1
                        && self.retrain_writes >= 1
                    {
                        self.late_lcs_fault_armed = true;
                        self.late_lcs_fault_after_pex_read = self.pex_reads;
                    }
                    Ok(self.pex)
                }
                _ => Ok(0),
            }
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            match offset {
                NV_XVE_LINK_CONTROL_STATUS => {
                    if value & LINK_CTRL_RETRAIN_BIT != 0 {
                        self.retrain_writes += 1;
                        self.lcs = (self.lcs & !(0xf << 16)) | ((self.lcs2 & 0xf) << 16);
                    } else {
                        self.lcs = value;
                    }
                }
                NV_XVE_LINK_CONTROL_STATUS_2 => {
                    self.lcs2_writes += 1;
                    if self.fail_lcs2_restore && self.lcs2_writes >= 2 {
                        return Err(NvStatus(0x1f));
                    }
                    self.lcs2 = value;
                }
                NV_XVE_LINK_SPEED_CONTROL => self.link_control = value,
                NV_XVE_PEX_LINK_CONTROL => self.pex = value,
                _ => {}
            }
            Ok(())
        }
    }

    struct DegradedEntryRegs {
        lcs: u32,
        lcs2: u32,
        link_control: u32,
        pex: u32,
        pex_reads: u32,
    }

    impl DegradedEntryRegs {
        fn new() -> Self {
            Self {
                lcs: (16 << 20) | (1 << 16),
                lcs2: 3,
                link_control: 0x0064_0003,
                pex: 0,
                pex_reads: 0,
            }
        }
    }

    impl RegisterIo for DegradedEntryRegs {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            Ok(match offset {
                NV_XVE_LINK_CONTROL_STATUS => self.lcs,
                NV_XVE_LINK_CONTROL_STATUS_2 => self.lcs2,
                NV_XVE_LINK_SPEED_CONTROL => self.link_control,
                NV_XVE_PEX_LINK_CONTROL => {
                    self.pex_reads += 1;
                    if self.pex_reads == 2 {
                        self.pex | 1
                    } else {
                        self.pex
                    }
                }
                _ => 0,
            })
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            match offset {
                NV_XVE_LINK_CONTROL_STATUS => {
                    if value & LINK_CTRL_RETRAIN_BIT != 0 {
                        self.lcs = (self.lcs & !(0xf << 16)) | ((self.lcs2 & 0xf) << 16);
                    } else {
                        self.lcs = value;
                    }
                }
                NV_XVE_LINK_CONTROL_STATUS_2 => self.lcs2 = value,
                NV_XVE_LINK_SPEED_CONTROL => self.link_control = value,
                NV_XVE_PEX_LINK_CONTROL => self.pex = value,
                _ => {}
            }
            Ok(())
        }
    }

    #[test]
    fn late_pex_idle_failure_rolls_back_targets_and_retrain_to_baseline() {
        struct LateBusyPexOnce {
            lcs: u32,
            lcs2: u32,
            link_control: u32,
            pex: u32,
            pex_reads: u32,
            fail_lcs2_restore: bool,
            lcs2_writes: u32,
        }
        impl RegisterIo for LateBusyPexOnce {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                Ok(match offset {
                    NV_XVE_LINK_CONTROL_STATUS => self.lcs,
                    NV_XVE_LINK_CONTROL_STATUS_2 => self.lcs2,
                    NV_XVE_LINK_SPEED_CONTROL => self.link_control,
                    NV_XVE_PEX_LINK_CONTROL => {
                        self.pex_reads += 1;
                        if self.pex_reads == 2 {
                            self.pex | 1
                        } else {
                            self.pex
                        }
                    }
                    _ => 0,
                })
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS => {
                        if value & LINK_CTRL_RETRAIN_BIT != 0 {
                            self.lcs = (self.lcs & !(0xf << 16)) | ((self.lcs2 & 0xf) << 16);
                        } else {
                            self.lcs = value;
                        }
                    }
                    NV_XVE_LINK_CONTROL_STATUS_2 => {
                        self.lcs2_writes += 1;
                        if self.fail_lcs2_restore && self.lcs2_writes >= 2 {
                            return Err(NvStatus(0x1f));
                        }
                        self.lcs2 = value;
                    }
                    NV_XVE_LINK_SPEED_CONTROL => self.link_control = value,
                    NV_XVE_PEX_LINK_CONTROL => self.pex = value,
                    _ => {}
                }
                Ok(())
            }
        }
        let mut regs = LateBusyPexOnce {
            lcs: (16 << 20) | (1 << 16),
            lcs2: 1,
            link_control: 0x0064_0003,
            pex: 0,
            pex_reads: 0,
            fail_lcs2_restore: false,
            lcs2_writes: 0,
        };
        let mut bridge_tls = 1u32;
        let res = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || 1,
            |v| {
                bridge_tls = v;
                0
            },
            true,
            &mut regs,
            |_| {},
        );
        assert_eq!(res, Ok(None));
        assert_eq!(bridge_tls, 1, "late failure restores the bridge target");
        assert_eq!(
            regs.lcs2 & 0xf,
            1,
            "late failure restores the endpoint target"
        );
        assert_eq!((regs.lcs >> 16) & 0xf, 1, "late failure retrains the link");
        assert_eq!(
            regs.pex_reads, 3,
            "initial, late idle, and rollback PEX checks ran"
        );

        let mut fail_restore = LateBusyPexOnce {
            lcs: (16 << 20) | (1 << 16),
            lcs2: 1,
            link_control: 0x0064_0003,
            pex: 0,
            pex_reads: 0,
            fail_lcs2_restore: true,
            lcs2_writes: 0,
        };
        let mut fail_bridge = 1u32;
        let res = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || 1,
            |v| {
                fail_bridge = v;
                0
            },
            true,
            &mut fail_restore,
            |_| {},
        );
        assert_eq!(
            res,
            Err(PcieOverrideError::EndpointTarget {
                retrain: PEX_LINK_TRAIN_TIMEOUT,
                rollback: NvStatus(0x1f),
            })
        );
        assert_eq!(fail_bridge, 1, "bridge target still restored");
        assert_eq!(fail_restore.lcs2 & 0xf, 3, "raised endpoint target remains");
    }

    #[test]
    fn pex_shortfall_reports_observed_speed_without_rollback() {
        let mut regs = MockPexRegs::new((16 << 20) | (1 << 16), 0x0064_0003);
        regs.lcs2 = 1;
        regs.train_speed = false;
        let mut bridge_tls = 1u32;
        let res = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || 1,
            |v| {
                bridge_tls = v;
                0
            },
            true,
            &mut regs,
            |_| {},
        );
        assert_eq!(
            res,
            Ok(Some((PcieSpeed::Gen1, PcieSpeed::Gen3, PcieSpeed::Gen1))),
            "a PEX shortfall keeps the observed lower speed in the success tuple"
        );
        assert_eq!(
            bridge_tls, 3,
            "shortfall does not roll the bridge target back"
        );
        assert_eq!(
            regs.lcs2 & 0xf,
            3,
            "shortfall does not restore the endpoint target"
        );
        assert_eq!(regs.lcs2_writes, 1, "only the mirror retrain writes LCS2");
        assert_eq!(
            regs.link_control, 0x0064_0003,
            "the PEX helper still restores the hold word"
        );
    }

    #[test]
    fn late_link_status_read_failure_rolls_back_to_baseline() {
        let mut regs = LateLinkStatusRegs::new();
        let mut bridge_tls = 1u32;
        let res = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || 1,
            |v| {
                bridge_tls = v;
                0
            },
            true,
            &mut regs,
            |_| {},
        );
        assert_eq!(res, Ok(None));
        assert_eq!(bridge_tls, 1, "rollback restores the bridge target");
        assert_eq!(regs.lcs2 & 0xf, 1, "rollback restores the endpoint target");
        assert_eq!((regs.lcs >> 16) & 0xf, 1, "rollback retrains to baseline");
        assert_eq!(regs.lcs2_writes, 2, "mirror and rollback target writes");
        regs.assert_late_fault_phase();
    }

    #[test]
    fn rollback_reports_rollback_status_and_still_restores_after_upstream_failure() {
        // Endpoint restore failure: the API exposes the rollback status, not the
        // original late read failure.
        let mut regs = LateLinkStatusRegs::new();
        regs.fail_lcs2_restore = true;
        let mut bridge_tls = 1u32;
        let res = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || 1,
            |v| {
                bridge_tls = v;
                0
            },
            true,
            &mut regs,
            |_| {},
        );
        assert_eq!(
            res,
            Err(PcieOverrideError::EndpointTarget {
                retrain: NvStatus(0x20),
                rollback: NvStatus(0x1f),
            })
        );
        assert_eq!(
            override_error_status(&res.unwrap_err()),
            NvStatus(0x1f),
            "callers see the rollback failure, not the original late status"
        );
        assert_eq!(bridge_tls, 1, "bridge target still restored");
        assert_eq!(
            regs.lcs2_writes, 2,
            "the failed rollback write was attempted"
        );
        regs.assert_late_fault_phase();

        // Upstream restore failure with simultaneous endpoint restore failure:
        // upstream priority wins, but the endpoint restore was still attempted.
        let mut both = LateLinkStatusRegs::new();
        both.fail_lcs2_restore = true;
        let mut upstream_reads = 0u32;
        let res = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || {
                upstream_reads += 1;
                if upstream_reads == 1 {
                    1
                } else {
                    3
                }
            },
            |_v| 0,
            true,
            &mut both,
            |_| {},
        );
        assert_eq!(res, Err(PcieOverrideError::UpstreamTarget(-5)));
        assert_eq!(
            both.lcs2_writes, 2,
            "endpoint restore ran despite upstream failure"
        );
        assert_eq!(
            both.lcs2 & 0xf,
            3,
            "failed endpoint restore leaves its target"
        );
        both.assert_late_fault_phase();
    }

    #[test]
    fn degraded_entry_with_stale_lcs2_target_reports_link_changed_after_rollback() {
        // Entry link is Gen1 while LCS2 already targets Gen3. Rollback restores
        // the saved target and retrains up, so the final baseline check reports
        // LinkChanged instead of silently accepting the different speed.
        let mut regs = DegradedEntryRegs::new();
        let mut bridge_tls = 1u32;
        let res = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || 1,
            |v| {
                bridge_tls = v;
                0
            },
            true,
            &mut regs,
            |_| {},
        );
        assert_eq!(
            res,
            Err(PcieOverrideError::LinkChanged {
                before: PcieSpeed::Gen1,
                observed: PcieSpeed::Gen3,
            })
        );
        assert_eq!(bridge_tls, 1, "bridge target restored");
        assert_eq!(regs.lcs2 & 0xf, 3, "saved LCS2 target restored");
        assert_eq!(
            regs.pex_reads, 3,
            "initial, late idle, and rollback PEX checks ran"
        );
    }

    #[test]
    fn override_error_status_prefers_rollback_status_for_endpoint_target() {
        let err = PcieOverrideError::EndpointTarget {
            retrain: PEX_LINK_TRAIN_TIMEOUT,
            rollback: NvStatus(0x1f),
        };
        assert_eq!(override_error_status(&err), NvStatus(0x1f));
    }

    #[test]
    fn pex_fallback_success_retains_upstream_target() {
        let mut regs = MockPexRegs::new((16 << 20) | (1 << 16), 0x0064_0003);
        let mut bridge_tls = 1u32;
        let res = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || 1,
            |v| {
                bridge_tls = v;
                0
            },
            true,
            &mut regs,
            |_| {},
        );
        assert_eq!(
            res,
            Ok(Some((PcieSpeed::Gen1, PcieSpeed::Gen3, PcieSpeed::Gen3)))
        );
        assert_eq!(bridge_tls, 3);
        assert_eq!(regs.link_control, 0x0064_0003);
    }

    #[test]
    fn tracked_matching_speed_rejects_a_pending_pex_command() {
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        let lcs = (16 << 20) | (3 << 16);
        let mut regs = MockPexRegs::new(lcs, 0x0064_0003);
        regs.pex |= 1;
        assert_eq!(
            bif.transition_link_speed_with_retrain_tracked(
                &mut regs,
                PcieSpeed::Gen3,
                PcieSpeed::Gen3,
                |_| {},
            ),
            Err((PEX_LINK_TRAIN_TIMEOUT, Some(PcieSpeed::Gen3)))
        );
        regs.pex &= !PEX_COMMAND_MASK;
        assert_eq!(
            bif.transition_link_speed_with_retrain_tracked(
                &mut regs,
                PcieSpeed::Gen3,
                PcieSpeed::Gen3,
                |_| {},
            ),
            Ok((PcieSpeed::Gen3, PcieSpeed::Gen3))
        );
    }

    #[test]
    fn retrain_rejects_pri_fault_lcs2_and_strobe_samples() {
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        // A faulted target word must be rejected before writing a derived value.
        let mut regs = MockBifRegs {
            lcs: (16 << 20) | (1 << 16),
            lcs2: 0xbadf_1100,
        };
        assert_eq!(
            bif.transition_link_speed_with_retrain_tracked(
                &mut regs,
                PcieSpeed::Gen3,
                PcieSpeed::Gen3,
                |_| {},
            ),
            Err((crate::gpu::stage::GPU_IS_LOST, Some(PcieSpeed::Gen1)))
        );
        assert_eq!(
            regs.lcs2, 0xbadf_1100,
            "faulted target word was not written"
        );
        assert_eq!(
            regs.lcs,
            (16 << 20) | (1 << 16),
            "no retrain strobe written"
        );

        // The LCS sample used for the initial strobe is validated before the write.
        struct InitialStrobeFault {
            lcs: u32,
            lcs2: u32,
            lcs2_written: bool,
            fault_seen: bool,
            lcs_writes: u32,
        }
        impl RegisterIo for InitialStrobeFault {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS => {
                        if self.lcs2_written && !self.fault_seen {
                            self.fault_seen = true;
                            Ok(0xbadf_1100)
                        } else {
                            Ok(self.lcs)
                        }
                    }
                    NV_XVE_LINK_CONTROL_STATUS_2 => Ok(self.lcs2),
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == NV_XVE_LINK_CONTROL_STATUS {
                    self.lcs_writes += 1;
                    self.lcs = value;
                } else if offset == NV_XVE_LINK_CONTROL_STATUS_2 {
                    self.lcs2_written = true;
                    self.lcs2 = value;
                }
                Ok(())
            }
        }
        let mut regs = InitialStrobeFault {
            lcs: (16 << 20) | (1 << 16),
            lcs2: 3,
            lcs2_written: false,
            fault_seen: false,
            lcs_writes: 0,
        };
        assert_eq!(
            bif.transition_link_speed_with_retrain_tracked(
                &mut regs,
                PcieSpeed::Gen3,
                PcieSpeed::Gen3,
                |_| {},
            ),
            Err((crate::gpu::stage::GPU_IS_LOST, Some(PcieSpeed::Gen1)))
        );
        assert_eq!(regs.lcs_writes, 0, "no strobe derived from a PRI fault");
        assert_eq!(regs.lcs2, 3, "endpoint target restored");
        assert!(regs.fault_seen, "initial-strobe sample was faulted");

        // The LCS sample used for a rollback strobe is validated as well.
        struct RollbackStrobeFault {
            lcs: u32,
            lcs2: u32,
            lcs_writes: u32,
            training_busy_reads: u32,
            retrain_strobed: bool,
            rollback_fault_seen: bool,
        }
        impl RegisterIo for RollbackStrobeFault {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS => {
                        if self.retrain_strobed {
                            if self.training_busy_reads < 200 {
                                self.training_busy_reads += 1;
                                return Ok(self.lcs | LINK_STATUS_TRAINING_BIT);
                            }
                            if !self.rollback_fault_seen {
                                self.rollback_fault_seen = true;
                                return Ok(0xbadf_1100);
                            }
                        }
                        Ok(self.lcs)
                    }
                    NV_XVE_LINK_CONTROL_STATUS_2 => Ok(self.lcs2),
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == NV_XVE_LINK_CONTROL_STATUS {
                    if value & LINK_CTRL_RETRAIN_BIT != 0 {
                        self.lcs_writes += 1;
                        self.retrain_strobed = true;
                    }
                } else if offset == NV_XVE_LINK_CONTROL_STATUS_2 {
                    self.lcs2 = value;
                }
                Ok(())
            }
        }
        let mut regs = RollbackStrobeFault {
            lcs: (16 << 20) | (1 << 16),
            lcs2: 3,
            lcs_writes: 0,
            training_busy_reads: 0,
            retrain_strobed: false,
            rollback_fault_seen: false,
        };
        assert_eq!(
            bif.transition_link_speed_with_retrain_tracked(
                &mut regs,
                PcieSpeed::Gen3,
                PcieSpeed::Gen3,
                |_| {},
            ),
            Err((PEX_LINK_TRAIN_TIMEOUT, Some(PcieSpeed::Gen1)))
        );
        assert_eq!(
            regs.lcs_writes, 1,
            "rollback must not write a strobe derived from a PRI fault"
        );
        assert_eq!(regs.lcs2, 3);
        assert_eq!(
            regs.training_busy_reads, 200,
            "retrain polled through timeout before the rollback probe"
        );
        assert!(
            regs.rollback_fault_seen,
            "rollback-strobe sample was faulted"
        );
    }

    #[test]
    fn tracked_retrain_resamples_after_confirming_pex_idle() {
        struct PendingGen1Completion {
            lcs: u32,
            lcs2: u32,
            pex_reads: u32,
            completed: bool,
        }
        impl RegisterIo for PendingGen1Completion {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS => Ok(self.lcs),
                    NV_XVE_LINK_CONTROL_STATUS_2 => Ok(self.lcs2),
                    NV_XVE_LINK_SPEED_CONTROL => Ok(0),
                    NV_XVE_PEX_LINK_CONTROL => {
                        self.pex_reads += 1;
                        if self.pex_reads == 2 && !self.completed {
                            // A timed-out Gen1 PEX command completes after the mirror
                            // retrain reached Gen3 and lowers the link.
                            self.completed = true;
                            self.lcs = (self.lcs & !(0xf << 16)) | (1 << 16);
                        }
                        Ok(0)
                    }
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS => {
                        if value & LINK_CTRL_RETRAIN_BIT != 0 {
                            let generation = self.lcs2 & 0xf;
                            self.lcs = (self.lcs & !(0xf << 16)) | (generation << 16);
                        } else {
                            self.lcs = value;
                        }
                    }
                    NV_XVE_LINK_CONTROL_STATUS_2 => self.lcs2 = value,
                    _ => {}
                }
                Ok(())
            }
        }
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        let mut regs = PendingGen1Completion {
            lcs: (16 << 20) | (1 << 16),
            lcs2: 1,
            pex_reads: 0,
            completed: false,
        };
        assert_eq!(
            bif.transition_link_speed_with_retrain_tracked(
                &mut regs,
                PcieSpeed::Gen3,
                PcieSpeed::Gen3,
                |_| {},
            ),
            Ok((PcieSpeed::Gen1, PcieSpeed::Gen1)),
            "a pending PEX completion after the mirror retrain must be re-sampled"
        );
        assert!(regs.completed);
        assert_eq!(regs.pex_reads, 2, "pre- and post-retrain idle checks ran");
    }

    #[test]
    fn matching_speed_resamples_after_confirming_pex_idle() {
        struct PendingTargetCompletion {
            lcs: u32,
            lcs2: u32,
            pex_reads: u32,
            completed: bool,
            lcs2_writes: u32,
            retrain_writes: u32,
        }
        impl RegisterIo for PendingTargetCompletion {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS => Ok(self.lcs),
                    NV_XVE_LINK_CONTROL_STATUS_2 => Ok(self.lcs2),
                    NV_XVE_LINK_SPEED_CONTROL => Ok(0),
                    NV_XVE_PEX_LINK_CONTROL => {
                        self.pex_reads += 1;
                        if !self.completed {
                            // A timed-out Gen3 command completes while confirming PEX idle.
                            self.completed = true;
                            self.lcs = (self.lcs & !(0xf << 16)) | (3 << 16);
                        }
                        Ok(0)
                    }
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS_2 => {
                        self.lcs2_writes += 1;
                        self.lcs2 = value;
                    }
                    NV_XVE_LINK_CONTROL_STATUS => {
                        if value & LINK_CTRL_RETRAIN_BIT != 0 {
                            self.retrain_writes += 1;
                            let generation = self.lcs2 & 0xf;
                            self.lcs = (self.lcs & !(0xf << 16)) | (generation << 16);
                        } else {
                            self.lcs = value;
                        }
                    }
                    _ => {}
                }
                Ok(())
            }
        }
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        let mut regs = PendingTargetCompletion {
            lcs: (16 << 20) | (1 << 16),
            lcs2: 1,
            pex_reads: 0,
            completed: false,
            lcs2_writes: 0,
            retrain_writes: 0,
        };
        assert_eq!(
            bif.transition_link_speed_with_retrain_tracked(
                &mut regs,
                PcieSpeed::Gen3,
                PcieSpeed::Gen3,
                |_| {},
            ),
            Ok((PcieSpeed::Gen3, PcieSpeed::Gen3)),
            "a pending PEX completion to the target must be resampled before comparing"
        );
        assert!(regs.completed);
        assert_eq!(regs.pex_reads, 1, "pre-retrain idle confirmation ran");
        assert_eq!(
            regs.lcs2_writes, 0,
            "no target write when pending completion reached target"
        );
        assert_eq!(
            regs.retrain_writes, 0,
            "no retrain strobe on matching speed"
        );
    }

    #[test]
    fn pending_pex_completion_below_target_resamples_before_retraining() {
        struct PendingLowerCompletion {
            lcs: u32,
            lcs2: u32,
            pex_reads: u32,
            completed: bool,
            lcs2_writes: u32,
            retrain_writes: u32,
        }
        impl RegisterIo for PendingLowerCompletion {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS => Ok(self.lcs),
                    NV_XVE_LINK_CONTROL_STATUS_2 => Ok(self.lcs2),
                    NV_XVE_LINK_SPEED_CONTROL => Ok(0),
                    NV_XVE_PEX_LINK_CONTROL => {
                        self.pex_reads += 1;
                        if !self.completed {
                            // A timed-out Gen1 command completes while confirming PEX idle.
                            self.completed = true;
                            self.lcs = (self.lcs & !(0xf << 16)) | (1 << 16);
                        }
                        Ok(0)
                    }
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS_2 => {
                        self.lcs2_writes += 1;
                        self.lcs2 = value;
                    }
                    NV_XVE_LINK_CONTROL_STATUS => {
                        if value & LINK_CTRL_RETRAIN_BIT != 0 {
                            self.retrain_writes += 1;
                            let generation = self.lcs2 & 0xf;
                            self.lcs = (self.lcs & !(0xf << 16)) | (generation << 16);
                        } else {
                            self.lcs = value;
                        }
                    }
                    _ => {}
                }
                Ok(())
            }
        }
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        let mut regs = PendingLowerCompletion {
            lcs: (16 << 20) | (3 << 16),
            lcs2: 3,
            pex_reads: 0,
            completed: false,
            lcs2_writes: 0,
            retrain_writes: 0,
        };
        assert_eq!(
            bif.transition_link_speed_with_retrain_tracked(
                &mut regs,
                PcieSpeed::Gen3,
                PcieSpeed::Gen3,
                |_| {},
            ),
            Ok((PcieSpeed::Gen1, PcieSpeed::Gen3)),
            "the refreshed baseline is retrained when a pending command lowers the link"
        );
        assert!(regs.completed);
        assert_eq!(regs.pex_reads, 2, "pre- and post-retrain idle checks ran");
        assert_eq!(
            regs.lcs2_writes, 1,
            "retrain rewrote the already-raised target"
        );
        assert_eq!(
            regs.retrain_writes, 1,
            "the refreshed baseline was retrained"
        );
    }

    #[test]
    fn transition_checks_training_bit_and_skips_rollback_strobe_on_restore_error() {
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        // 1. Even when speed transiently reports Gen3, active training must fail closed
        //    on timeout and preserve `Some(Gen3)` as the recorded baseline.
        let mut training_stuck = MockBifRegs {
            lcs: LINK_STATUS_TRAINING_BIT | (3 << 16),
            lcs2: 3,
        };
        let res = bif.transition_link_speed_with_retrain_tracked(
            &mut training_stuck,
            PcieSpeed::Gen3,
            PcieSpeed::Gen3,
            |_| {},
        );
        assert_eq!(res, Err((PEX_LINK_TRAIN_TIMEOUT, Some(PcieSpeed::Gen3))));

        // 2. If LCS2 restore write fails during rollback, do NOT issue a second retrain strobe.
        struct RestoreFailRegs {
            lcs: u32,
            lcs2: u32,
            lcs2_writes: u32,
            retrain_strobes: u32,
            post_strobe_lcs_reads: u32,
        }
        impl RegisterIo for RestoreFailRegs {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS => {
                        if self.retrain_strobes > 0 {
                            self.post_strobe_lcs_reads += 1;
                            if self.post_strobe_lcs_reads == 1 {
                                return Err(NvStatus(0x20));
                            }
                        }
                        Ok(self.lcs)
                    }
                    NV_XVE_LINK_CONTROL_STATUS_2 => Ok(self.lcs2),
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS_2 => {
                        self.lcs2_writes += 1;
                        if self.lcs2_writes >= 2 {
                            return Err(NvStatus(0x20));
                        }
                        self.lcs2 = value;
                        Ok(())
                    }
                    NV_XVE_LINK_CONTROL_STATUS => {
                        if (value & LINK_CTRL_RETRAIN_BIT) != 0 {
                            self.retrain_strobes += 1;
                        }
                        Ok(())
                    }
                    _ => Ok(()),
                }
            }
        }
        let mut rf = RestoreFailRegs {
            lcs: 3 << 16,
            lcs2: 3,
            lcs2_writes: 0,
            retrain_strobes: 0,
            post_strobe_lcs_reads: 0,
        };
        let err = bif.transition_link_speed_with_retrain_tracked(
            &mut rf,
            PcieSpeed::Gen1,
            PcieSpeed::Gen3,
            |_| {},
        );
        assert_eq!(err, Err((NvStatus(0x20), Some(PcieSpeed::Gen3))));
        assert_eq!(rf.lcs2_writes, 2);
        assert_eq!(rf.retrain_strobes, 1);
    }

    struct MockPexRegs {
        lcs: u32,
        lcs2: u32,
        link_control: u32,
        pex: u32,
        trigger_writes: u32,
        trigger_value: u32,
        /// PEX reads that report the command register still busy before it goes idle.
        busy_reads: u32,
        /// PEX reads after a trigger that report the command register still busy.
        trigger_busy_reads: u32,
        /// Whether a trigger trains the link to the commanded generation.
        train_speed: bool,
        /// LCS2 writes made and whether the second (rollback) write fails.
        lcs2_writes: u32,
        fail_lcs2_restore: bool,
    }

    impl MockPexRegs {
        fn new(lcs: u32, link_control: u32) -> Self {
            Self {
                lcs,
                lcs2: 0,
                link_control,
                pex: 0x8008_5800,
                trigger_writes: 0,
                trigger_value: 0,
                busy_reads: 0,
                trigger_busy_reads: 0,
                train_speed: true,
                lcs2_writes: 0,
                fail_lcs2_restore: false,
            }
        }
    }

    impl RegisterIo for MockPexRegs {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            match offset {
                NV_XVE_LINK_CONTROL_STATUS => Ok(self.lcs),
                NV_XVE_LINK_CONTROL_STATUS_2 => Ok(self.lcs2),
                NV_XVE_LINK_SPEED_CONTROL => Ok(self.link_control),
                NV_XVE_PEX_LINK_CONTROL => {
                    if self.busy_reads > 0 {
                        self.busy_reads -= 1;
                        Ok(self.pex | 1)
                    } else if self.trigger_busy_reads > 0 && self.trigger_writes > 0 {
                        self.trigger_busy_reads -= 1;
                        Ok(self.pex | 0x10)
                    } else {
                        Ok(self.pex)
                    }
                }
                _ => Ok(0),
            }
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            match offset {
                NV_XVE_LINK_CONTROL_STATUS => self.lcs = value,
                NV_XVE_LINK_CONTROL_STATUS_2 => {
                    self.lcs2_writes += 1;
                    if self.fail_lcs2_restore && self.lcs2_writes >= 2 {
                        return Err(NvStatus(0x1f));
                    }
                    self.lcs2 = value;
                }
                NV_XVE_LINK_SPEED_CONTROL => self.link_control = value,
                NV_XVE_PEX_LINK_CONTROL => {
                    self.pex = value;
                    if value & 15 == 1 {
                        self.trigger_writes += 1;
                        self.trigger_value = value;
                        if self.train_speed {
                            // Model the PHY completing training at the commanded generation.
                            let generation = 3 - ((value >> PEX_SPEED_SHIFT) & 0x3);
                            self.lcs = (self.lcs & !(0xf << 16)) | (generation << 16);
                        }
                        self.pex = value & !PEX_COMMAND_MASK;
                    }
                }
                _ => {}
            }
            Ok(())
        }
    }

    struct FaultPexRegs {
        inner: MockPexRegs,
        fail_at: usize,
        calls: usize,
    }

    impl FaultPexRegs {
        fn check(&mut self) -> Result<(), NvStatus> {
            self.calls += 1;
            if self.calls == self.fail_at {
                Err(NvStatus(0x56))
            } else {
                Ok(())
            }
        }
    }

    impl RegisterIo for FaultPexRegs {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            self.check()?;
            self.inner.read32(offset)
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.check()?;
            self.inner.write32(offset, value)
        }
    }

    #[test]
    fn pex_training_programs_generation_and_width_and_restores_control() {
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        let mut regs = MockPexRegs::new((16 << 20) | (1 << 16), 0x0064_0003);
        assert_eq!(
            bif.force_link_speed_with_pex(&mut regs, PcieSpeed::Gen3, |_| {}),
            Ok(PcieSpeed::Gen3)
        );
        assert_eq!(regs.link_control, 0x0064_0003, "bit 2 restored");
        assert_eq!(regs.trigger_writes, 1);
        assert_eq!(regs.trigger_value, 0x8000_5801);
        assert_eq!((regs.lcs >> 16) & 0xf, 3);

        let mut x8 = MockPexRegs::new((8 << 20) | (1 << 16), 0x0064_0003);
        assert_eq!(
            bif.force_link_speed_with_pex(&mut x8, PcieSpeed::Gen2, |_| {}),
            Ok(PcieSpeed::Gen2)
        );
        // Gen2 sets command bits 19:18 to 1; an x8 link sets the width field bits
        // 22:20 to 4 (0x400000).
        assert_eq!(x8.trigger_value, 0x8044_5801);
    }

    #[test]
    fn pex_training_rejects_gen4_and_gen5_targets() {
        let bif = PcieBifState::new(PcieSpeed::Gen5);
        let mut regs = MockPexRegs::new((16 << 20) | (1 << 16), 0x0064_0003);
        for target in [PcieSpeed::Gen4, PcieSpeed::Gen5] {
            assert_eq!(
                bif.force_link_speed_with_pex(&mut regs, target, |_| {}),
                Err(NvStatus(0x1f))
            );
        }
        assert_eq!(regs.link_control, 0x0064_0003);
        assert_eq!(regs.trigger_writes, 0);
    }

    #[test]
    fn pex_training_restores_link_control_after_register_errors() {
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        // Hold write is operation 2; the restore write is the last operation.
        for fail_at in 3..=9 {
            let mut regs = FaultPexRegs {
                inner: MockPexRegs::new((16 << 20) | (1 << 16), 0x0064_0003),
                fail_at,
                calls: 0,
            };
            assert_eq!(
                bif.force_link_speed_with_pex(&mut regs, PcieSpeed::Gen3, |_| {}),
                Err(NvStatus(0x56)),
                "failure at operation {fail_at}"
            );
            assert_eq!(
                regs.inner.link_control, 0x0064_0003,
                "link-speed control restored after failure at operation {fail_at}"
            );
        }
    }

    struct UnacceptedCommandPexRegs {
        inner: MockPexRegs,
        command_writes: u32,
    }

    impl RegisterIo for UnacceptedCommandPexRegs {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            if offset == NV_XVE_PEX_LINK_CONTROL && self.command_writes > 0 {
                return Ok(self.inner.pex | 1);
            }
            self.inner.read32(offset)
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            if offset == NV_XVE_PEX_LINK_CONTROL {
                self.command_writes += 1;
            }
            self.inner.write32(offset, value)
        }
    }

    #[test]
    fn pex_training_fails_when_the_command_register_never_becomes_idle() {
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        let mut regs = MockPexRegs::new((16 << 20) | (1 << 16), 0x0064_0003);
        regs.busy_reads = 1_000;
        let mut delays = 0u32;
        assert_eq!(
            bif.force_link_speed_with_pex(&mut regs, PcieSpeed::Gen3, |_| delays += 1),
            Err(PEX_LINK_TRAIN_TIMEOUT)
        );
        assert_eq!(delays, 200);
        assert_eq!(regs.trigger_writes, 0, "no trigger without an idle command");
        assert_eq!(regs.link_control, 0x0064_0003);
    }

    #[test]
    fn pex_training_fails_when_the_command_readback_never_matches() {
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        let mut regs = UnacceptedCommandPexRegs {
            inner: MockPexRegs::new((16 << 20) | (1 << 16), 0x0064_0003),
            command_writes: 0,
        };
        let mut delays = 0u32;
        assert_eq!(
            bif.force_link_speed_with_pex(&mut regs, PcieSpeed::Gen3, |_| delays += 1),
            Err(PEX_LINK_TRAIN_TIMEOUT)
        );
        assert_eq!(regs.command_writes, 200);
        assert_eq!(
            regs.inner.trigger_writes, 0,
            "no trigger for an unaccepted command"
        );
        assert_eq!(regs.inner.link_control, 0x0064_0003);
    }

    #[test]
    fn failed_pex_command_that_changed_the_link_fails_the_override() {
        let mut regs = FaultPexRegs {
            inner: MockPexRegs::new((16 << 20) | (1 << 16), 0x0064_0003),
            fail_at: 19,
            calls: 0,
        };
        let mut bridge_tls = 1u32;
        let res = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || 1,
            |v| {
                bridge_tls = v;
                0
            },
            true,
            &mut regs,
            |_| {},
        );
        assert_eq!(
            res,
            Err(PcieOverrideError::LinkChanged {
                before: PcieSpeed::Gen1,
                observed: PcieSpeed::Gen3,
            })
        );
        assert_eq!(bridge_tls, 1, "upstream target restored");
        assert_eq!(regs.inner.link_control, 0x0064_0003, "hold restored");
    }

    #[test]
    fn failed_pex_command_that_kept_the_link_at_baseline_rolls_back_cleanly() {
        let mut regs = FaultPexRegs {
            inner: MockPexRegs::new((16 << 20) | (1 << 16), 0x0064_0003),
            fail_at: 19,
            calls: 0,
        };
        regs.inner.train_speed = false;
        let mut bridge_tls = 1u32;
        let res = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || 1,
            |v| {
                bridge_tls = v;
                0
            },
            true,
            &mut regs,
            |_| {},
        );
        assert_eq!(res, Ok(None));
        assert_eq!(bridge_tls, 1);
        assert_eq!(regs.inner.link_control, 0x0064_0003);
    }

    #[test]
    fn failed_pex_fallback_restores_the_endpoint_target_the_retrain_replaced() {
        let mut regs = FaultPexRegs {
            inner: MockPexRegs::new((16 << 20) | (1 << 16), 0x0064_0003),
            fail_at: 19,
            calls: 0,
        };
        regs.inner.lcs2 = 1;
        regs.inner.train_speed = false;
        let mut bridge_tls = 1u32;
        let res = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || 1,
            |v| {
                bridge_tls = v;
                0
            },
            true,
            &mut regs,
            |_| {},
        );
        assert_eq!(res, Ok(None));
        assert_eq!(bridge_tls, 1);
        assert_eq!(
            regs.inner.lcs2 & 0xf,
            1,
            "the config-mirror target restored on the failed PEX fallback"
        );
    }

    struct StaleEntrySpeedRegs {
        inner: MockPexRegs,
        lcs_reads: u32,
        lcs2_written: bool,
        pex_cmd_written: bool,
        pex_fail: bool,
    }

    impl RegisterIo for StaleEntrySpeedRegs {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            match offset {
                NV_XVE_LINK_CONTROL_STATUS => {
                    self.lcs_reads += 1;
                    // Entry, below-target resample, stale helper entry, post-mirror resample.
                    let speed = if self.lcs_reads == 3 { 3 } else { 1 };
                    Ok((16 << 20) | (speed << 16))
                }
                NV_XVE_PEX_LINK_CONTROL => {
                    if self.pex_fail {
                        return Err(PEX_LINK_TRAIN_TIMEOUT);
                    }
                    self.inner.read32(offset)
                }
                _ => self.inner.read32(offset),
            }
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            if offset == NV_XVE_LINK_CONTROL_STATUS_2 {
                self.lcs2_written = true;
            }
            if offset == NV_XVE_PEX_LINK_CONTROL {
                self.pex_cmd_written = true;
                self.pex_fail = true;
            }
            self.inner.write32(offset, value)
        }
    }

    #[test]
    fn failed_pex_fallback_does_not_write_a_fabricated_endpoint_target() {
        // The outer entry sample reads Gen1 but the helper samples Gen3, so the
        // helper returns without touching the endpoint target. The post-idle
        // resample then reads Gen1 and enters the PEX fallback; a failed fallback
        // must not overwrite NV_XVE_LINK_CONTROL_STATUS_2 with a saved zero.
        let mut regs = StaleEntrySpeedRegs {
            inner: MockPexRegs::new((16 << 20) | (1 << 16), 0x0064_0003),
            lcs_reads: 0,
            lcs2_written: false,
            pex_cmd_written: false,
            pex_fail: false,
        };
        let mut bridge_tls = 1u32;
        let res = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || 1,
            |v| {
                bridge_tls = v;
                0
            },
            true,
            &mut regs,
            |_| {},
        );
        assert_eq!(
            res,
            Err(PcieOverrideError::PexTrainingUnconfirmed(
                PEX_LINK_TRAIN_TIMEOUT
            ))
        );
        assert!(regs.pex_cmd_written, "PEX fallback must be entered");
        assert!(
            !regs.lcs2_written,
            "the unchanged endpoint target is never rewritten"
        );
        assert_eq!(regs.inner.link_control, 0x0064_0003);
        assert_eq!(bridge_tls, 1, "upstream target restored");
    }

    /// Like `StaleEntrySpeedRegs`, but the PEX fallback fails once at its
    /// command readback and the cleanup reads succeed: the unchanged Gen1 link
    /// is compared against the refreshed outer baseline.
    struct StaleEntrySpeedRetryRegs {
        inner: MockPexRegs,
        lcs_reads: u32,
        pex_cmd_written: bool,
        pex_fail: bool,
    }

    impl RegisterIo for StaleEntrySpeedRetryRegs {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            match offset {
                NV_XVE_LINK_CONTROL_STATUS => {
                    self.lcs_reads += 1;
                    // Entry, below-target resample, stale helper entry, post-mirror resample.
                    let speed = if self.lcs_reads == 3 { 3 } else { 1 };
                    Ok((16 << 20) | (speed << 16))
                }
                NV_XVE_PEX_LINK_CONTROL => {
                    if self.pex_fail {
                        self.pex_fail = false;
                        return Err(PEX_LINK_TRAIN_TIMEOUT);
                    }
                    self.inner.read32(offset)
                }
                _ => self.inner.read32(offset),
            }
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            if offset == NV_XVE_PEX_LINK_CONTROL {
                self.pex_cmd_written = true;
                self.pex_fail = true;
            }
            self.inner.write32(offset, value)
        }
    }

    #[test]
    fn failed_pex_fallback_at_outer_baseline_reports_a_clean_rollback() {
        // Same stale-helper-entry scenario as
        // `failed_pex_fallback_does_not_write_a_fabricated_endpoint_target`,
        // but the failed fallback's cleanup reads succeed: the unchanged Gen1
        // link is compared against the outer entry baseline (not the helper's
        // stale Gen3 sample), so the attempt reports a clean rollback instead
        // of a fabricated `LinkChanged` abort.
        let mut regs = StaleEntrySpeedRetryRegs {
            inner: MockPexRegs::new((16 << 20) | (1 << 16), 0x0064_0003),
            lcs_reads: 0,
            pex_cmd_written: false,
            pex_fail: false,
        };
        let mut bridge_tls = 1u32;
        let res = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || 1,
            |v| {
                bridge_tls = v;
                0
            },
            true,
            &mut regs,
            |_| {},
        );
        assert_eq!(res, Ok(None));
        assert!(regs.pex_cmd_written, "PEX fallback must be entered");
        assert_eq!(regs.inner.link_control, 0x0064_0003, "hold restored");
        assert_eq!(bridge_tls, 1, "upstream target restored");
    }

    #[test]
    fn pending_pex_target_during_below_target_idle_check_is_accepted() {
        struct PendingTargetRegs {
            lcs_reads: u32,
            pex_reads: u32,
            lcs2_writes: u32,
            link_control: u32,
        }
        impl RegisterIo for PendingTargetRegs {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS => {
                        self.lcs_reads += 1;
                        let speed = if self.lcs_reads == 1 { 1 } else { 3 };
                        Ok((16 << 20) | (speed << 16))
                    }
                    NV_XVE_LINK_CONTROL_STATUS_2 => Ok(1),
                    NV_XVE_LINK_SPEED_CONTROL => Ok(self.link_control),
                    NV_XVE_PEX_LINK_CONTROL => {
                        self.pex_reads += 1;
                        Ok(0)
                    }
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS_2 => self.lcs2_writes += 1,
                    NV_XVE_LINK_SPEED_CONTROL => self.link_control = value,
                    _ => {}
                }
                Ok(())
            }
        }
        let mut regs = PendingTargetRegs {
            lcs_reads: 0,
            pex_reads: 0,
            lcs2_writes: 0,
            link_control: 0x0064_0003,
        };
        let mut set_calls = 0u32;
        let res = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || 1,
            |_v| {
                set_calls += 1;
                0
            },
            true,
            &mut regs,
            |_| {},
        );
        assert_eq!(
            res,
            Ok(Some((PcieSpeed::Gen1, PcieSpeed::Gen3, PcieSpeed::Gen3))),
            "a pending PEX command that reaches the target during the idle check is accepted"
        );
        assert_eq!(set_calls, 0, "the bridge target is never raised");
        assert_eq!(regs.lcs2_writes, 0, "the endpoint target is never written");
        assert_eq!(regs.pex_reads, 1);
        assert_eq!(regs.lcs_reads, 2, "entry and post-idle resample reads");
    }

    #[test]
    fn baseline_resample_after_idle_confirm_refreshes_rollback_baseline() {
        struct RefreshBaselineRegs {
            lcs_reads: u32,
            pex_fail: bool,
            pex_cmd_written: bool,
            lcs2_writes: u32,
            link_control: u32,
        }
        impl RegisterIo for RefreshBaselineRegs {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS => {
                        self.lcs_reads += 1;
                        let speed = match self.lcs_reads {
                            1 => 1,
                            2 => 2,
                            3 => 3,
                            _ => 2,
                        };
                        Ok((16 << 20) | (speed << 16))
                    }
                    NV_XVE_LINK_CONTROL_STATUS_2 => Ok(1),
                    NV_XVE_LINK_SPEED_CONTROL => Ok(self.link_control),
                    NV_XVE_PEX_LINK_CONTROL => {
                        if self.pex_fail {
                            self.pex_fail = false;
                            return Err(PEX_LINK_TRAIN_TIMEOUT);
                        }
                        Ok(0)
                    }
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS_2 => self.lcs2_writes += 1,
                    NV_XVE_LINK_SPEED_CONTROL => self.link_control = value,
                    NV_XVE_PEX_LINK_CONTROL => {
                        self.pex_cmd_written = true;
                        self.pex_fail = true;
                    }
                    _ => {}
                }
                Ok(())
            }
        }
        let mut regs = RefreshBaselineRegs {
            lcs_reads: 0,
            pex_fail: false,
            pex_cmd_written: false,
            lcs2_writes: 0,
            link_control: 0x0064_0003,
        };
        let mut bridge_tls = 1u32;
        let res = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || 1,
            |v| {
                bridge_tls = v;
                0
            },
            true,
            &mut regs,
            |_| {},
        );
        assert_eq!(
            res,
            Ok(None),
            "rollback compares against the resampled Gen2 baseline, not stale entry Gen1"
        );
        assert!(regs.pex_cmd_written, "PEX fallback must be entered");
        assert_eq!(regs.lcs2_writes, 0);
        assert_eq!(regs.link_control, 0x0064_0003);
        assert_eq!(bridge_tls, 1, "upstream target restored");
    }

    #[test]
    fn transition_with_busy_pex_fails_before_strobing() {
        struct BusyPexTransitionRegs {
            lcs: u32,
            lcs2_writes: u32,
            retrain_writes: u32,
        }
        impl RegisterIo for BusyPexTransitionRegs {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS => Ok(self.lcs),
                    NV_XVE_LINK_CONTROL_STATUS_2 => Ok(1),
                    NV_XVE_LINK_SPEED_CONTROL => Ok(0x0064_0003),
                    NV_XVE_PEX_LINK_CONTROL => Ok(1),
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS_2 => self.lcs2_writes += 1,
                    NV_XVE_LINK_CONTROL_STATUS => {
                        if value & LINK_CTRL_RETRAIN_BIT != 0 {
                            self.retrain_writes += 1;
                        }
                        self.lcs = value;
                    }
                    _ => {}
                }
                Ok(())
            }
        }
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        let mut regs = BusyPexTransitionRegs {
            lcs: (16 << 20) | (1 << 16),
            lcs2_writes: 0,
            retrain_writes: 0,
        };
        assert_eq!(
            bif.transition_link_speed_with_retrain_tracked(
                &mut regs,
                PcieSpeed::Gen3,
                PcieSpeed::Gen3,
                |_| {},
            ),
            Err((PEX_LINK_TRAIN_TIMEOUT, Some(PcieSpeed::Gen1)))
        );
        assert_eq!(
            regs.lcs2_writes, 0,
            "no endpoint target write while PEX is busy"
        );
        assert_eq!(
            regs.retrain_writes, 0,
            "no retrain strobe while PEX is busy"
        );
    }

    #[test]
    fn no_override_request_checks_pending_pex_on_pascal() {
        struct PendingPexRegs {
            pex: u32,
            pex_reads: u32,
            lcs2_writes: u32,
        }
        impl RegisterIo for PendingPexRegs {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS => Ok((16 << 20) | (1 << 16)),
                    NV_XVE_LINK_CONTROL_STATUS_2 => Ok(1),
                    NV_XVE_LINK_SPEED_CONTROL => Ok(0x0064_0003),
                    NV_XVE_PEX_LINK_CONTROL => {
                        self.pex_reads += 1;
                        Ok(self.pex)
                    }
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == NV_XVE_LINK_CONTROL_STATUS_2 {
                    self.lcs2_writes += 1;
                }
                let _ = value;
                Ok(())
            }
        }
        let mut set_calls = 0u32;
        let mut idle = PendingPexRegs {
            pex: 0,
            pex_reads: 0,
            lcs2_writes: 0,
        };
        assert_eq!(
            apply_pcie_gen_override_with_upstream(
                0,
                PcieSpeed::Gen3,
                3,
                || 1,
                |_| {
                    set_calls += 1;
                    0
                },
                true,
                &mut idle,
                |_| {},
            ),
            Ok(None)
        );
        assert_eq!(idle.pex_reads, 1, "Pascal no-op still checks pending PEX");
        assert_eq!(idle.lcs2_writes, 0);
        assert_eq!(set_calls, 0);

        let mut busy = PendingPexRegs {
            pex: 1,
            pex_reads: 0,
            lcs2_writes: 0,
        };
        assert_eq!(
            apply_pcie_gen_override_with_upstream(
                0,
                PcieSpeed::Gen3,
                3,
                || 1,
                |_| {
                    set_calls += 1;
                    0
                },
                true,
                &mut busy,
                |_| {},
            ),
            Err(PcieOverrideError::PexTrainingUnconfirmed(
                PEX_LINK_TRAIN_TIMEOUT
            ))
        );
        assert_eq!(busy.pex_reads, 1);
        assert_eq!(busy.lcs2_writes, 0);
        assert_eq!(set_calls, 0);

        let mut non_pascal = PendingPexRegs {
            pex: 1,
            pex_reads: 0,
            lcs2_writes: 0,
        };
        assert_eq!(
            apply_pcie_gen_override_with_upstream(
                0,
                PcieSpeed::Gen3,
                3,
                || 1,
                |_| {
                    set_calls += 1;
                    0
                },
                false,
                &mut non_pascal,
                |_| {},
            ),
            Ok(None)
        );
        assert_eq!(non_pascal.pex_reads, 0, "non-Pascal no-op reads no PEX");

        let mut clamped = PendingPexRegs {
            pex: 1,
            pex_reads: 0,
            lcs2_writes: 0,
        };
        assert_eq!(
            apply_pcie_gen_override_with_upstream(
                3,
                PcieSpeed::Gen1,
                3,
                || 1,
                |_| {
                    set_calls += 1;
                    0
                },
                true,
                &mut clamped,
                |_| {},
            ),
            Err(PcieOverrideError::PexTrainingUnconfirmed(
                PEX_LINK_TRAIN_TIMEOUT
            ))
        );
        assert_eq!(clamped.pex_reads, 1);
        assert_eq!(clamped.lcs2_writes, 0);
        assert_eq!(set_calls, 0);
    }

    #[test]
    fn pascal_no_op_recovers_or_reports_a_pending_link_speed_hold() {
        struct NoOpHoldRegs {
            pex: u32,
            link_control: u32,
            pex_reads: u32,
            control_reads: u32,
            control_writes: u32,
            lcs2_writes: u32,
            fail_control_write: bool,
            saw_idle_before_clear: bool,
        }
        impl RegisterIo for NoOpHoldRegs {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS => Ok((16 << 20) | (1 << 16)),
                    NV_XVE_LINK_CONTROL_STATUS_2 => Ok(1),
                    NV_XVE_LINK_SPEED_CONTROL => {
                        self.control_reads += 1;
                        Ok(self.link_control)
                    }
                    NV_XVE_PEX_LINK_CONTROL => {
                        self.pex_reads += 1;
                        Ok(self.pex)
                    }
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS_2 => self.lcs2_writes += 1,
                    NV_XVE_LINK_SPEED_CONTROL => {
                        self.control_writes += 1;
                        self.saw_idle_before_clear |= self.pex_reads > 0;
                        if self.fail_control_write {
                            return Err(NvStatus(0x20));
                        }
                        self.link_control = value;
                    }
                    _ => {}
                }
                Ok(())
            }
        }
        let hold_control = 0x0064_0003 | 4;

        let mut disabled = NoOpHoldRegs {
            pex: 0,
            link_control: hold_control,
            pex_reads: 0,
            control_reads: 0,
            control_writes: 0,
            lcs2_writes: 0,
            fail_control_write: false,
            saw_idle_before_clear: false,
        };
        assert_eq!(
            apply_pcie_gen_override_with_upstream(
                0,
                PcieSpeed::Gen3,
                3,
                || 1,
                |_| 0,
                true,
                &mut disabled,
                |_| {},
            ),
            Ok(None)
        );
        assert_eq!(disabled.pex_reads, 1, "no-op confirms previous PEX idle");
        assert_eq!(disabled.control_reads, 1);
        assert_eq!(disabled.control_writes, 1, "pending hold cleared");
        assert!(
            disabled.saw_idle_before_clear,
            "PEX idle must be confirmed before clearing the hold"
        );
        assert_eq!(disabled.link_control, 0x0064_0003);
        assert_eq!(disabled.lcs2_writes, 0);

        let mut busy = NoOpHoldRegs {
            pex: 1,
            link_control: hold_control,
            pex_reads: 0,
            control_reads: 0,
            control_writes: 0,
            lcs2_writes: 0,
            fail_control_write: false,
            saw_idle_before_clear: false,
        };
        assert_eq!(
            apply_pcie_gen_override_with_upstream(
                0,
                PcieSpeed::Gen3,
                3,
                || 1,
                |_| 0,
                true,
                &mut busy,
                |_| {},
            ),
            Err(PcieOverrideError::PexTrainingUnconfirmed(
                PEX_LINK_TRAIN_TIMEOUT
            ))
        );
        assert_eq!(busy.pex_reads, 1);
        assert_eq!(busy.control_reads, 0, "busy PEX fails before touching hold");
        assert_eq!(busy.control_writes, 0);
        assert_eq!(busy.link_control & 4, 4);
        assert_eq!(busy.lcs2_writes, 0);

        let mut clamped = NoOpHoldRegs {
            pex: 0,
            link_control: hold_control,
            pex_reads: 0,
            control_reads: 0,
            control_writes: 0,
            lcs2_writes: 0,
            fail_control_write: false,
            saw_idle_before_clear: false,
        };
        assert_eq!(
            apply_pcie_gen_override_with_upstream(
                3,
                PcieSpeed::Gen1,
                3,
                || 1,
                |_| 0,
                true,
                &mut clamped,
                |_| {},
            ),
            Ok(None)
        );
        assert_eq!(clamped.pex_reads, 1);
        assert_eq!(clamped.control_writes, 1);
        assert_eq!(clamped.link_control, 0x0064_0003);

        let mut failing = NoOpHoldRegs {
            pex: 0,
            link_control: hold_control,
            pex_reads: 0,
            control_reads: 0,
            control_writes: 0,
            lcs2_writes: 0,
            fail_control_write: true,
            saw_idle_before_clear: false,
        };
        assert_eq!(
            apply_pcie_gen_override_with_upstream(
                0,
                PcieSpeed::Gen3,
                3,
                || 1,
                |_| 0,
                true,
                &mut failing,
                |_| {},
            ),
            Err(PcieOverrideError::LinkSpeedControl(NvStatus(0x20)))
        );
        assert_eq!(failing.pex_reads, 1);
        assert_eq!(failing.control_writes, 2, "failed cleanup retried once");
        assert_eq!(failing.link_control & 4, 4, "hold bit remains pending");

        let mut non_pascal = NoOpHoldRegs {
            pex: 1,
            link_control: hold_control,
            pex_reads: 0,
            control_reads: 0,
            control_writes: 0,
            lcs2_writes: 0,
            fail_control_write: false,
            saw_idle_before_clear: false,
        };
        assert_eq!(
            apply_pcie_gen_override_with_upstream(
                0,
                PcieSpeed::Gen3,
                3,
                || 1,
                |_| 0,
                false,
                &mut non_pascal,
                |_| {},
            ),
            Ok(None)
        );
        assert_eq!(non_pascal.pex_reads, 0, "non-Pascal no-op reads no PEX");
        assert_eq!(non_pascal.control_writes, 1);
        assert_eq!(non_pascal.link_control, 0x0064_0003);
    }

    #[test]
    fn pascal_unreadable_entry_status_confirms_pex_and_recovers_pending_hold() {
        struct UnreadableEntryRegs {
            pex: u32,
            link_control: u32,
            pex_reads: u32,
            control_reads: u32,
            control_writes: u32,
            lcs2_writes: u32,
            saw_idle_before_clear: bool,
        }
        impl RegisterIo for UnreadableEntryRegs {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS => Err(NvStatus(0x20)),
                    NV_XVE_LINK_CONTROL_STATUS_2 => Ok(1),
                    NV_XVE_LINK_SPEED_CONTROL => {
                        self.control_reads += 1;
                        Ok(self.link_control)
                    }
                    NV_XVE_PEX_LINK_CONTROL => {
                        self.pex_reads += 1;
                        Ok(self.pex)
                    }
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS_2 => self.lcs2_writes += 1,
                    NV_XVE_LINK_SPEED_CONTROL => {
                        self.control_writes += 1;
                        self.saw_idle_before_clear |= self.pex_reads > 0;
                        self.link_control = value;
                    }
                    _ => {}
                }
                Ok(())
            }
        }
        let hold_control = 0x0064_0003 | 4;

        let mut busy = UnreadableEntryRegs {
            pex: 1,
            link_control: hold_control,
            pex_reads: 0,
            control_reads: 0,
            control_writes: 0,
            lcs2_writes: 0,
            saw_idle_before_clear: false,
        };
        assert_eq!(
            apply_pcie_gen_override_with_upstream(
                3,
                PcieSpeed::Gen3,
                3,
                || 1,
                |_| 0,
                true,
                &mut busy,
                |_| {},
            ),
            Err(PcieOverrideError::PexTrainingUnconfirmed(
                PEX_LINK_TRAIN_TIMEOUT
            ))
        );
        assert_eq!(busy.pex_reads, 1, "unreadable-status path checks PEX idle");
        assert_eq!(busy.control_reads, 0);
        assert_eq!(busy.control_writes, 0);
        assert_eq!(busy.link_control & 4, 4);
        assert_eq!(busy.lcs2_writes, 0);

        let mut idle = UnreadableEntryRegs {
            pex: 0,
            link_control: hold_control,
            pex_reads: 0,
            control_reads: 0,
            control_writes: 0,
            lcs2_writes: 0,
            saw_idle_before_clear: false,
        };
        assert_eq!(
            apply_pcie_gen_override_with_upstream(
                3,
                PcieSpeed::Gen3,
                3,
                || 1,
                |_| 0,
                true,
                &mut idle,
                |_| {},
            ),
            Ok(None)
        );
        assert_eq!(idle.pex_reads, 1);
        assert_eq!(idle.control_writes, 1);
        assert!(
            idle.saw_idle_before_clear,
            "PEX idle confirmed before pending hold cleanup"
        );
        assert_eq!(idle.link_control, 0x0064_0003);
        assert_eq!(idle.lcs2_writes, 0);

        let mut non_pascal = UnreadableEntryRegs {
            pex: 1,
            link_control: hold_control,
            pex_reads: 0,
            control_reads: 0,
            control_writes: 0,
            lcs2_writes: 0,
            saw_idle_before_clear: false,
        };
        assert_eq!(
            apply_pcie_gen_override_with_upstream(
                3,
                PcieSpeed::Gen3,
                3,
                || 1,
                |_| 0,
                false,
                &mut non_pascal,
                |_| {},
            ),
            Ok(None)
        );
        assert_eq!(non_pascal.pex_reads, 0);
        assert_eq!(non_pascal.control_writes, 1);
        assert_eq!(non_pascal.link_control, 0x0064_0003);
        assert_eq!(non_pascal.lcs2_writes, 0);
    }

    #[test]
    fn pex_training_busy_after_budget_expiry_is_not_a_clean_rollback() {
        // The retrain leaves the link at Gen1; the PEX training budget expires
        // with the command still busy while the negotiated link remains at the
        // pre-attempt baseline. The attempt must not be reported as clean.
        let mut regs = MockPexRegs::new((16 << 20) | (1 << 16), 0x0064_0003);
        regs.trigger_busy_reads = 10_000;
        regs.train_speed = false;
        let mut bridge_tls = 1u32;
        let res = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || 1,
            |v| {
                bridge_tls = v;
                0
            },
            true,
            &mut regs,
            |_| {},
        );
        assert_eq!(
            res,
            Err(PcieOverrideError::PexTrainingUnconfirmed(
                PEX_LINK_TRAIN_TIMEOUT
            ))
        );
        assert_eq!(bridge_tls, 1, "upstream target restored");
        assert_eq!(regs.link_control, 0x0064_0003, "hold restored");
    }

    #[test]
    fn upstream_restore_verifies_the_bridge_target_reads_back() {
        // The kernel setter returns 0 without writing when its capability read
        // fails. A zero return must not be taken as a completed restoration.
        let mut stuck = MockBifRegs {
            lcs: LINK_STATUS_TRAINING_BIT | (1 << 16),
            lcs2: 1,
        };
        let bridge_tls = core::cell::Cell::new(1u32);
        let mut reads = 0u32;
        let res = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || {
                let value = if reads == 0 { 1 } else { bridge_tls.get() };
                reads += 1;
                value
            },
            |v| {
                if v == 3 {
                    bridge_tls.set(v);
                }
                0
            },
            false,
            &mut stuck,
            |_| {},
        );
        assert_eq!(res, Err(PcieOverrideError::UpstreamTarget(-5)));
        assert_eq!(bridge_tls.get(), 3, "bridge target remains raised");
        assert_eq!(
            reads, 3,
            "initial read plus one readback per restore attempt"
        );
    }

    #[test]
    fn pex_training_reports_lower_observed_speed_and_restores_its_encoding() {
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        // The PHY never leaves Gen1: all 11 retries run and the PEX command is rolled
        // back to the observed generation (Gen1 = 2 << PEX_SPEED_SHIFT).
        let mut regs = MockPexRegs::new((16 << 20) | (1 << 16), 0x0064_0003);
        regs.train_speed = false;
        assert_eq!(
            bif.force_link_speed_with_pex(&mut regs, PcieSpeed::Gen3, |_| {}),
            Ok(PcieSpeed::Gen1)
        );
        assert_eq!(regs.trigger_writes, 11);
        assert_eq!(regs.pex & PEX_SPEED_MASK, 2 << PEX_SPEED_SHIFT);
        assert_eq!(regs.link_control, 0x0064_0003);
    }

    struct FailingSpeedControl {
        inner: MockPexRegs,
        /// 1-based `NV_XVE_LINK_SPEED_CONTROL` write numbers that fail.
        fail_writes: &'static [u32],
        speed_writes: u32,
        fail_pex_read: bool,
        /// PEX reads allowed before `fail_pex_read` starts failing.
        allowed_pex_reads: u32,
    }

    impl RegisterIo for FailingSpeedControl {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            if offset == NV_XVE_PEX_LINK_CONTROL && self.fail_pex_read {
                if self.allowed_pex_reads > 0 {
                    self.allowed_pex_reads -= 1;
                } else {
                    return Err(PEX_LINK_TRAIN_TIMEOUT);
                }
            }
            self.inner.read32(offset)
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            if offset == NV_XVE_LINK_SPEED_CONTROL {
                self.speed_writes += 1;
                if self.fail_writes.contains(&self.speed_writes) {
                    return Err(NvStatus(0x20));
                }
            }
            self.inner.write32(offset, value)
        }
    }

    #[test]
    fn pex_training_stops_when_the_last_poll_uses_the_remaining_budget() {
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        let mut regs = MockPexRegs::new((16 << 20) | (1 << 16), 0x0064_0003);
        // 199 busy polls leave one read: it reports idle and exhausts the shared
        // budget, so retries must stop instead of starting an unobserved trigger.
        regs.trigger_busy_reads = PEX_TRAIN_POLL_BUDGET - 1;
        regs.train_speed = false;
        let mut delays = 0u32;
        assert_eq!(
            bif.force_link_speed_with_pex(&mut regs, PcieSpeed::Gen3, |_| delays += 1),
            Ok(PcieSpeed::Gen1)
        );
        assert_eq!(delays, PEX_TRAIN_POLL_BUDGET - 1);
        assert_eq!(regs.trigger_writes, 1, "exhausted budget stops the retries");
        assert_eq!(regs.link_control, 0x0064_0003);
    }

    #[test]
    fn pex_training_shares_one_deadline_across_the_training_retries() {
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        let mut regs = MockPexRegs::new((16 << 20) | (1 << 16), 0x0064_0003);
        regs.trigger_busy_reads = 10_000;
        regs.train_speed = false;
        let mut delays = 0u32;
        assert_eq!(
            bif.force_link_speed_with_pex(&mut regs, PcieSpeed::Gen3, |_| delays += 1),
            Err(PEX_LINK_TRAIN_TIMEOUT),
            "a busy command when the shared poll budget expires is a timeout"
        );
        assert_eq!(delays, PEX_TRAIN_POLL_BUDGET, "one shared poll deadline");
        assert_eq!(regs.trigger_writes, 1, "expiry stops the remaining retries");
        assert_eq!(
            regs.pex & PEX_SPEED_MASK,
            0,
            "the still-busy command word is not rewritten to the observed speed"
        );
        assert_eq!(regs.link_control, 0x0064_0003);
    }

    #[test]
    fn pex_training_retries_a_pending_control_restore_and_keeps_restore_errors() {
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        // First call: the link operation fails and the restore write fails too.
        // The restore error is returned and the hold bit stays pending.
        let mut regs = FailingSpeedControl {
            inner: MockPexRegs::new((16 << 20) | (3 << 16), 0x0064_0003),
            fail_writes: &[2],
            speed_writes: 0,
            fail_pex_read: true,
            allowed_pex_reads: 0,
        };
        assert_eq!(
            bif.force_link_speed_with_pex(&mut regs, PcieSpeed::Gen1, |_| {}),
            Err(NvStatus(0x20))
        );
        assert_eq!(regs.inner.link_control & 4, 4, "hold bit pending");

        // The next call clears the pending hold, runs normally, and restores the
        // original word (bit 2 clear).
        regs.fail_pex_read = false;
        assert_eq!(
            bif.force_link_speed_with_pex(&mut regs, PcieSpeed::Gen1, |_| {}),
            Ok(PcieSpeed::Gen1)
        );
        assert_eq!(regs.inner.link_control, 0x0064_0003);
    }

    #[test]
    fn pex_training_waits_for_a_busy_command_register_before_programming() {
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        let mut regs = MockPexRegs::new((16 << 20) | (1 << 16), 0x0064_0003);
        regs.busy_reads = 3;
        let mut delays = 0u32;
        assert_eq!(
            bif.force_link_speed_with_pex(&mut regs, PcieSpeed::Gen3, |_| delays += 1),
            Ok(PcieSpeed::Gen3)
        );
        assert!(delays >= 3, "busy reads must delay between polls");
        assert_eq!(regs.trigger_writes, 1);
        assert_eq!(regs.trigger_value, 0x8000_5801);
    }

    struct FaultWordPexRegs {
        inner: MockPexRegs,
        pex_reads: usize,
        fail_at: usize,
        fault: u32,
        writes_after_fault: usize,
    }

    impl RegisterIo for FaultWordPexRegs {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            if offset == NV_XVE_PEX_LINK_CONTROL {
                self.pex_reads += 1;
                if self.pex_reads == self.fail_at {
                    return Ok(self.fault);
                }
            }
            self.inner.read32(offset)
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            if offset == NV_XVE_PEX_LINK_CONTROL && self.pex_reads >= self.fail_at {
                self.writes_after_fault += 1;
            }
            self.inner.write32(offset, value)
        }
    }

    #[test]
    fn pex_training_rejects_pri_fault_samples_before_writing() {
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        for fault in [u32::MAX, 0xbad0_0000] {
            // 1: initial sample, 2: busy poll or command confirmation,
            // 3: trigger completion, 14: final observed-speed RMW sample.
            for (fail_at, train_speed, busy_reads) in [
                (1usize, true, 0u32),
                (2, true, 2),
                (2, true, 0),
                (3, true, 0),
                (14, false, 0),
            ] {
                let mut regs = FaultWordPexRegs {
                    inner: MockPexRegs::new((16 << 20) | (1 << 16), 0x0064_0003),
                    pex_reads: 0,
                    fail_at,
                    fault,
                    writes_after_fault: 0,
                };
                regs.inner.train_speed = train_speed;
                regs.inner.busy_reads = busy_reads;
                assert_eq!(
                    bif.force_link_speed_with_pex(&mut regs, PcieSpeed::Gen3, |_| {}),
                    Err(crate::gpu::stage::GPU_IS_LOST),
                    "fault={fault:#x} fail_at={fail_at} busy={busy_reads}"
                );
                assert_eq!(regs.inner.link_control, 0x0064_0003);
                assert_eq!(regs.writes_after_fault, 0, "no PEX write after fault");
            }
        }
    }

    struct LinkSpeedHoldRegs {
        lcs: u32,
        lcs2: u32,
        link_control: u32,
        speed_control_writes: u32,
        fail_control_read: bool,
        fail_control_write: bool,
        fail_control_write_once: bool,
    }

    impl RegisterIo for LinkSpeedHoldRegs {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            match offset {
                NV_XVE_LINK_CONTROL_STATUS => Ok(self.lcs),
                NV_XVE_LINK_CONTROL_STATUS_2 => Ok(self.lcs2),
                NV_XVE_LINK_SPEED_CONTROL => {
                    if self.fail_control_read {
                        return Err(NvStatus(0x21));
                    }
                    Ok(self.link_control)
                }
                _ => Ok(0),
            }
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            match offset {
                NV_XVE_LINK_SPEED_CONTROL => {
                    self.speed_control_writes += 1;
                    if self.fail_control_write
                        || (self.fail_control_write_once && self.speed_control_writes == 1)
                    {
                        return Err(NvStatus(0x20));
                    }
                    self.link_control = value;
                }
                NV_XVE_LINK_CONTROL_STATUS_2 => self.lcs2 = value,
                NV_XVE_LINK_CONTROL_STATUS => {
                    if value & LINK_CTRL_RETRAIN_BIT != 0 {
                        let generation = self.lcs2 & 0xf;
                        self.lcs = (self.lcs & !(0xf << 16)) | (generation << 16);
                    } else {
                        self.lcs = value;
                    }
                }
                _ => {}
            }
            Ok(())
        }
    }

    #[test]
    fn matching_speed_recovery_clears_a_pending_link_speed_hold() {
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        let mut regs = LinkSpeedHoldRegs {
            lcs: (16 << 20) | (3 << 16),
            lcs2: 3,
            link_control: 0x0064_0003 | 4,
            speed_control_writes: 0,
            fail_control_read: false,
            fail_control_write: false,
            fail_control_write_once: false,
        };
        assert_eq!(
            bif.transition_link_speed_with_retrain_tracked(
                &mut regs,
                PcieSpeed::Gen3,
                PcieSpeed::Gen3,
                |_| {},
            ),
            Ok((PcieSpeed::Gen3, PcieSpeed::Gen3))
        );
        assert_eq!(regs.link_control, 0x0064_0003);
        assert_eq!(regs.speed_control_writes, 1);

        // A failed cleanup propagates its error and keeps the baseline for rollback.
        regs.link_control = 0x0064_0003 | 4;
        regs.speed_control_writes = 0;
        regs.fail_control_write = true;
        assert_eq!(
            bif.transition_link_speed_with_retrain_tracked(
                &mut regs,
                PcieSpeed::Gen3,
                PcieSpeed::Gen3,
                |_| {},
            ),
            Err((NvStatus(0x20), Some(PcieSpeed::Gen3)))
        );
        assert_eq!(regs.link_control & 4, 4, "hold bit still pending");
        regs.fail_control_write = false;
        regs.fail_control_read = true;
        assert_eq!(
            bif.transition_link_speed_with_retrain_tracked(
                &mut regs,
                PcieSpeed::Gen3,
                PcieSpeed::Gen3,
                |_| {},
            ),
            Err((NvStatus(0x21), Some(PcieSpeed::Gen3)))
        );

        // No pending hold: the accepted matching-speed path performs no control write.
        regs.fail_control_read = false;
        regs.link_control = 0x0064_0003;
        regs.speed_control_writes = 0;
        assert_eq!(
            bif.transition_link_speed_with_retrain_tracked(
                &mut regs,
                PcieSpeed::Gen3,
                PcieSpeed::Gen3,
                |_| {},
            ),
            Ok((PcieSpeed::Gen3, PcieSpeed::Gen3))
        );
        assert_eq!(regs.speed_control_writes, 0);
    }
    #[test]
    fn different_speed_retrain_clears_a_pending_link_speed_hold() {
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        let mut regs = LinkSpeedHoldRegs {
            lcs: (16 << 20) | (1 << 16),
            lcs2: 1,
            link_control: 0x0064_0003 | 4,
            speed_control_writes: 0,
            fail_control_read: false,
            fail_control_write: false,
            fail_control_write_once: false,
        };
        assert_eq!(
            bif.transition_link_speed_with_retrain_tracked(
                &mut regs,
                PcieSpeed::Gen3,
                PcieSpeed::Gen3,
                |_| {},
            ),
            Ok((PcieSpeed::Gen1, PcieSpeed::Gen3))
        );
        assert_eq!(
            regs.link_control, 0x0064_0003,
            "hold cleared before retrain"
        );
        assert_eq!(regs.lcs2 & 0xf, 3);
        assert_eq!(regs.speed_control_writes, 1);

        // A failed hold clear keeps the baseline and does not start a retrain.
        regs.lcs = (16 << 20) | (1 << 16);
        regs.lcs2 = 1;
        regs.link_control = 0x0064_0003 | 4;
        regs.speed_control_writes = 0;
        regs.fail_control_write = true;
        assert_eq!(
            bif.transition_link_speed_with_retrain_tracked(
                &mut regs,
                PcieSpeed::Gen3,
                PcieSpeed::Gen3,
                |_| {},
            ),
            Err((NvStatus(0x20), Some(PcieSpeed::Gen1)))
        );
        assert_eq!(regs.link_control & 4, 4, "hold bit still pending");
        assert_eq!(
            regs.lcs2 & 0xf,
            1,
            "no retrain started without clearing the hold"
        );
    }

    /// Pascal override fixture whose config-mirror retrain completes at once
    /// and whose PEX command register can be busy or complete on read.
    struct PascalPexRetryRegs {
        lcs: u32,
        lcs2: u32,
        link_control: u32,
        pex: u32,
        pex_reads: u32,
        complete_on_read: Option<u32>,
        completed: bool,
    }

    impl PascalPexRetryRegs {
        fn new(lcs: u32, pex: u32, complete_on_read: Option<u32>) -> Self {
            Self {
                lcs,
                lcs2: 1,
                link_control: 0x0064_0003,
                pex,
                pex_reads: 0,
                complete_on_read,
                completed: false,
            }
        }
    }

    impl RegisterIo for PascalPexRetryRegs {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            Ok(match offset {
                NV_XVE_LINK_CONTROL_STATUS => self.lcs,
                NV_XVE_LINK_CONTROL_STATUS_2 => self.lcs2,
                NV_XVE_LINK_SPEED_CONTROL => self.link_control,
                NV_XVE_PEX_LINK_CONTROL => {
                    self.pex_reads += 1;
                    if self.complete_on_read == Some(self.pex_reads) && !self.completed {
                        self.completed = true;
                        self.lcs = (self.lcs & !(0xf << 16)) | (1 << 16);
                    }
                    self.pex
                }
                _ => 0,
            })
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            match offset {
                NV_XVE_LINK_CONTROL_STATUS => {
                    if value & LINK_CTRL_RETRAIN_BIT != 0 {
                        self.lcs = (self.lcs & !(0xf << 16)) | ((self.lcs2 & 0xf) << 16);
                    } else {
                        self.lcs = value;
                    }
                }
                NV_XVE_LINK_CONTROL_STATUS_2 => self.lcs2 = value,
                NV_XVE_LINK_SPEED_CONTROL => self.link_control = value,
                NV_XVE_PEX_LINK_CONTROL => self.pex = value,
                _ => {}
            }
            Ok(())
        }
    }

    #[test]
    fn pascal_matching_speed_retry_rejects_a_busy_pex_command() {
        let mut regs = PascalPexRetryRegs::new((16 << 20) | (3 << 16), 1, None);
        let mut bridge_tls = 1u32;
        let mut writes = 0u32;
        let res = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || 1,
            |v| {
                bridge_tls = v;
                writes += 1;
                0
            },
            true,
            &mut regs,
            |_| {},
        );
        assert_eq!(
            res,
            Err(PcieOverrideError::PexTrainingUnconfirmed(
                PEX_LINK_TRAIN_TIMEOUT
            ))
        );
        assert_eq!(bridge_tls, 1, "no bridge raise on a matching-speed retry");
        assert_eq!(writes, 0);
        assert_eq!(regs.pex_reads, 1, "the PEX command register must be read");
    }

    #[test]
    fn pascal_matching_speed_retry_resamples_after_pex_completion() {
        // The PEX command completes during the idle check and lowers the link to
        // Gen1; the override must retrain rather than report Gen3 as restored.
        let mut regs = PascalPexRetryRegs::new((16 << 20) | (3 << 16), 0, Some(1));
        let mut bridge_tls = 1u32;
        let res = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || 1,
            |v| {
                bridge_tls = v;
                0
            },
            true,
            &mut regs,
            |_| {},
        );
        assert_eq!(
            res,
            Ok(Some((PcieSpeed::Gen1, PcieSpeed::Gen3, PcieSpeed::Gen3)))
        );
        assert_eq!(bridge_tls, 3, "the resampled baseline is retrained");
        assert_eq!(regs.pex_reads, 2, "the post-retrain PEX idle check ran too");
    }

    #[test]
    fn below_target_retry_rejects_busy_pex_before_programming() {
        // A previous PEX command is still busy and the retry samples Gen1,
        // below the Gen3 target. BIF must refuse before raising the bridge
        // target, programming the endpoint target, or strobing the mirror.
        let mut regs = PascalPexRetryRegs::new((16 << 20) | (1 << 16), 1, None);
        let mut bridge_tls = 1u32;
        let mut set_calls = 0u32;
        let res = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || 1,
            |v| {
                bridge_tls = v;
                set_calls += 1;
                0
            },
            true,
            &mut regs,
            |_| {},
        );
        assert_eq!(
            res,
            Err(PcieOverrideError::PexTrainingUnconfirmed(
                PEX_LINK_TRAIN_TIMEOUT
            ))
        );
        assert_eq!(bridge_tls, 1, "the bridge target is never raised");
        assert_eq!(set_calls, 0, "no upstream target write while PEX is busy");
        assert_eq!(regs.lcs2 & 0xf, 1, "the endpoint target is not raised");
        assert_eq!(
            (regs.lcs >> 16) & 0xf,
            1,
            "the mirror retrain strobe is skipped while PEX is busy"
        );
        assert_eq!(regs.pex_reads, 1, "the previous PEX command was checked");

        // A degraded saved LCS2 target cannot mask a busy prior PEX command.
        let mut clean = PascalPexRetryRegs::new((16 << 20) | (1 << 16), 1, None);
        clean.lcs2 = 0xbadf_1100;
        let mut clean_bridge = 1u32;
        let clean_res = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || 1,
            |v| {
                clean_bridge = v;
                0
            },
            true,
            &mut clean,
            |_| {},
        );
        assert_eq!(
            clean_res,
            Err(PcieOverrideError::PexTrainingUnconfirmed(
                PEX_LINK_TRAIN_TIMEOUT
            ))
        );
        assert_eq!(clean_bridge, 1);
        assert_eq!(
            clean.pex_reads, 1,
            "no target or LCS2 access while PEX is busy"
        );
    }

    #[test]
    fn override_skips_raising_an_unrestorable_upstream_target() {
        let mut regs = FailingSpeedControl {
            inner: MockPexRegs::new((16 << 20) | (1 << 16), 0x0064_0003),
            fail_writes: &[1],
            speed_writes: 0,
            fail_pex_read: false,
            allowed_pex_reads: 0,
        };
        let mut bridge_tls = 0u32;
        let mut set_calls = 0u32;
        let res = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || 0,
            |v| {
                bridge_tls = v;
                set_calls += 1;
                0
            },
            true,
            &mut regs,
            |_| {},
        );
        assert_eq!(res, Ok(None));
        assert_eq!(set_calls, 0, "no unrestorable upstream target is raised");
        assert_eq!(bridge_tls, 0, "the unreadable bridge baseline is untouched");
    }
}
