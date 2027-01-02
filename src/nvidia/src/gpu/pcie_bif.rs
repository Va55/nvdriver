//! PCIe Gen1–Gen5 Link Speed Switching & ASPM Controller (`OBJBIF`).
//!
//! Implements GV100–Blackwell XVE/XP PCIe link status inspection, dynamic Gen1–Gen5
//! target link speed programming, and ASPM L0s/L1 control (`RMEnableASPMAtLoad`,
//! `RMDisableGpuASPMFlags`, `RMBifAggressiveAspm`, `RMAspmL1War3729821`).

use crate::gpu::registers::RegisterIo;
use nv_rs_abi::NvStatus;

/// `NV_XVE_DEVICE_CAPABILITY` (`0x7c`: Extended Tag Field Supported bit 5 `0x20`).
pub const NV_XVE_DEVICE_CAPABILITY: u32 = 0x0008_807c;
/// `NV_XVE_DEVICE_CONTROL_STATUS` (`0x80`: Extended Tag Field Enable bit 8 `0x100`).
pub const NV_XVE_DEVICE_CONTROL_STATUS: u32 = 0x0008_8080;
/// `NV_XVE_LINK_CONTROL_STATUS` (PCIe capability Link Control/Status mirrored in BAR0).
pub const NV_XVE_LINK_CONTROL_STATUS: u32 = 0x0008_8088;
/// `NV_XVE_LINK_CONTROL_STATUS_2` (Target Link Speed in bits `[3:0]`).
pub const NV_XVE_LINK_CONTROL_STATUS_2: u32 = 0x0008_80a8;
/// `NV_XVE_PRIV_XV_0` (ASPM CYAs / L0s & L1 hardware disables).
pub const NV_XVE_PRIV_XV_0: u32 = 0x0008_8150;
/// `NV_XVE_PRIV_MISC_1` (Gen2/Gen3 ASPM/clock gating bits).
pub const NV_XVE_PRIV_MISC_1: u32 = 0x0008_841c;
/// `NV_XVE_PRIV_MISC_2` (`_nv017286rm` `0x13` on `GM107–GM108`; `_nv017287rm` `0x11b` on
/// `GM200–GM206`/`GP100–GP106`/`GV100`; untouched `_nv017284rm` stub on `GP107–GP108`).
pub const NV_XVE_PRIV_MISC_2: u32 = 0x0008_8484;
/// `NV_XVE_PRIV_XV_BLKCG2` (Gen2 bit 0 and Gen3 bit 12 hardware fuse/strap enables).
pub const NV_XVE_PRIV_XV_BLKCG2_PCIE: u32 = 0x0008_8610;
/// `NV_XVE_PRIV_XV_708` (`_nv017590rm`: sets bit 0).
pub const NV_XVE_PRIV_XV_708: u32 = 0x0008_8708;
/// `NV_XP_DL_MGR_0` (`SAFE_MODE` / ASPM gate bit 2 during link speed transitions),
/// also the XVE link-speed control word (`0x0008b8c0`).
pub const NV_XP_DL_MGR_0: u32 = 0x0008_b8c0;
/// `NV_XP_CYA_8B940` (`_nv017584rm`/`_nv017585rm`/`_nv017586rm`: bits `[4:0]`).
pub const NV_XP_CYA_8B940: u32 = 0x0008_b940;
/// `NV_XP_PL_LINK_CONFIG_0` (Maxwell/Pascal/Volta target rate, lane width, and retrain trigger).
pub const NV_XP_PL_LINK_CONFIG_0: u32 = 0x0008_c040;
/// `NV_XP_PL_CYA_0` (max link speed strap bits `[23:20]` and target bits `[19:16]`).
pub const NV_XP_PL_CYA_0: u32 = 0x0008_c1c0;
/// `NV_XP_PL_CYA_1` (`_nv017281rm` + `_nv017786rm` Gen2/Gen3 CYA enables).
pub const NV_XP_PL_CYA_1: u32 = 0x0008_c2c0;
/// `NV_XP_CYA_8C300` (`_nv017282rm` on GP100–GP108/GV100: clears bit 4 before `_nv017281rm`).
pub const NV_XP_CYA_8C300: u32 = 0x0008_c300;
/// `NV_XP_CYA_8C384` (`_nv017590rm`: sets bits `0xc000_0004`).
pub const NV_XP_CYA_8C384: u32 = 0x0008_c384;
/// `NV_THERM` PCIe link power/clock gating enable (`_nv017281rm`: `0x81`).
pub const NV_THERM_PCIE_GEN_CTRL: u32 = 0x0002_241c;
/// `NV_FUSE` Gen3 speed-disable policy (`0xff00001f`, `_nv017821rm` via `_nv029001rm.._nv029005rm`).
pub const NV_FUSE_OPT_PCIE_GEN3_DISABLE: u32 = 0x0002_1250;

pub const LINK_CTRL_RETRAIN_BIT: u32 = 1 << 5;
pub const LINK_STATUS_TRAINING_BIT: u32 = 1 << 27;
pub const LINK_CTRL_ASPM_MASK: u32 = 0x3;

/// PEX link-training command register (BAR0 `0x0008c040`) programmed by stock's
/// link-speed change (`_nv017105`). This is the same register as
/// [`NV_XP_PL_LINK_CONFIG_0`], not a separate PHY control.
pub const NV_XVE_PEX_LINK_CONTROL: u32 = NV_XP_PL_LINK_CONFIG_0;
/// XVE link-speed control word (BAR0 `0x0008b8c0`), an alias of [`NV_XP_DL_MGR_0`].
pub const NV_XVE_LINK_SPEED_CONTROL: u32 = NV_XP_DL_MGR_0;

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
    read_bar0_or_gpu_lost(io, NV_XVE_PEX_LINK_CONTROL)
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
    read_bar0_or_gpu_lost(io, NV_XVE_LINK_SPEED_CONTROL)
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
    restore_link_speed_control_hold_observed(io).0
}

/// Restores the link-speed control hold and reports whether the read observed
/// the hold bit set, so a failed clear can retain the obligation even when the
/// PEX helper never read the control register.
fn restore_link_speed_control_hold_observed(
    io: &mut impl RegisterIo,
) -> (Result<u32, NvStatus>, bool) {
    let current = match read_link_speed_control(io) {
        Ok(current) => current,
        Err(error) => return (Err(error), false),
    };
    let observed = current & 4 != 0;
    (clear_link_speed_control_hold(io, current), observed)
}

/// Clears a readable pending link-speed control hold, retrying a failed restore
/// write once. An unreadable control word does not establish a pending hold.
fn clear_pending_link_speed_control_hold(io: &mut impl RegisterIo) -> Result<(), NvStatus> {
    match read_link_speed_control(io) {
        Ok(current) => clear_link_speed_control_hold_word(io, current),
        Err(_) => Ok(()),
    }
}

/// Clears a known pending link-speed control hold, requiring the control word
/// to be readable and retrying a failed restore write once.
fn clear_known_pending_link_speed_control_hold(io: &mut impl RegisterIo) -> Result<(), NvStatus> {
    let current = read_link_speed_control(io)?;
    clear_link_speed_control_hold_word(io, current)
}

/// Retries the hold restore write once and returns the failing status.
fn clear_link_speed_control_hold_word(
    io: &mut impl RegisterIo,
    current: u32,
) -> Result<(), NvStatus> {
    let mut cleared = clear_link_speed_control_hold(io, current);
    if cleared.is_err() {
        cleared = clear_link_speed_control_hold(io, current);
    }
    cleared.map(|_| ())
}
/// RW1C PCIe Device Status bits `[19:16]` in `NV_XVE_DEVICE_CONTROL_STATUS` (`0x88080`).
const DEV_STATUS_RW1C_MASK: u32 = 0x000f_0000;
/// RW1C PCIe Link Status bits `[31:30]` (Bandwidth Mgmt / Auto Bandwidth Status) in `0x88088`.
const LINK_STATUS_RW1C_MASK: u32 = 0xc000_0000;
/// RW1C PCIe Link Status 2 bits (bit 21 Link Eq Request, bit 31 DRS Received) in `0x880a8`.
const LINK_STATUS2_RW1C_MASK: u32 = 0x8020_0000;

/// Writes `NV_XVE_DEVICE_CONTROL_STATUS` (`0x88080`) with RW1C status bits masked off.
#[inline]
fn write_xve_dev_ctrl<R: RegisterIo>(io: &mut R, value: u32) -> Result<(), NvStatus> {
    io.write32(NV_XVE_DEVICE_CONTROL_STATUS, value & !DEV_STATUS_RW1C_MASK)
}

/// Writes `NV_XVE_LINK_CONTROL_STATUS` (`0x88088`) with RW1C status bits masked off.
#[inline]
fn write_xve_link_ctrl<R: RegisterIo>(io: &mut R, value: u32) -> Result<(), NvStatus> {
    io.write32(NV_XVE_LINK_CONTROL_STATUS, value & !LINK_STATUS_RW1C_MASK)
}

/// Writes `NV_XVE_LINK_CONTROL_STATUS_2` (`0x880a8`) with RW1C status bits masked off.
#[inline]
fn write_xve_link_ctrl2<R: RegisterIo>(io: &mut R, value: u32) -> Result<(), NvStatus> {
    io.write32(
        NV_XVE_LINK_CONTROL_STATUS_2,
        value & !LINK_STATUS2_RW1C_MASK,
    )
}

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

/// Effective PCIe link-speed action for a BDF combining `force_pcie_gen` and `force_pcie_gen_map`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LegacyPcieGenAction {
    /// Global default `force_pcie_gen=0` with no per-BDF override: run automatic BIF training.
    AutoLegacyBif,
    /// Effective target generation (`>= 2`): run the opt-in `force_pcie_gen` override path.
    OptInOverride(u32),
    /// Explicit `1` or explicit per-BDF `=0`/`=1` opt-out: leave the device untouched.
    Untouched,
}

#[inline]
fn bdf_pcie_gen_override(map_spec: &[u8], domain: u16, bus: u8, dev: u8, func: u8) -> Option<u32> {
    if map_spec.is_empty() {
        return None;
    }
    crate::gpu::hbm_clock::parse_bdf_clock_override_bytes(map_spec, domain, bus, dev, func)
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
    bdf_pcie_gen_override(map_spec, domain, bus, dev, func).unwrap_or(global_gen)
}

/// Resolves the legacy PCIe link-speed action for `(domain, bus, dev, func)`, distinguishing
/// an explicit per-BDF `=0`/`=1` opt-out (`Untouched`) from the unset global `force_pcie_gen=0`
/// default (`AutoLegacyBif`).
#[inline]
pub fn resolve_pcie_gen_action_for_bdf(
    global_gen: u32,
    map_spec: &[u8],
    domain: u16,
    bus: u8,
    dev: u8,
    func: u8,
) -> LegacyPcieGenAction {
    if let Some(val) = bdf_pcie_gen_override(map_spec, domain, bus, dev, func) {
        return if val >= 2 {
            LegacyPcieGenAction::OptInOverride(val)
        } else {
            LegacyPcieGenAction::Untouched
        };
    }
    if global_gen == 0 {
        LegacyPcieGenAction::AutoLegacyBif
    } else if global_gen >= 2 {
        LegacyPcieGenAction::OptInOverride(global_gen)
    } else {
        LegacyPcieGenAction::Untouched
    }
}

/// Saved upstream bridge Link Control 2 Target Link Speed (`TLS[3:0]`), shared by both the
/// opt-in override and automatic legacy BIF link-speed transitions.
///
/// Only raises (and later restores) a valid non-zero PCIe generation (`1..=0xf`) strictly below
/// `target`. A `0` baseline is unprogrammed/unrestorable and left untouched; values `>= target`
/// (including Gen4..Gen6 bridges) are already sufficient and preserved untouched.
/// Linux `-ENODEV`, returned by `nv_rs_pci_upstream_get_target_gen` when the device has no
/// PCIe upstream bridge (e.g. root-bus / VFIO topologies).
const ERRNO_ENODEV: i32 = -19;

struct UpstreamTlsState {
    prev_tls: Option<u32>,
    port: Option<UpstreamPortId>,
}

impl UpstreamTlsState {
    fn validate_prev(
        prev_raw: i32,
        upstream_raw: u32,
        upstream_port: Option<UpstreamPortId>,
    ) -> Result<Option<u32>, NvStatus> {
        // Root-bus / VFIO topologies with no upstream PCIe bridge report `upstream_raw == 0`,
        // `upstream_port == None`, and `-ENODEV`; proceed with endpoint-only retraining without
        // touching upstream TLS. An `-ENODEV` when a bridge was already reported (`upstream_raw != 0`
        // or `upstream_port.is_some()`), or any other negative errno (`-EINVAL`/`-EIO`), aborts.
        if prev_raw == ERRNO_ENODEV && upstream_raw == 0 && upstream_port.is_none() {
            return Ok(None);
        }
        if prev_raw < 0 {
            return Err(NvStatus(0x56));
        }
        Ok(Some(prev_raw as u32))
    }

    fn raise_from_validated(
        target: PcieSpeed,
        prev: Option<u32>,
        upstream_port: Option<UpstreamPortId>,
        require_port_identity: bool,
        set_upstream_tls: &mut impl FnMut(u32) -> i32,
    ) -> Result<Self, NvStatus> {
        if let Some(prev) = prev {
            if (1..=0xf).contains(&prev) && prev < target as u32 {
                if require_port_identity && upstream_port.is_none() {
                    return Err(NvStatus(0x56));
                }
                if set_upstream_tls(target as u32) != 0 {
                    return Err(NvStatus(0x56));
                }
                return Ok(Self {
                    prev_tls: Some(prev),
                    port: upstream_port,
                });
            }
        }
        Ok(Self {
            prev_tls: None,
            port: None,
        })
    }

    fn raise(
        target: PcieSpeed,
        upstream_raw: u32,
        upstream_port: Option<UpstreamPortId>,
        require_port_identity: bool,
        get_upstream_tls: impl FnOnce() -> i32,
        set_upstream_tls: &mut impl FnMut(u32) -> i32,
    ) -> Result<Self, NvStatus> {
        let prev = Self::validate_prev(get_upstream_tls(), upstream_raw, upstream_port)?;
        Self::raise_from_validated(
            target,
            prev,
            upstream_port,
            require_port_identity,
            set_upstream_tls,
        )
    }

    fn restore(
        &mut self,
        set_upstream_tls: &mut impl FnMut(u32) -> i32,
        cleanup_status: &mut Option<NvStatus>,
    ) {
        if let Some(prev) = self.prev_tls {
            if set_upstream_tls(prev) != 0 {
                update_cleanup_err(cleanup_status, NvStatus(0x56));
            } else {
                self.prev_tls = None;
                self.port = None;
            }
        }
    }

    fn record_pending(&self, pending: Option<&mut PendingLegacyPcieRestore>) {
        if let (Some(prev_tls), Some(pending)) = (self.prev_tls, pending) {
            pending.record_upstream_tls(Some(prev_tls as u8), self.port);
        }
    }
}

/// Applies an opt-in PCIe link-speed override with upstream bridge coordination:
/// - Validates `req_gen` in `u32` before narrowing (rejecting out-of-range values like `258`).
/// - Clamps to `min(device_max, upstream_max)`.
/// - Saves the upstream bridge's original `PCI_EXP_LNKCTL2_TLS` before raising it, and
///   restores the saved upstream target, endpoint `LNKCTL2`, and prior link speed if
///   link retraining fails.
pub fn apply_pcie_gen_override_with_upstream<R: RegisterIo>(
    req_gen: u32,
    device_max: PcieSpeed,
    upstream_raw: u32,
    get_upstream_tls: impl FnOnce() -> i32,
    set_upstream_tls: impl FnMut(u32) -> i32,
    io: &mut R,
    delay_us: impl FnMut(u32),
) -> Option<(PcieSpeed, PcieSpeed, PcieSpeed)> {
    apply_pcie_gen_override_with_upstream_inner(
        req_gen,
        device_max,
        upstream_raw,
        None,
        get_upstream_tls,
        set_upstream_tls,
        None,
        false,
        io,
        delay_us,
    )
    .ok()
    .flatten()
}

/// Like [`apply_pcie_gen_override_with_upstream`], but also flushes any previously unrecovered
/// PCIe rollback obligations in `pending_restore` before returning early or proceeding, rolls
/// back on settled link-speed shortfall, and persists any unresolved bridge TLS (bound to
/// `upstream_port`) / endpoint `LNKCTL2` / generic recovery retrain obligations if inline
/// rollback fails.
#[allow(clippy::too_many_arguments)]
#[inline(never)]
pub fn apply_pcie_gen_override_with_upstream_and_pending<R: RegisterIo>(
    req_gen: u32,
    device_max: PcieSpeed,
    upstream_raw: u32,
    upstream_port: Option<UpstreamPortId>,
    get_upstream_tls: impl FnOnce() -> i32,
    set_upstream_tls: impl FnMut(u32) -> i32,
    pending_restore: Option<&mut PendingLegacyPcieRestore>,
    io: &mut R,
    delay_us: impl FnMut(u32),
) -> Result<Option<(PcieSpeed, PcieSpeed, PcieSpeed)>, LegacyBifError> {
    apply_pcie_gen_override_with_upstream_inner(
        req_gen,
        device_max,
        upstream_raw,
        upstream_port,
        get_upstream_tls,
        set_upstream_tls,
        pending_restore,
        true,
        io,
        delay_us,
    )
}

#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn apply_pcie_gen_override_with_upstream_inner<R: RegisterIo>(
    req_gen: u32,
    device_max: PcieSpeed,
    upstream_raw: u32,
    upstream_port: Option<UpstreamPortId>,
    get_upstream_tls: impl FnOnce() -> i32,
    mut set_upstream_tls: impl FnMut(u32) -> i32,
    mut pending_restore: Option<&mut PendingLegacyPcieRestore>,
    rollback_on_shortfall: bool,
    io: &mut R,
    mut delay_us: impl FnMut(u32),
) -> Result<Option<(PcieSpeed, PcieSpeed, PcieSpeed)>, LegacyBifError> {
    flush_pending_restore(
        &mut pending_restore,
        io,
        upstream_port,
        &mut set_upstream_tls,
        &mut delay_us,
    )?;
    let Some(requested) = PcieSpeed::from_u32(req_gen) else {
        return Ok(None);
    };
    if requested < PcieSpeed::Gen2 {
        return Ok(None);
    }
    let upstream_max = resolve_upstream_max_speed(upstream_raw, device_max);
    let effective = requested.min(device_max).min(upstream_max);
    if effective < PcieSpeed::Gen2 {
        return Ok(None);
    }
    let bif = PcieBifState::new(device_max);
    let before = poll_settled_link_speed(io, &mut delay_us).map_err(LegacyBifError::primary)?;
    if before >= effective {
        return Ok(Some((before, effective, before)));
    }
    let mut upstream_tls = UpstreamTlsState::raise(
        effective,
        upstream_raw,
        upstream_port,
        pending_restore.is_some(),
        get_upstream_tls,
        &mut set_upstream_tls,
    )
    .map_err(LegacyBifError::primary)?;
    match bif.retrain_to_effective_speed_deferred(
        io,
        before,
        effective,
        rollback_on_shortfall,
        &mut delay_us,
    ) {
        Ok((before, after)) => Ok(Some((before, effective, after))),
        Err((status, endpoint_rollback)) => {
            let mut cleanup_status = None;
            // Restore both saved targets (bridge TLS + endpoint LCS2) independently before
            // requesting a single recovery retrain and waiting for training to settle.
            upstream_tls.restore(&mut set_upstream_tls, &mut cleanup_status);
            upstream_tls.record_pending(pending_restore.as_deref_mut());
            if let Some((orig_lcs2, retrain_triggered)) = endpoint_rollback {
                if let Err(err) = PcieBifState::rollback_endpoint_target(
                    io,
                    orig_lcs2,
                    before,
                    retrain_triggered,
                    true,
                    &mut delay_us,
                ) {
                    update_cleanup_err(&mut cleanup_status, err);
                    if let Some(pending) = pending_restore {
                        pending.xve_lcs2 = pending.xve_lcs2.or(Some(orig_lcs2));
                        if retrain_triggered {
                            pending.generic_retrain_to =
                                pending.generic_retrain_to.or(Some(before));
                        }
                    }
                }
            }
            Err(LegacyBifError {
                status,
                cleanup_status,
            })
        }
    }
}

/// A completed config-mirror retrain: the negotiated speeds and the endpoint
/// target word (`NV_XVE_LINK_CONTROL_STATUS_2`) the retrain replaced, kept for
/// a following PEX fallback rollback.
struct RetrainOutcome {
    before: PcieSpeed,
    after: PcieSpeed,
}

/// Outcome of a failed config-mirror retrain, distinguishing a clean endpoint
/// rollback from a failed endpoint target, rollback-strobe, or upstream
/// restoration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RetrainFailure {
    /// The endpoint target was restored and no rollback strobe failed.
    /// `mutated` is true when the helper wrote an endpoint target or issued a
    /// retrain strobe before this result; a pre-write failure (entry status or
    /// saved-target read, forward target write) carries `false`.
    Clean { status: NvStatus, mutated: bool },
    /// Restoring the endpoint target or issuing the rollback retrain strobe
    /// failed after the retrain error.
    Rollback {
        retrain: NvStatus,
        rollback: NvStatus,
        saved_lcs2: Option<u32>,
    },
    /// Restoring the upstream bridge TLS failed before the endpoint recovery
    /// strobe; the saved endpoint target was still attempted.
    UpstreamRestore {
        retrain: NvStatus,
        errno: i32,
        saved_lcs2: Option<u32>,
    },
}

impl RetrainFailure {
    /// The original retrain error, preserved when rollback also failed.
    fn retrain(self) -> NvStatus {
        match self {
            Self::Clean { status, .. }
            | Self::Rollback {
                retrain: status, ..
            }
            | Self::UpstreamRestore {
                retrain: status, ..
            } => status,
        }
    }
}

/// Writes the saved endpoint target word without triggering a retrain,
/// preserving RW1C status bits through the register helper.
fn write_endpoint_target<R: RegisterIo>(io: &mut R, saved_lcs2: u32) -> Result<(), NvStatus> {
    write_xve_link_ctrl2(io, saved_lcs2)
}

/// Reads a BAR0 register and returns `fault` on a PRI-error or bus-loss word.
#[inline]
fn read_bar0_or<R: RegisterIo>(io: &mut R, offset: u32, fault: NvStatus) -> Result<u32, NvStatus> {
    let val = io.read32(offset)?;
    if super::bar0_poll::is_pri_fault_word(val) {
        return Err(fault);
    }
    Ok(val)
}

#[inline]
fn read_valid_bar0<R: RegisterIo>(io: &mut R, offset: u32) -> Result<u32, NvStatus> {
    read_bar0_or(io, offset, NvStatus(0x56))
}

/// [`read_valid_bar0`] for the PEX paths, which report a fault word as
/// `GPU_IS_LOST` to keep it distinct from an invalid speed encoding (`0x56`).
#[inline]
fn read_bar0_or_gpu_lost<R: RegisterIo>(io: &mut R, offset: u32) -> Result<u32, NvStatus> {
    read_bar0_or(io, offset, super::stage::GPU_IS_LOST)
}

fn update_reg_saved<R: RegisterIo>(
    io: &mut R,
    offset: u32,
    clear: u32,
    set: u32,
    saved: &mut Option<u32>,
) -> Result<u32, NvStatus> {
    let old = read_valid_bar0(io, offset)?;
    let new = (old & !clear) | set;
    if new != old {
        io.write32(offset, new)?;
        if saved.is_none() {
            *saved = Some(old);
        }
    }
    Ok(new)
}

fn update_cleanup_err(first_err: &mut Option<NvStatus>, status: NvStatus) {
    if first_err.is_none() {
        *first_err = Some(status);
    }
}

/// Waits for `NV_XP_PL_LINK_CONFIG_0` directives (`[4:0]`) to go idle, refreshes the
/// current register value, applies `(cur & !clear_mask) | set_bits`, and writes it
/// (unless `skip_if_unchanged` is true and the value is already equal).
///
/// Every production write to `NV_XP_PL_LINK_CONFIG_0` routes through this helper so no
/// call site can clobber an active directive or overwrite unrelated bits with a stale snapshot.
fn write_xp_cfg0_rmw_idle<R: RegisterIo>(
    io: &mut R,
    clear_mask: u32,
    set_bits: u32,
    skip_if_unchanged: bool,
    delay_us: &mut impl FnMut(u32),
) -> Result<(u32, u32), NvStatus> {
    let cur = poll_xp_link_config_idle(io, delay_us)?;
    let desired = (cur & !clear_mask) | set_bits;
    if !skip_if_unchanged || desired != cur {
        io.write32(NV_XP_PL_LINK_CONFIG_0, desired)?;
    }
    Ok((cur, desired))
}

/// Restores rate bits `[19:18]` and original lane-width bits `[22:20]` once `NV_XP_PL_LINK_CONFIG_0`
/// is idle (`[4:0] == 0`), returning timeout if another directive remains active.
fn restore_xp_cfg0_rate_idle<R: RegisterIo>(
    io: &mut R,
    rate: PcieSpeed,
    orig_width_bits: u32,
    delay_us: &mut impl FnMut(u32),
) -> Result<(), NvStatus> {
    let _ = write_xp_cfg0_rmw_idle(
        io,
        0x007c_0000,
        pascal_link_rate_bits(rate) | (orig_width_bits & 0x0070_0000),
        true,
        delay_us,
    )?;
    Ok(())
}

/// Pascal `NV_XP_PL_LINK_CONFIG_0_MAX_LINK_RATE` (`[19:18]`): `0 = 8.0 GT/s (Gen3)`,
/// `1 = 5.0 GT/s (Gen2)`, `2 = 2.5 GT/s (Gen1)` (observed directly on GP104 pre/post DEVINIT
/// and matching `_nv017105rm` `gv100_link.rs`).
#[inline]
const fn pascal_link_rate_bits(speed: PcieSpeed) -> u32 {
    match speed {
        PcieSpeed::Gen3 | PcieSpeed::Gen4 | PcieSpeed::Gen5 => 0x0000_0000,
        PcieSpeed::Gen2 => 0x0004_0000,
        PcieSpeed::Gen1 => 0x0008_0000,
    }
}

/// Pascal `NV_XP_PL_LINK_CONFIG_0_TARGET_TX_WIDTH` (`[22:20]`, `_nv017105rm`).
#[inline]
const fn pascal_lane_width_bits(lanes: u8) -> u32 {
    match lanes {
        1 => 0x0070_0000,
        2 => 0x0060_0000,
        4 => 0x0050_0000,
        8 => 0x0040_0000,
        _ => 0,
    }
}

/// Pre-GSP Maxwell/Pascal `OBJBIF` HAL chip profile (`_nv005948rm` / `_nv005949rm`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LegacyBifChip {
    /// `GM107–GM108`: `+0x2b8 = _nv017281rm`, `+0x4f0 = _nv017590rm` (`0x4`), `+0x330 = _nv017286rm` (`0x13`).
    Gm107ToGm108,
    /// `GM200–GM206`: `+0x2b8 = _nv017281rm`, `+0x4f0 = _nv017590rm` (`0x4`), `+0x330 = _nv017287rm` (`0x11b`).
    Gm200ToGm206,
    /// `GP100`: `+0x2b8 = _nv017282rm`, `+0x4f0 = _nv017590rm` (`0x8`), `+0x330 = _nv017287rm` (`0x11b`).
    Gp100,
    /// `GP102–GP104`: `+0x2b8 = _nv017282rm`, `+0x4f0 = _nv017590rm` (`0x2`), `+0x330 = _nv017287rm` (`0x11b`).
    Gp102ToGp104,
    /// `GP106`: `+0x2b8 = _nv017282rm`, `+0x4f0 = _nv017589rm` (no-op), `+0x330 = _nv017287rm` (`0x11b`).
    Gp106,
    /// `GP107–GP108`: `+0x2b8 = _nv017282rm`, `+0x4f0 = _nv017589rm` (no-op), `+0x330 = _nv017284rm` (stub).
    Gp107ToGp108,
}

impl LegacyBifChip {
    /// Maps a pre-GSP Maxwell/Pascal `ChipId` onto its stock `OBJBIF` HAL profile (`None` for Kepler).
    pub const fn from_chip_id(chip: crate::gpu::legacy_hal::chip::ChipId) -> Option<Self> {
        use crate::gpu::legacy_hal::chip::ChipId;
        match chip {
            ChipId::Gk104 | ChipId::Gk106 | ChipId::Gk107 => None,
            ChipId::Gm107 | ChipId::Gm108 => Some(Self::Gm107ToGm108),
            ChipId::Gm200 | ChipId::Gm204 | ChipId::Gm206 => Some(Self::Gm200ToGm206),
            ChipId::Gp100 => Some(Self::Gp100),
            ChipId::Gp102 | ChipId::Gp104 => Some(Self::Gp102ToGp104),
            ChipId::Gp106 => Some(Self::Gp106),
            ChipId::Gp107 | ChipId::Gp108 => Some(Self::Gp107ToGp108),
        }
    }

    /// True for Pascal GP10x profiles (the boards where the config-mirror retrain
    /// can leave the link at its boot generation and the PEX command is needed).
    pub const fn is_pascal(self) -> bool {
        !matches!(self, Self::Gm107ToGm108 | Self::Gm200ToGm206)
    }

    const fn clears_8c300_bit4(self) -> bool {
        !matches!(self, Self::Gm107ToGm108 | Self::Gm200ToGm206)
    }

    const fn r8b940_cya_bits(self) -> Option<u32> {
        match self {
            Self::Gm107ToGm108 | Self::Gm200ToGm206 => Some(0x4),
            Self::Gp100 => Some(0x8),
            Self::Gp102ToGp104 => Some(0x2),
            Self::Gp106 | Self::Gp107ToGp108 => None,
        }
    }

    /// Stock `580.178.04` `OBJBIF+0x330` value written to `NV_XVE_PRIV_MISC_2` (`0x88484`).
    pub const fn priv_misc_2_value(self) -> Option<u32> {
        match self {
            Self::Gm107ToGm108 => Some(0x13),
            Self::Gm200ToGm206 | Self::Gp100 | Self::Gp102ToGp104 | Self::Gp106 => Some(0x11b),
            Self::Gp107ToGp108 => None,
        }
    }
}

/// Unrecovered temporary PCIe control baselines left behind when a legacy BIF
/// link-speed transition fails during post-training/post-failure cleanup.
/// Plain BAR0 prerequisite registers whose original values can be saved into
/// [`PendingLegacyPcieRestore`] if inline rollback fails.
const PENDING_PREREQ_REGS: [u32; 9] = [
    NV_XP_CYA_8C300,
    NV_THERM_PCIE_GEN_CTRL,
    NV_XVE_PRIV_MISC_1,
    NV_XP_PL_CYA_0,
    NV_XP_PL_CYA_1,
    NV_XP_CYA_8B940,
    NV_XP_CYA_8C384,
    NV_XVE_PRIV_XV_708,
    NV_XVE_PRIV_MISC_2,
];

/// Identity of the PCIe upstream bridge/root port whose Target Link Speed was modified,
/// ensuring deferred cross-binding restoration only ever writes back to the original port.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UpstreamPortId {
    pub bdf_key: u64,
    pub vid_did: u32,
    pub dsn: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PendingLegacyPcieRestore {
    /// Saved `NV_XP_DL_MGR_0` (`0x8b8c0`) value if its restore write failed.
    pub xp_dl_mgr_0: Option<u32>,
    /// Saved `NV_XVE_PRIV_XV_0` (`0x88150`) value (`[8:7]` mask) if its restore failed.
    pub xve_priv_xv_0: Option<u32>,
    /// Saved `NV_XVE_LINK_CONTROL_STATUS` ASPM bits (`[1:0]`) if restore failed.
    pub xve_aspm: Option<u8>,
    /// Saved `NV_XVE_LINK_CONTROL_STATUS_2` value if its restore failed.
    pub xve_lcs2: Option<u32>,
    /// Saved `NV_XVE_DEVICE_CONTROL_STATUS` value if its restore failed.
    pub xve_dev_ctrl: Option<u32>,
    /// Saved upstream bridge Target Link Speed (`1..=15`) if its restore failed.
    pub upstream_tls: Option<u8>,
    /// Identity of the original upstream bridge/root port for `upstream_tls`.
    pub upstream_port: Option<UpstreamPortId>,
    /// Original link speed to retrain (or restore `CFG0` rate bits) back to when recovery
    /// could not complete inline.
    pub recovery_retrain_to: Option<PcieSpeed>,
    /// Original `NV_XP_PL_LINK_CONFIG_0` width bits (`[22:20]`) saved alongside
    /// `recovery_retrain_to` so deferred recovery restores the pre-mutation width field.
    pub recovery_cfg0_width: Option<u32>,
    /// Original `NV_XP_PL_LINK_CONFIG_0` rate bits (`[19:18]`) saved when prerequisite
    /// rollback could not restore `CFG0` because a directive was still busy.
    pub prereq_cfg0_rate: Option<u32>,
    /// Original link speed to retrain back to via generic `PCI_EXP_LNKCTL` retrain when
    /// `apply_pcie_gen_override_with_upstream_and_pending` could not finish rollback inline.
    pub generic_retrain_to: Option<PcieSpeed>,
    /// Bitmask of entries in `prereq_vals` (`PENDING_PREREQ_REGS`) awaiting restore.
    pub prereq_mask: u16,
    /// Saved original values indexed by [`PENDING_PREREQ_REGS`].
    pub prereq_vals: [u32; 9],
    /// Pascal PEX link-training fallback is part of this obligation (deferred PEX
    /// idle confirmation, control-hold cleanup, or PEX baseline recovery).
    pub pex_fallback: bool,
    /// The PEX helper left the XVE link-speed control hold bit pending.
    pub pex_hold_written: bool,
    /// Qualifies `recovery_retrain_to`: the failed attempt wrote no endpoint target
    /// (with or without `pex_fallback`), so only link controls were held. Deferred
    /// recovery still tries the baseline, but completes at whatever speed a finished
    /// retrain settles at.
    pub hold_only: bool,
}

impl PendingLegacyPcieRestore {
    /// True when every saved endpoint fields obligation (including the
    /// CFG0/rate recovery records) is clear, ignoring the upstream TLS pair.
    #[inline]
    const fn endpoint_fields_clear(&self) -> bool {
        self.xp_dl_mgr_0.is_none()
            && self.xve_priv_xv_0.is_none()
            && self.xve_aspm.is_none()
            && self.xve_lcs2.is_none()
            && self.xve_dev_ctrl.is_none()
            && self.recovery_retrain_to.is_none()
            && self.recovery_cfg0_width.is_none()
            && self.prereq_cfg0_rate.is_none()
            && self.generic_retrain_to.is_none()
            && self.prereq_mask == 0
    }

    #[inline]
    const fn endpoint_is_empty(&self) -> bool {
        self.endpoint_fields_clear() && !self.pex_fallback && !self.pex_hold_written
    }

    /// Returns true when every field except the PEX flags is clear.
    #[inline]
    const fn all_but_pex_clear(&self) -> bool {
        self.endpoint_fields_clear() && self.upstream_tls.is_none() && !self.pex_hold_written
    }

    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.upstream_tls.is_none() && self.endpoint_is_empty()
    }

    /// Returns `true` when the only remaining restoration obligation is the upstream
    /// bridge `Target Link Speed` (no endpoint BAR0 state remains pending).
    #[inline]
    pub const fn is_upstream_only(&self) -> bool {
        self.upstream_tls.is_some() && self.endpoint_is_empty()
    }

    /// Strips all endpoint-specific BAR0 baselines while keeping any pending upstream
    /// bridge restoration (`upstream_tls` + `upstream_port`). Used when a verified
    /// replacement GPU is probed under the same upstream bridge.
    #[inline]
    pub const fn upstream_only(&self) -> Self {
        Self {
            xp_dl_mgr_0: None,
            xve_priv_xv_0: None,
            xve_aspm: None,
            xve_lcs2: None,
            xve_dev_ctrl: None,
            upstream_tls: self.upstream_tls,
            upstream_port: self.upstream_port,
            recovery_retrain_to: None,
            recovery_cfg0_width: None,
            prereq_cfg0_rate: None,
            generic_retrain_to: None,
            prereq_mask: 0,
            prereq_vals: [0; 9],
            pex_fallback: false,
            pex_hold_written: false,
            hold_only: false,
        }
    }

    /// Records a failed plain-BAR0 prerequisite register rollback without overwriting an
    /// earlier saved baseline for the same register.
    pub fn record_prereq_reg(&mut self, reg: u32, val: u32) {
        let mut i = 0;
        while i < PENDING_PREREQ_REGS.len() {
            if PENDING_PREREQ_REGS[i] == reg {
                let bit = 1u16 << i;
                if (self.prereq_mask & bit) == 0 {
                    self.prereq_mask |= bit;
                    self.prereq_vals[i] = val;
                }
                return;
            }
            i += 1;
        }
    }

    /// Records an upstream bridge `(tls, port)` baseline as an inseparable pair when no
    /// earlier upstream TLS baseline is already pending.
    fn record_upstream_tls(&mut self, tls: Option<u8>, port: Option<UpstreamPortId>) {
        if self.upstream_tls.is_none() {
            self.upstream_tls = tls;
            self.upstream_port = port;
        }
    }

    /// Merges any newly unrecovered fields from `newer` into `self` without overwriting
    /// earlier saved baselines already present in `self`.
    pub fn merge_from(&mut self, newer: &Self) {
        if self.xp_dl_mgr_0.is_none() {
            self.xp_dl_mgr_0 = newer.xp_dl_mgr_0;
        }
        if self.xve_priv_xv_0.is_none() {
            self.xve_priv_xv_0 = newer.xve_priv_xv_0;
        }
        if self.xve_aspm.is_none() {
            self.xve_aspm = newer.xve_aspm;
        }
        if self.xve_lcs2.is_none() {
            self.xve_lcs2 = newer.xve_lcs2;
        }
        if self.xve_dev_ctrl.is_none() {
            self.xve_dev_ctrl = newer.xve_dev_ctrl;
        }
        self.record_upstream_tls(newer.upstream_tls, newer.upstream_port);
        if self.recovery_retrain_to.is_none() {
            self.recovery_retrain_to = newer.recovery_retrain_to;
            self.hold_only = newer.hold_only;
        }
        if self.recovery_cfg0_width.is_none() {
            self.recovery_cfg0_width = newer.recovery_cfg0_width;
        }
        if self.prereq_cfg0_rate.is_none() {
            self.prereq_cfg0_rate = newer.prereq_cfg0_rate;
        }
        if self.generic_retrain_to.is_none() {
            self.generic_retrain_to = newer.generic_retrain_to;
        }
        self.pex_fallback |= newer.pex_fallback;
        self.pex_hold_written |= newer.pex_hold_written;
        let mut i = 0;
        while i < PENDING_PREREQ_REGS.len() {
            let bit = 1u16 << i;
            if (self.prereq_mask & bit) == 0 && (newer.prereq_mask & bit) != 0 {
                self.prereq_mask |= bit;
                self.prereq_vals[i] = newer.prereq_vals[i];
            }
            i += 1;
        }
    }

    /// Attempts to restore all pending legacy PCIe baselines (including ASPM, prerequisite
    /// registers, upstream bridge TLS, and any skipped partial-promotion recovery retrain or
    /// `CFG0` rate-bit fixup). Clears each item only after verified restoration and returns
    /// `Ok(())` only when `self.is_empty()`.
    #[inline(never)]
    pub fn try_restore_with_upstream<R: RegisterIo>(
        &mut self,
        io: &mut R,
        current_upstream_port: Option<UpstreamPortId>,
        mut set_upstream_tls: impl FnMut(u32) -> i32,
        mut delay_us: impl FnMut(u32),
    ) -> Result<(), NvStatus> {
        let mut last_err: Option<NvStatus> = None;
        if self.pex_fallback {
            if let Err(err) = confirm_pex_idle(io) {
                update_cleanup_err(&mut last_err, err);
                return Err(last_err.unwrap_or(err));
            }
        }
        if self.pex_hold_written {
            match clear_known_pending_link_speed_control_hold(io) {
                Ok(()) => self.pex_hold_written = false,
                Err(err) => {
                    update_cleanup_err(&mut last_err, err);
                    return Err(last_err.unwrap_or(err));
                }
            }
        } else if self.pex_fallback {
            if let Err(err) = clear_pending_link_speed_control_hold(io) {
                self.pex_hold_written = true;
                update_cleanup_err(&mut last_err, err);
            }
        }
        if let Some(orig_8b8c0) = self.xp_dl_mgr_0 {
            match io.write32(NV_XP_DL_MGR_0, orig_8b8c0) {
                Ok(()) => {
                    self.xp_dl_mgr_0 = None;
                    // A restored original word with the bit-2 hold clear also
                    // resolves a pending PEX hold obligation. A word that still
                    // has bit 2 set keeps the hold obligation pending.
                    if (orig_8b8c0 & 4) == 0 {
                        self.pex_hold_written = false;
                    }
                }
                Err(err) => update_cleanup_err(&mut last_err, err),
            }
        }
        if let Some(orig_88150) = self.xve_priv_xv_0 {
            match read_valid_bar0(io, NV_XVE_PRIV_XV_0) {
                Ok(cur_88150) => {
                    let restored = (cur_88150 & !0x180) | (orig_88150 & 0x180);
                    if restored == cur_88150 {
                        self.xve_priv_xv_0 = None;
                    } else {
                        match io.write32(NV_XVE_PRIV_XV_0, restored) {
                            Ok(()) => self.xve_priv_xv_0 = None,
                            Err(err) => update_cleanup_err(&mut last_err, err),
                        }
                    }
                }
                Err(err) => update_cleanup_err(&mut last_err, err),
            }
        }
        if let Some(orig_aspm) = self.xve_aspm {
            let aspm_bits = u32::from(orig_aspm) & LINK_CTRL_ASPM_MASK;
            match read_valid_bar0(io, NV_XVE_LINK_CONTROL_STATUS) {
                Ok(cur_lcs) => {
                    if (cur_lcs & LINK_CTRL_ASPM_MASK) == aspm_bits {
                        self.xve_aspm = None;
                    } else {
                        match write_xve_link_ctrl(io, (cur_lcs & !LINK_CTRL_ASPM_MASK) | aspm_bits)
                        {
                            Ok(()) => self.xve_aspm = None,
                            Err(err) => update_cleanup_err(&mut last_err, err),
                        }
                    }
                }
                Err(err) => update_cleanup_err(&mut last_err, err),
            }
        }
        if let Some(prev_tls) = self.upstream_tls {
            let port_matches = matches!(
                (self.upstream_port, current_upstream_port),
                (Some(saved), Some(cur)) if saved == cur
            );
            if port_matches && set_upstream_tls(u32::from(prev_tls)) == 0 {
                self.upstream_tls = None;
                self.upstream_port = None;
            } else {
                update_cleanup_err(&mut last_err, NvStatus(0x56));
            }
        }
        fn restore_xve_field<R: RegisterIo>(
            io: &mut R,
            reg: u32,
            mask: u32,
            saved: &mut Option<u32>,
            write_fn: fn(&mut R, u32) -> Result<(), NvStatus>,
            last_err: &mut Option<NvStatus>,
        ) {
            if let Some(orig) = *saved {
                let target_bits = orig & mask;
                match read_valid_bar0(io, reg) {
                    Ok(cur) => {
                        if (cur & mask) == target_bits {
                            *saved = None;
                        } else {
                            match write_fn(io, (cur & !mask) | target_bits) {
                                Ok(()) => *saved = None,
                                Err(err) => update_cleanup_err(last_err, err),
                            }
                        }
                    }
                    Err(err) => update_cleanup_err(last_err, err),
                }
            }
        }
        restore_xve_field(
            io,
            NV_XVE_LINK_CONTROL_STATUS_2,
            0xf,
            &mut self.xve_lcs2,
            write_xve_link_ctrl2,
            &mut last_err,
        );
        restore_xve_field(
            io,
            NV_XVE_DEVICE_CONTROL_STATUS,
            0x100,
            &mut self.xve_dev_ctrl,
            write_xve_dev_ctrl,
            &mut last_err,
        );
        let mut i = 0;
        while i < PENDING_PREREQ_REGS.len() {
            let bit = 1u16 << i;
            if (self.prereq_mask & bit) != 0 {
                match io.write32(PENDING_PREREQ_REGS[i], self.prereq_vals[i]) {
                    Ok(()) => {
                        self.prereq_mask &= !bit;
                        self.prereq_vals[i] = 0;
                    }
                    Err(err) => update_cleanup_err(&mut last_err, err),
                }
            }
            i += 1;
        }
        if self.xp_dl_mgr_0.is_none()
            && self.xve_priv_xv_0.is_none()
            && self.xve_aspm.is_none()
            && self.upstream_tls.is_none()
            && self.xve_lcs2.is_none()
            && self.xve_dev_ctrl.is_none()
            && self.prereq_mask == 0
        {
            if let Some(target_before) = self.recovery_retrain_to {
                if let Err(err) =
                    retry_recovery_retrain_to_before(io, target_before, self, &mut delay_us)
                {
                    update_cleanup_err(&mut last_err, err);
                }
            }
            if self.recovery_retrain_to.is_none() {
                if let Some(orig_rate_bits) = self.prereq_cfg0_rate {
                    match write_xp_cfg0_rmw_idle(
                        io,
                        0x000c_0000,
                        orig_rate_bits & 0x000c_0000,
                        true,
                        &mut delay_us,
                    ) {
                        Ok(_) => self.prereq_cfg0_rate = None,
                        Err(err) => update_cleanup_err(&mut last_err, err),
                    }
                }
                if let Some(target_before) = self.generic_retrain_to {
                    match poll_settled_link_speed(io, &mut delay_us) {
                        Ok(cur) if cur == target_before => {
                            self.generic_retrain_to = None;
                        }
                        Ok(_) => {
                            let target_bits = (target_before as u32) & 0xf;
                            let orig_lcs2 = read_valid_bar0(io, NV_XVE_LINK_CONTROL_STATUS_2);
                            let temp_lcs2 = match orig_lcs2 {
                                Ok(lcs2) if (lcs2 & 0xf) != target_bits => {
                                    let patched = (lcs2 & !0xf) | target_bits;
                                    match write_xve_link_ctrl2(io, patched) {
                                        Ok(()) => Ok(Some(lcs2)),
                                        Err(err) => Err(err),
                                    }
                                }
                                Ok(_) => Ok(None),
                                Err(err) => Err(err),
                            };
                            match temp_lcs2 {
                                Ok(saved_lcs2) => {
                                    let retrain_res = PcieBifState::wait_for_link_training_clear(
                                        io,
                                        &mut delay_us,
                                    )
                                    .and_then(|cur_lcs| {
                                        PcieBifState::strobe_retrain_and_wait_settled(
                                            io,
                                            cur_lcs,
                                            None,
                                            &mut delay_us,
                                        )
                                    });
                                    if let Some(restore_lcs2) = saved_lcs2 {
                                        if let Err(err) = write_xve_link_ctrl2(io, restore_lcs2) {
                                            if self.xve_lcs2.is_none() {
                                                self.xve_lcs2 = Some(restore_lcs2);
                                            }
                                            update_cleanup_err(&mut last_err, err);
                                        }
                                    }
                                    match retrain_res {
                                        Ok(Some(after)) if after == target_before => {
                                            self.generic_retrain_to = None;
                                        }
                                        Ok(Some(_)) => {
                                            update_cleanup_err(&mut last_err, NvStatus(0x65));
                                        }
                                        Ok(None) => {
                                            update_cleanup_err(&mut last_err, NvStatus(0x56));
                                        }
                                        Err(err) => update_cleanup_err(&mut last_err, err),
                                    }
                                }
                                Err(err) => update_cleanup_err(&mut last_err, err),
                            }
                        }
                        Err(err) => update_cleanup_err(&mut last_err, err),
                    }
                }
            }
        }
        if self.pex_fallback && self.all_but_pex_clear() {
            self.pex_fallback = false;
        }
        if self.is_empty() {
            Ok(())
        } else {
            Err(last_err.unwrap_or(NvStatus(0x56)))
        }
    }

    /// Convenience wrapper for callers without an upstream bridge TLS setter.
    pub fn try_restore<R: RegisterIo>(
        &mut self,
        io: &mut R,
        delay_us: impl FnMut(u32),
    ) -> Result<(), NvStatus> {
        self.try_restore_with_upstream(io, None, |_| -19, delay_us)
    }
}

/// Temporary ASPM, `NV_XVE_PRIV_XV_0` (`0x88150`), and `NV_XP_DL_MGR_0` (`0x8b8c0`)
/// overrides held across a Pascal XP link-speed change or deferred recovery retrain.
struct TempXpControls {
    orig_aspm: u32,
    wrote_aspm: bool,
    orig_88150: u32,
    wrote_88150: bool,
    orig_8b8c0: u32,
    wrote_8b8c0: bool,
}

impl TempXpControls {
    /// Disables endpoint ASPM (`LINK_CTRL_ASPM_MASK`) from the snapshotted baselines.
    fn disable_aspm<R: RegisterIo>(
        io: &mut R,
        lcs: u32,
        orig_88150: u32,
        orig_8b8c0: u32,
    ) -> Result<Self, NvStatus> {
        let orig_aspm = lcs & LINK_CTRL_ASPM_MASK;
        let mut wrote_aspm = false;
        if orig_aspm != 0 {
            write_xve_link_ctrl(io, lcs & !LINK_CTRL_ASPM_MASK)?;
            wrote_aspm = true;
        }
        Ok(Self {
            orig_aspm,
            wrote_aspm,
            orig_88150,
            wrote_88150: false,
            orig_8b8c0,
            wrote_8b8c0: false,
        })
    }

    /// Sets `_nv017318rm` (`0x88150 |= 0x180`) and `NV_XP_DL_MGR_0` (`0x8b8c0 |= 0x4`).
    fn enable_xp_overrides<R: RegisterIo>(&mut self, io: &mut R) -> Result<(), NvStatus> {
        if (self.orig_88150 & 0x180) != 0x180 {
            io.write32(NV_XVE_PRIV_XV_0, self.orig_88150 | 0x180)?;
            self.wrote_88150 = true;
        }
        if (self.orig_8b8c0 & 0x4) == 0 {
            io.write32(NV_XP_DL_MGR_0, self.orig_8b8c0 | 0x4)?;
            self.wrote_8b8c0 = true;
        }
        Ok(())
    }

    /// Restores `0x8b8c0`, `0x88150[8:7]`, and ASPM in reverse order, recording any
    /// unrecovered baselines into `pending_restore`. Returns true only when this call
    /// successfully wrote the original `0x8b8c0` word, which also clears a PEX
    /// link-speed-control hold bit left set by a failed helper restore.
    fn restore<R: RegisterIo>(
        &self,
        io: &mut R,
        cleanup_err: &mut Option<NvStatus>,
        mut pending_restore: Option<&mut PendingLegacyPcieRestore>,
    ) -> bool {
        let mut restored_8b8c0 = false;
        if self.wrote_8b8c0 {
            if let Err(err) = io.write32(NV_XP_DL_MGR_0, self.orig_8b8c0) {
                update_cleanup_err(cleanup_err, err);
                if let Some(pending) = pending_restore.as_deref_mut() {
                    pending.xp_dl_mgr_0 = pending.xp_dl_mgr_0.or(Some(self.orig_8b8c0));
                }
            } else {
                restored_8b8c0 = (self.orig_8b8c0 & 4) == 0;
            }
        }
        if self.wrote_88150 {
            match read_valid_bar0(io, NV_XVE_PRIV_XV_0) {
                Ok(cur_88150) => {
                    let restored = (cur_88150 & !0x180) | (self.orig_88150 & 0x180);
                    if restored != cur_88150 {
                        if let Err(err) = io.write32(NV_XVE_PRIV_XV_0, restored) {
                            update_cleanup_err(cleanup_err, err);
                            if let Some(pending) = pending_restore.as_deref_mut() {
                                pending.xve_priv_xv_0 =
                                    pending.xve_priv_xv_0.or(Some(self.orig_88150));
                            }
                        }
                    }
                }
                Err(err) => {
                    update_cleanup_err(cleanup_err, err);
                    if let Some(pending) = pending_restore.as_deref_mut() {
                        pending.xve_priv_xv_0 = pending.xve_priv_xv_0.or(Some(self.orig_88150));
                    }
                }
            }
        }
        if self.wrote_aspm {
            match read_valid_bar0(io, NV_XVE_LINK_CONTROL_STATUS) {
                Ok(cur_lcs) => {
                    if let Err(err) =
                        write_xve_link_ctrl(io, (cur_lcs & !LINK_CTRL_ASPM_MASK) | self.orig_aspm)
                    {
                        update_cleanup_err(cleanup_err, err);
                        if let Some(pending) = pending_restore {
                            pending.xve_aspm = pending.xve_aspm.or(Some(self.orig_aspm as u8));
                        }
                    }
                }
                Err(err) => {
                    update_cleanup_err(cleanup_err, err);
                    if let Some(pending) = pending_restore {
                        pending.xve_aspm = pending.xve_aspm.or(Some(self.orig_aspm as u8));
                    }
                }
            }
        }
        restored_8b8c0
    }

    /// Records the temporary-control restore obligations without writing any
    /// register. Used when a PEX command may still be busy, so writing XP
    /// controls now could race the in-flight command.
    fn record_pending(&self, pending: &mut PendingLegacyPcieRestore) {
        if self.wrote_8b8c0 {
            pending.xp_dl_mgr_0 = pending.xp_dl_mgr_0.or(Some(self.orig_8b8c0));
        }
        if self.wrote_88150 {
            pending.xve_priv_xv_0 = pending.xve_priv_xv_0.or(Some(self.orig_88150));
        }
        if self.wrote_aspm {
            pending.xve_aspm = pending.xve_aspm.or(Some(self.orig_aspm as u8));
        }
    }
}

/// Retries the same link-change command through the bounded `_nv017105` PEX
/// sequence after a clean config-mirror shortfall. Returns the observed speed
/// (after confirming the PEX command is idle) and whether the control-word hold
/// restore was left pending.
fn retry_link_speed_with_pex<R: RegisterIo>(
    io: &mut R,
    target: PcieSpeed,
    delay_us: &mut impl FnMut(u32),
) -> (Result<PcieSpeed, NvStatus>, bool) {
    let bif = PcieBifState::new(PcieSpeed::Gen3);
    let (result, hold_pending) = bif.force_link_speed_with_pex_tracked(io, target, delay_us);
    let result = result.and_then(|observed| {
        confirm_pex_idle(io)?;
        Ok(observed)
    });
    (result, hold_pending)
}

/// Retries a skipped partial-promotion recovery retrain back to `target_before` after the
/// outer rollback restored endpoint LCS2. Clears `pending.recovery_retrain_to` only once the
/// link settles at `target_before` (or, for `pending.hold_only`, completes at any settled
/// speed) and `NV_XP_PL_LINK_CONFIG_0` is restored; any register
/// cleanup failure during the retry is recorded back into `pending`.
#[inline(never)]
fn retry_recovery_retrain_to_before<R: RegisterIo>(
    io: &mut R,
    target_before: PcieSpeed,
    pending: &mut PendingLegacyPcieRestore,
    mut delay_us: &mut impl FnMut(u32),
) -> Result<(), NvStatus> {
    let (cur, cfg0) = poll_consistent_speed_and_idle_cfg0(io, delay_us)?;
    let orig_width_bits = pending.recovery_cfg0_width.unwrap_or(cfg0 & 0x0070_0000);
    if cur == target_before {
        let want_rate = pascal_link_rate_bits(target_before);
        if (cfg0 & 0x000c_0000) != want_rate || (cfg0 & 0x0070_0000) != orig_width_bits {
            restore_xp_cfg0_rate_idle(io, target_before, orig_width_bits, delay_us)?;
        }
        pending.recovery_retrain_to = None;
        pending.recovery_cfg0_width = None;
        pending.hold_only = false;
        return Ok(());
    }
    let lcs = read_valid_bar0(io, NV_XVE_LINK_CONTROL_STATUS)?;
    let orig_8b8c0 = read_valid_bar0(io, NV_XP_DL_MGR_0)?;
    let orig_88150 = read_valid_bar0(io, NV_XVE_PRIV_XV_0)?;
    let mut temp_xp = TempXpControls::disable_aspm(io, lcs, orig_88150, orig_8b8c0)?;
    let mut pex_attempted = false;
    let res = (|| -> Result<(), NvStatus> {
        temp_xp.enable_xp_overrides(io)?;
        let cfg0 = read_valid_bar0(io, NV_XP_PL_LINK_CONFIG_0)?;
        let orig_width_bits = pending.recovery_cfg0_width.unwrap_or(cfg0 & 0x0070_0000);
        let recovered = run_pascal_xp_link_change_attempts(
            io,
            target_before,
            orig_width_bits,
            1,
            None,
            delay_us,
        )?;
        restore_xp_cfg0_rate_idle(io, recovered, orig_width_bits, delay_us)?;
        if recovered == target_before {
            return Ok(());
        }
        // Recovery retries the same link-change command through the bounded
        // PEX sequence after a clean mirror shortfall (settled below the
        // baseline) or an ineffective downward mirror attempt that started
        // above the baseline and did not overshoot its starting speed (for
        // example, left the link unchanged after a late PEX completion). A
        // genuine overshoot or an unrelated mirror error is not retried.
        let mirror_shortfall = recovered < target_before;
        let incomplete_downward_mirror =
            cur > target_before && recovered > target_before && recovered <= cur;
        if !pending.pex_fallback || !(mirror_shortfall || incomplete_downward_mirror) {
            // Without a written endpoint target the completed retrain leaves no
            // register to restore: accept the settled speed (stock divergence SD-3320).
            return if pending.hold_only {
                Ok(())
            } else {
                Err(NvStatus(0x65))
            };
        }
        pex_attempted = true;
        let (pex_result, hold_pending) =
            retry_link_speed_with_pex(io, target_before, &mut delay_us);
        pending.pex_hold_written |= hold_pending;
        let observed = pex_result?;
        restore_xp_cfg0_rate_idle(io, observed, orig_width_bits, delay_us)?;
        if observed != target_before && !pending.hold_only {
            return Err(NvStatus(0x65));
        }
        Ok(())
    })();
    if pex_attempted {
        temp_xp.wrote_8b8c0 = true;
    }
    let pex_busy = pex_attempted && confirm_pex_idle(io).is_err();
    let mut cleanup_err: Option<NvStatus> = None;
    let mut temp_restored_hold = false;
    if pex_busy {
        // Do not write XP controls while a PEX command may still be active;
        // defer the restore obligations to the next open.
        temp_xp.record_pending(pending);
    } else {
        temp_restored_hold = temp_xp.restore(io, &mut cleanup_err, Some(pending));
    }
    if temp_restored_hold {
        pending.pex_hold_written = false;
    }
    if res.is_ok() {
        pending.recovery_retrain_to = None;
        pending.recovery_cfg0_width = None;
        pending.hold_only = false;
    }
    match (res, cleanup_err) {
        (Ok(()), None) => Ok(()),
        (Err(err), _) => Err(err),
        (Ok(()), Some(err)) => Err(err),
    }
}

/// Error returned by legacy Maxwell/Pascal BIF link-speed initialization, preserving any
/// secondary cleanup failure alongside the primary training/setup error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LegacyBifError {
    pub status: NvStatus,
    pub cleanup_status: Option<NvStatus>,
}

impl LegacyBifError {
    #[inline]
    const fn primary(status: NvStatus) -> Self {
        Self {
            status,
            cleanup_status: None,
        }
    }
}

/// Resolves the maximum supported PCIe generation for pre-GSP Maxwell/Pascal
/// from `_nv017281rm` hardware straps (`0x88610`, `0x8c1c0[23:20]`)
/// clamped by the upstream root port / bridge `PCI_EXP_LNKCAP`.
pub fn resolve_legacy_bif_max_speed<R: RegisterIo>(
    io: &mut R,
    upstream_raw: u32,
) -> Result<PcieSpeed, NvStatus> {
    let r88610 = read_valid_bar0(io, NV_XVE_PRIV_XV_BLKCG2_PCIE)?;
    let mut gen2_ok = (r88610 & 0x1) != 0;
    let mut gen3_ok = ((r88610 >> 12) & 0x1) != 0;
    if (read_valid_bar0(io, NV_FUSE_OPT_PCIE_GEN3_DISABLE)? & 0x1) != 0 {
        gen3_ok = false;
    }

    let cap_8c1c0 = (read_valid_bar0(io, NV_XP_PL_CYA_0)? >> 20) & 0xf;
    match cap_8c1c0 {
        0 => {}
        1 => {
            gen3_ok = false;
        }
        _ => {
            gen2_ok = false;
            gen3_ok = false;
        }
    }

    let hw_max = if gen3_ok {
        PcieSpeed::Gen3
    } else if gen2_ok {
        PcieSpeed::Gen2
    } else {
        PcieSpeed::Gen1
    };
    Ok(hw_max.min(resolve_upstream_max_speed(upstream_raw, hw_max)))
}

fn poll_link_training_clear<R: RegisterIo>(
    io: &mut R,
    delay_us: &mut impl FnMut(u32),
    step_us: u32,
) -> Result<u32, NvStatus> {
    for _ in 0..200 {
        let st = read_valid_bar0(io, NV_XVE_LINK_CONTROL_STATUS)?;
        if (st & LINK_STATUS_TRAINING_BIT) == 0 {
            return Ok(st);
        }
        delay_us(step_us);
    }
    Err(NvStatus(0x65))
}

fn poll_settled_link_speed<R: RegisterIo>(
    io: &mut R,
    delay_us: &mut impl FnMut(u32),
) -> Result<PcieSpeed, NvStatus> {
    let st = poll_link_training_clear(io, delay_us, 250)?;
    PcieSpeed::from_raw(((st >> 16) & 0xf) as u8).ok_or(NvStatus(0x56))
}

fn poll_xp_link_config_idle<R: RegisterIo>(
    io: &mut R,
    delay_us: &mut impl FnMut(u32),
) -> Result<u32, NvStatus> {
    for _ in 0..200 {
        let val = io.read32(NV_XP_PL_LINK_CONFIG_0)?;
        if !super::bar0_poll::is_pri_fault_word(val) && (val & 0x1f) == 0 {
            return Ok(val);
        }
        delay_us(250);
    }
    Err(NvStatus(0x65))
}

fn poll_consistent_speed_and_idle_cfg0<R: RegisterIo>(
    io: &mut R,
    delay_us: &mut impl FnMut(u32),
) -> Result<(PcieSpeed, u32), NvStatus> {
    for _ in 0..3 {
        let cfg0_pre = read_valid_bar0(io, NV_XP_PL_LINK_CONFIG_0)?;
        if (cfg0_pre & 0x1f) != 0 {
            let _ = poll_xp_link_config_idle(io, delay_us)?;
        }
        let speed = poll_settled_link_speed(io, delay_us)?;
        let cfg0 = read_valid_bar0(io, NV_XP_PL_LINK_CONFIG_0)?;
        if (cfg0 & 0x1f) == 0 {
            return Ok((speed, cfg0));
        }
    }
    Err(NvStatus(0x65))
}

fn latch_xp_link_config_0<R: RegisterIo>(
    io: &mut R,
    clear_mask: u32,
    set_bits: u32,
    delay_us: &mut impl FnMut(u32),
) -> Result<(), NvStatus> {
    for _ in 0..20 {
        let (_, expected) = write_xp_cfg0_rmw_idle(io, clear_mask, set_bits, false, delay_us)?;
        if read_valid_bar0(io, NV_XP_PL_LINK_CONFIG_0)? == expected {
            return Ok(());
        }
        delay_us(50);
    }
    Err(NvStatus(0x65))
}

/// Composes `NV_XP_PL_LINK_CONFIG_0` for `(target, width_bits)`, latches it, and triggers
/// up to `attempts` XP link-change directives, returning the settled link speed on the
/// final attempt (or `Ok(target)` as soon as `target` is reached).
fn run_pascal_xp_link_change_attempts<R: RegisterIo>(
    io: &mut R,
    target: PcieSpeed,
    width_bits: u32,
    attempts: usize,
    programmed_cfg0_width: Option<&mut Option<u32>>,
    delay_us: &mut impl FnMut(u32),
) -> Result<PcieSpeed, NvStatus> {
    let cfg0_base = poll_xp_link_config_idle(io, delay_us)?;
    if let Some(slot) = programmed_cfg0_width {
        *slot = Some(cfg0_base & 0x0070_0000);
    }
    let rate_and_width = pascal_link_rate_bits(target) | (width_bits & 0x0070_0000);
    latch_xp_link_config_0(io, 0x007c_0000, rate_and_width, delay_us)?;

    let mut last_after = target;
    for attempt in 0..attempts {
        let (settled, _) = poll_consistent_speed_and_idle_cfg0(io, delay_us)?;
        if settled == target {
            return Ok(target);
        }
        let _ = write_xp_cfg0_rmw_idle(io, 0x007c_000f, rate_and_width | 0x1, false, delay_us)?;
        poll_xp_link_config_idle(io, delay_us)?;
        last_after = poll_settled_link_speed(io, delay_us)?;
        if last_after == target {
            return Ok(last_after);
        }
        if attempt + 1 < attempts {
            delay_us(1_000);
        }
    }
    Ok(last_after)
}

struct XpLinkChangeError {
    error: LegacyBifError,
    promoted: bool,
    /// PEX command was still busy when the attempt failed; every saved-target
    /// restore (upstream TLS, endpoint target, prerequisites) is deferred and
    /// recorded in pending state instead of writing while PEX is active.
    pex_busy: bool,
}

#[allow(clippy::too_many_arguments)]
fn trigger_pascal_xp_link_change<R: RegisterIo>(
    io: &mut R,
    before: PcieSpeed,
    target: PcieSpeed,
    upstream_tls: &mut UpstreamTlsState,
    set_upstream_tls: &mut impl FnMut(u32) -> i32,
    saved_lcs2: Option<u32>,
    mut pending_restore: Option<&mut PendingLegacyPcieRestore>,
    pex_fallback: bool,
    mut delay_us: &mut impl FnMut(u32),
) -> Result<(PcieSpeed, PcieSpeed), XpLinkChangeError> {
    let fail_primary = |status| XpLinkChangeError {
        error: LegacyBifError::primary(status),
        promoted: false,
        pex_busy: false,
    };
    // Snapshot all control baselines after ensuring any in-flight link training has settled
    // before modifying ASPM, `0x88150` (`_nv017318rm`), or `0x8b8c0` so any read/timeout error
    // exits cleanly without leaving temporary overrides behind, while preserving the caller's
    // settled `before` speed as the recovery baseline.
    let lcs = poll_link_training_clear(io, delay_us, 250).map_err(fail_primary)?;
    let orig_8b8c0 = read_valid_bar0(io, NV_XP_DL_MGR_0).map_err(fail_primary)?;
    let orig_88150 = read_valid_bar0(io, NV_XVE_PRIV_XV_0).map_err(fail_primary)?;

    let lanes = ((lcs >> 20) & 0x3f) as u8;
    let mut temp_xp =
        TempXpControls::disable_aspm(io, lcs, orig_88150, orig_8b8c0).map_err(fail_primary)?;
    let mut programmed_cfg0_width: Option<u32> = None;

    let mut pex_attempted = false;
    let mut pex_hold_pending = false;
    let res = (|| -> Result<(PcieSpeed, PcieSpeed), NvStatus> {
        // `_nv017318rm` (`OBJBIF+0x528`) sets ASPM disable bits `0x180` in `0x88150`
        // for the link speed transition; `_nv017323rm` (`OBJBIF+0x530`) restores `[8:7]`.
        temp_xp.enable_xp_overrides(io)?;
        let after = run_pascal_xp_link_change_attempts(
            io,
            target,
            pascal_lane_width_bits(lanes),
            11,
            Some(&mut programmed_cfg0_width),
            delay_us,
        )?;
        if after >= target {
            return Ok((before, after));
        }
        if pex_fallback {
            // The config-mirror retrain settled below the requested generation.
            // Retry the same link-change command through the bounded `_nv017105`
            // sequence; a completed shortfall is returned as the observed speed
            // instead of being rolled back, unless the link ended up slower than
            // it started: that takes the rollback to `before` below.
            pex_attempted = true;
            let (pex_result, hold_pending) = retry_link_speed_with_pex(io, target, &mut delay_us);
            pex_hold_pending = hold_pending;
            let observed = pex_result?;
            if observed >= before {
                return Ok((before, observed));
            }
        }
        Err(NvStatus(0xffff))
    })();

    if pex_attempted {
        // The PEX helper writes the control word and may clear NV_XP_DL_MGR_0
        // bit 2 (including when the pre-attempt word had it set), so make the
        // temporary-control restore obligation unconditional for this attempt.
        temp_xp.wrote_8b8c0 = true;
    }
    let mut cleanup_err: Option<NvStatus> = None;
    let mut skipped_recovery_target: Option<PcieSpeed> = None;
    let mut pex_busy_status: Option<NvStatus> = None;
    if res.is_err() {
        if pex_attempted {
            if let Err(status) = confirm_pex_idle(io) {
                // A still-busy PEX command blocks every saved-target restore. Defer
                // upstream TLS, endpoint target, CFG0 rate, and prerequisite writes
                // to pending state so a later open can restore them after idle.
                pex_busy_status = Some(status);
                update_cleanup_err(&mut cleanup_err, status);
                skipped_recovery_target = Some(before);
            }
        }
    }
    if res.is_err() && pex_busy_status.is_none() {
        // Restore upstream bridge TLS before any recovery retrain back to `before`.
        // Track inner TLS failure separately because the outer rollback path retries
        // `upstream_tls.restore`; a recovered retry must not leave a stale `cleanup_status`.
        let mut inner_tls_err: Option<NvStatus> = None;
        upstream_tls.restore(set_upstream_tls, &mut inner_tls_err);
        let mut recovery_hold_ready = true;
        if pex_attempted {
            // The PEX helper restored the control word with the bit-2 hold clear;
            // the inline partial-promotion recovery retrain needs the XP hold
            // active, so re-assert it (and keep it in temp_xp's restore path).
            match io.write32(NV_XP_DL_MGR_0, temp_xp.orig_8b8c0 | 4) {
                Ok(()) => temp_xp.wrote_8b8c0 = true,
                Err(err) => {
                    update_cleanup_err(&mut cleanup_err, err);
                    skipped_recovery_target = Some(before);
                    recovery_hold_ready = false;
                }
            }
        }
        if recovery_hold_ready && let Some(orig_width_bits) = programmed_cfg0_width {
            match poll_xp_link_config_idle(io, delay_us)
                .and_then(|_| poll_settled_link_speed(io, delay_us))
            {
                Ok(settled_rate) => {
                    if settled_rate != before {
                        // Partial promotion (e.g. Gen1 -> Gen2 when requesting Gen3): restore
                        // endpoint LCS2 and, only if LCS2 restoration succeeded, trigger a
                        // recovery XP link change back to `before` while ASPM-disable /
                        // `0x88150` / `0x8b8c0` are still active so link speed, CFG0, LCS2,
                        // and upstream TLS stay coherent.
                        let mut lcs2_restored = true;
                        if let Some(orig_lcs2) = saved_lcs2 {
                            if let Err(err) = write_xve_link_ctrl2(io, orig_lcs2) {
                                update_cleanup_err(&mut cleanup_err, err);
                                skipped_recovery_target = Some(before);
                                lcs2_restored = false;
                            }
                        }
                        if lcs2_restored {
                            let recover = (|| -> Result<(), NvStatus> {
                                let recovered = run_pascal_xp_link_change_attempts(
                                    io,
                                    before,
                                    orig_width_bits,
                                    1,
                                    None,
                                    delay_us,
                                )?;
                                restore_xp_cfg0_rate_idle(
                                    io,
                                    recovered,
                                    orig_width_bits,
                                    delay_us,
                                )?;
                                if recovered != before {
                                    return Err(NvStatus(0x65));
                                }
                                Ok(())
                            })();
                            if let Err(err) = recover {
                                update_cleanup_err(&mut cleanup_err, err);
                                skipped_recovery_target = Some(before);
                            }
                        } else if let Err(err) =
                            restore_xp_cfg0_rate_idle(io, settled_rate, orig_width_bits, delay_us)
                        {
                            update_cleanup_err(&mut cleanup_err, err);
                            skipped_recovery_target = Some(before);
                        }
                    } else if let Err(err) =
                        restore_xp_cfg0_rate_idle(io, settled_rate, orig_width_bits, delay_us)
                    {
                        update_cleanup_err(&mut cleanup_err, err);
                        skipped_recovery_target = Some(before);
                    }
                }
                Err(err) => {
                    update_cleanup_err(&mut cleanup_err, err);
                    skipped_recovery_target = Some(before);
                }
            }
        }
    }
    let pex_busy = pex_busy_status.is_some();
    let mut temp_restored_hold = false;
    if pex_busy {
        // A still-busy PEX command makes XP control writes unsafe; record the
        // temporary-control restore obligations instead of writing them now.
        if let Some(pending) = pending_restore.as_deref_mut() {
            temp_xp.record_pending(pending);
        }
    } else {
        temp_restored_hold = temp_xp.restore(io, &mut cleanup_err, pending_restore.as_deref_mut());
    }
    if pex_hold_pending && temp_restored_hold {
        // Temporary-control cleanup wrote the original 0x8b8c0 word, which clears
        // the hold bit the PEX helper failed to restore.
        pex_hold_pending = false;
    }
    if let Some(target_before) = skipped_recovery_target {
        if let Some(pending) = pending_restore.as_deref_mut() {
            if pending.recovery_retrain_to.is_none() {
                pending.recovery_retrain_to = Some(target_before);
                pending.hold_only = saved_lcs2.is_none();
            }
            if let Some(orig_width_bits) = programmed_cfg0_width {
                pending.recovery_cfg0_width = pending.recovery_cfg0_width.or(Some(orig_width_bits));
            }
            // The deferred retrain may need the PEX retry even when this attempt
            // failed in the mirror path before reaching it.
            pending.pex_fallback |= pex_fallback;
        }
    }
    if pex_attempted {
        if let Some(pending) = pending_restore {
            if pex_hold_pending {
                pending.pex_hold_written = true;
            }
            if pex_hold_pending || !pending.is_empty() {
                pending.pex_fallback = true;
            }
        }
    }

    match (res, cleanup_err) {
        (Err(status), mut cleanup_status) => {
            if pex_busy_status.is_some() {
                cleanup_status = Some(cleanup_status.unwrap_or(status));
            } else if pex_hold_pending && cleanup_status.is_none() {
                cleanup_status = Some(status);
            }
            Err(XpLinkChangeError {
                error: LegacyBifError {
                    status,
                    cleanup_status,
                },
                promoted: false,
                pex_busy: pex_busy_status.is_some(),
            })
        }
        (Ok(_), Some(err)) => Err(XpLinkChangeError {
            error: LegacyBifError {
                status: err,
                cleanup_status: Some(err),
            },
            promoted: true,
            pex_busy: false,
        }),
        (Ok(pair), None) => Ok(pair),
    }
}

/// Applies stock 580.178.04 Maxwell/Pascal BIF link-speed initialization
/// (`_nv017632rm`: `_nv017282rm`/`_nv017281rm` + `_nv017786rm`, `_nv017590rm`,
/// `_nv017286rm`, Extended Tag Enable, and `_nv017105rm` `NV_XP_PL_LINK_CONFIG_0`
/// link training up to `min(hw_cap, upstream_max)`).
///
/// Returns `Ok(None)` if `target < Gen2`, `Ok(Some((before, target, after)))` when setup
/// and any required training/restoration succeeded, or `Err(LegacyBifError)` if setup,
/// training, or temporary-control restoration failed.
pub fn apply_legacy_bif_link_speed_with_upstream<R: RegisterIo>(
    chip: LegacyBifChip,
    upstream_raw: u32,
    get_upstream_tls: impl FnOnce() -> i32,
    set_upstream_tls: impl FnMut(u32) -> i32,
    io: &mut R,
    delay_us: impl FnMut(u32),
) -> Result<Option<(PcieSpeed, PcieSpeed, PcieSpeed)>, LegacyBifError> {
    apply_legacy_bif_link_speed_with_upstream_and_pending(
        chip,
        upstream_raw,
        None,
        get_upstream_tls,
        set_upstream_tls,
        None,
        io,
        delay_us,
    )
}

/// Like [`apply_legacy_bif_link_speed_with_upstream`], but also flushes any previously
/// unrecovered temporary PCIe control baselines before proceeding and records any newly
/// unrecovered baselines in `pending_restore` so subsequent opens cannot bypass cleanup.
#[allow(clippy::too_many_arguments)]
pub fn apply_legacy_bif_link_speed_with_upstream_and_pending<R: RegisterIo>(
    chip: LegacyBifChip,
    upstream_raw: u32,
    upstream_port: Option<UpstreamPortId>,
    get_upstream_tls: impl FnOnce() -> i32,
    set_upstream_tls: impl FnMut(u32) -> i32,
    pending_restore: Option<&mut PendingLegacyPcieRestore>,
    io: &mut R,
    delay_us: impl FnMut(u32),
) -> Result<Option<(PcieSpeed, PcieSpeed, PcieSpeed)>, LegacyBifError> {
    apply_legacy_bif_link_speed_with_upstream_and_pending_pex(
        chip,
        upstream_raw,
        upstream_port,
        get_upstream_tls,
        set_upstream_tls,
        pending_restore,
        false,
        io,
        delay_us,
    )
}

/// Like [`apply_legacy_bif_link_speed_with_upstream_and_pending`], with an explicit Pascal
/// retry flag for the automatic `force_pcie_gen=0` Maxwell/Pascal path. When
/// `pex_fallback` is set and the config-mirror retrain settles below the resolved target,
/// the same link-change command is retried through the bounded `_nv017105` sequence
/// before treating training as failed.
#[allow(clippy::too_many_arguments)]
pub fn apply_legacy_bif_link_speed_with_upstream_and_pending_pex<R: RegisterIo>(
    chip: LegacyBifChip,
    upstream_raw: u32,
    upstream_port: Option<UpstreamPortId>,
    get_upstream_tls: impl FnOnce() -> i32,
    set_upstream_tls: impl FnMut(u32) -> i32,
    pending_restore: Option<&mut PendingLegacyPcieRestore>,
    pex_fallback: bool,
    io: &mut R,
    delay_us: impl FnMut(u32),
) -> Result<Option<(PcieSpeed, PcieSpeed, PcieSpeed)>, LegacyBifError> {
    apply_legacy_bif_link_speed_inner(
        chip,
        None,
        upstream_raw,
        upstream_port,
        get_upstream_tls,
        set_upstream_tls,
        pending_restore,
        pex_fallback,
        io,
        delay_us,
    )
}

/// Applies the opt-in `force_pcie_gen` / `force_pcie_gen_map` override on Maxwell/Pascal
/// through the stock `580.178.04` XP BIF state machine, keeping `req_gen < 2` untouched.
///
/// Returns `Ok(None)` if `req_gen < 2` or the resolved target is below `Gen2`,
/// `Ok(Some((before, target, before)))` without touching link-mode registers when already
/// at or above the capped `target`, or `Err(LegacyBifError)` preserving primary and cleanup
/// error statuses.
pub fn apply_legacy_bif_pcie_gen_override_with_upstream<R: RegisterIo>(
    chip: LegacyBifChip,
    req_gen: u32,
    upstream_raw: u32,
    get_upstream_tls: impl FnOnce() -> i32,
    set_upstream_tls: impl FnMut(u32) -> i32,
    io: &mut R,
    delay_us: impl FnMut(u32),
) -> Result<Option<(PcieSpeed, PcieSpeed, PcieSpeed)>, LegacyBifError> {
    apply_legacy_bif_pcie_gen_override_with_upstream_and_pending(
        chip,
        req_gen,
        upstream_raw,
        None,
        get_upstream_tls,
        set_upstream_tls,
        None,
        io,
        delay_us,
    )
}

fn flush_pending_restore<R: RegisterIo>(
    pending_restore: &mut Option<&mut PendingLegacyPcieRestore>,
    io: &mut R,
    current_upstream_port: Option<UpstreamPortId>,
    set_upstream_tls: &mut impl FnMut(u32) -> i32,
    delay_us: &mut impl FnMut(u32),
) -> Result<(), LegacyBifError> {
    if let Some(pending) = pending_restore.as_deref_mut() {
        if !pending.is_empty() {
            if let Err(err) = pending.try_restore_with_upstream(
                io,
                current_upstream_port,
                set_upstream_tls,
                delay_us,
            ) {
                return Err(LegacyBifError {
                    status: err,
                    cleanup_status: Some(err),
                });
            }
        }
    }
    Ok(())
}

/// Like [`apply_legacy_bif_pcie_gen_override_with_upstream`], but also restores any
/// previously unrecovered temporary PCIe control baselines before returning early or
/// proceeding, and records any newly unrecovered `NV_XP_DL_MGR_0` / `NV_XVE_PRIV_XV_0` /
/// upstream bridge TLS baselines in `pending_restore` so subsequent opens cannot bypass
/// cleanup failures.
#[allow(clippy::too_many_arguments)]
pub fn apply_legacy_bif_pcie_gen_override_with_upstream_and_pending<R: RegisterIo>(
    chip: LegacyBifChip,
    req_gen: u32,
    upstream_raw: u32,
    upstream_port: Option<UpstreamPortId>,
    get_upstream_tls: impl FnOnce() -> i32,
    set_upstream_tls: impl FnMut(u32) -> i32,
    pending_restore: Option<&mut PendingLegacyPcieRestore>,
    io: &mut R,
    delay_us: impl FnMut(u32),
) -> Result<Option<(PcieSpeed, PcieSpeed, PcieSpeed)>, LegacyBifError> {
    apply_legacy_bif_pcie_gen_override_with_upstream_and_pending_pex(
        chip,
        req_gen,
        upstream_raw,
        upstream_port,
        get_upstream_tls,
        set_upstream_tls,
        pending_restore,
        false,
        io,
        delay_us,
    )
}

/// Like [`apply_legacy_bif_pcie_gen_override_with_upstream`], with an explicit Pascal
/// retry flag. When `pex_fallback` is set and the config-mirror retrain settles below the
/// requested generation, the same link-change command is retried through the bounded
/// `_nv017105` sequence before treating the retrain as failed; a completed shortfall is
/// returned as the observed generation and PEX cleanup obligations are recorded in
/// `pending_restore`.
#[allow(clippy::too_many_arguments)]
pub fn apply_legacy_bif_pcie_gen_override_with_upstream_and_pending_pex<R: RegisterIo>(
    chip: LegacyBifChip,
    req_gen: u32,
    upstream_raw: u32,
    upstream_port: Option<UpstreamPortId>,
    get_upstream_tls: impl FnOnce() -> i32,
    mut set_upstream_tls: impl FnMut(u32) -> i32,
    mut pending_restore: Option<&mut PendingLegacyPcieRestore>,
    pex_fallback: bool,
    io: &mut R,
    mut delay_us: impl FnMut(u32),
) -> Result<Option<(PcieSpeed, PcieSpeed, PcieSpeed)>, LegacyBifError> {
    flush_pending_restore(
        &mut pending_restore,
        io,
        upstream_port,
        &mut set_upstream_tls,
        &mut delay_us,
    )?;
    let Some(requested) = PcieSpeed::from_u32(req_gen) else {
        return Ok(None);
    };
    if requested < PcieSpeed::Gen2 {
        return Ok(None);
    }
    let cap = requested.min(PcieSpeed::Gen3);
    apply_legacy_bif_link_speed_inner(
        chip,
        Some(cap),
        upstream_raw,
        upstream_port,
        get_upstream_tls,
        set_upstream_tls,
        pending_restore,
        pex_fallback,
        io,
        delay_us,
    )
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn apply_legacy_bif_link_speed_inner<R: RegisterIo>(
    chip: LegacyBifChip,
    requested_cap: Option<PcieSpeed>,
    upstream_raw: u32,
    upstream_port: Option<UpstreamPortId>,
    get_upstream_tls: impl FnOnce() -> i32,
    mut set_upstream_tls: impl FnMut(u32) -> i32,
    mut pending_restore: Option<&mut PendingLegacyPcieRestore>,
    pex_fallback: bool,
    io: &mut R,
    mut delay_us: impl FnMut(u32),
) -> Result<Option<(PcieSpeed, PcieSpeed, PcieSpeed)>, LegacyBifError> {
    flush_pending_restore(
        &mut pending_restore,
        io,
        upstream_port,
        &mut set_upstream_tls,
        &mut delay_us,
    )?;
    let max_target =
        resolve_legacy_bif_max_speed(io, upstream_raw).map_err(LegacyBifError::primary)?;
    let target = match requested_cap {
        Some(cap) => max_target.min(cap),
        None => max_target,
    };
    if target < PcieSpeed::Gen2 {
        return Ok(None);
    }
    let (mut before, _) =
        poll_consistent_speed_and_idle_cfg0(io, &mut delay_us).map_err(LegacyBifError::primary)?;
    if requested_cap.is_some() && before >= target {
        return Ok(Some((before, target, before)));
    }
    let validated_upstream_tls =
        UpstreamTlsState::validate_prev(get_upstream_tls(), upstream_raw, upstream_port)
            .map_err(LegacyBifError::primary)?;

    let (mut s_8c300, mut s_2241c, mut s_8841c, mut s_lcs2, mut s_cya0) =
        (None, None, None, None, None);
    let (mut s_cya1, mut s_cfg0, mut s_8b940, mut s_8c384, mut s_88708) =
        (None, None, None, None, None);
    let (mut s_88484, mut s_88080, mut s_88150) = (None, None, None);

    let prereq_res = (|| -> Result<(), NvStatus> {
        // `_nv017282rm` (`GP100–GP108`, `GV100` HAL `+0x2b8`): clears `0x8c300` bit 4
        // and tail-calls `_nv017281rm`. `GM107–GM206` bind `_nv017281rm` directly.
        if chip.clears_8c300_bit4() {
            update_reg_saved(io, NV_XP_CYA_8C300, 0x10, 0, &mut s_8c300)?;
        }
        update_reg_saved(io, NV_THERM_PCIE_GEN_CTRL, 0, 0x81, &mut s_2241c)?;
        if target >= PcieSpeed::Gen3 {
            update_reg_saved(io, NV_XVE_PRIV_MISC_1, 0x4000_2000, 0, &mut s_8841c)?;
        } else {
            update_reg_saved(io, NV_XVE_PRIV_MISC_1, 0x2000, 0xc000_0000, &mut s_8841c)?;
        }
        let old_lcs2 = read_valid_bar0(io, NV_XVE_LINK_CONTROL_STATUS_2)?;
        let base_lcs2 = old_lcs2 & !LINK_STATUS2_RW1C_MASK;
        let new_lcs2 = (base_lcs2 & !0xf) | (target as u32);
        if new_lcs2 != base_lcs2 {
            write_xve_link_ctrl2(io, new_lcs2)?;
            if s_lcs2.is_none() {
                s_lcs2 = Some(base_lcs2);
            }
        }
        let cya0_target = ((target as u32) & 0xf) << 16;
        update_reg_saved(io, NV_XP_PL_CYA_0, 0x000f_0000, cya0_target, &mut s_cya0)?;
        // `_nv017281rm`: Gen3 clears `0x0080_0001` then calls `_nv017786rm` (`0x0070_0000`);
        // Gen2 (`!mode_b`) sets `0x0080_0000` (bit 23) and skips `_nv017786rm`.
        if target >= PcieSpeed::Gen3 {
            update_reg_saved(io, NV_XP_PL_CYA_1, 0x0080_0001, 0, &mut s_cya1)?;
            update_reg_saved(io, NV_XP_PL_CYA_1, 0x0070_0000, 0, &mut s_cya1)?;
        } else {
            update_reg_saved(io, NV_XP_PL_CYA_1, 0, 0x0080_0000, &mut s_cya1)?;
        }
        // Drain any in-flight CFG0 directive and refresh `(before, cfg0_old)` in a bounded
        // loop until `CFG0` remains idle after `poll_settled_link_speed`, guaranteeing
        // `before` and `cfg0_old` are mutually consistent.
        let (settled_before, cfg0_old) = poll_consistent_speed_and_idle_cfg0(io, &mut delay_us)?;
        before = settled_before;
        let before_rate_bits = pascal_link_rate_bits(before);
        if (cfg0_old & 0x000c_0000) != before_rate_bits {
            let (cur_before_write, desired) =
                write_xp_cfg0_rmw_idle(io, 0x000c_0000, before_rate_bits, true, &mut delay_us)?;
            if desired != cur_before_write {
                s_cfg0 = Some(cur_before_write);
            }
        }
        // Remainder of stock `_nv017632rm` (`bifStateLoad`) ahead of `_nv017756rm` -> `_nv017105rm`:
        //   * `+0x4f0` (`_nv017590rm` on `GM107–GM206` & `GP100–GP104`, no-op on `GP106–GP108`):
        //     `0x8b940[4:0] = chip_bits`, `0x8c384 |= 0xc000_0004`, `0x88708 |= 1`
        //   * `+0x330` (`_nv017286rm` `0x13` on `GM107–GM108`; `_nv017287rm` `0x11b` on
        //     `GM200–GM206`/`GP100–GP106`; untouched `_nv017284rm` stub on `GP107–GP108`)
        //   * `0x8807c & 0x20`: `0x88080 |= 0x100` (Extended Tag Field Enable; mask out RW1C
        //     PCIe Device Status bits `[19:16]` on both enable write and rollback restore)
        //   * `+0x4a0` (`_nv017290rm` `0x88150 |= 0x80`) + `+0x4a8` (`_nv017297rm` `0x88150 |= 0x100`)
        if let Some(cya_bits) = chip.r8b940_cya_bits() {
            update_reg_saved(io, NV_XP_CYA_8B940, 0x1f, cya_bits, &mut s_8b940)?;
            update_reg_saved(io, NV_XP_CYA_8C384, 0, 0xc000_0004, &mut s_8c384)?;
            update_reg_saved(io, NV_XVE_PRIV_XV_708, 0, 0x1, &mut s_88708)?;
        }
        if let Some(misc2) = chip.priv_misc_2_value() {
            update_reg_saved(io, NV_XVE_PRIV_MISC_2, u32::MAX, misc2, &mut s_88484)?;
        }
        let devcap = read_valid_bar0(io, NV_XVE_DEVICE_CAPABILITY)?;
        if (devcap & 0x20) != 0 {
            let cur = read_valid_bar0(io, NV_XVE_DEVICE_CONTROL_STATUS)?;
            if (cur & 0x100) == 0 {
                let base = cur & !DEV_STATUS_RW1C_MASK;
                write_xve_dev_ctrl(io, base | 0x100)?;
                s_88080 = Some(base);
            }
        }
        update_reg_saved(io, NV_XVE_PRIV_XV_0, 0, 0x180, &mut s_88150)?;
        Ok(())
    })();
    fn restore_prereq_reg<R: RegisterIo>(
        io: &mut R,
        reg: u32,
        saved: Option<u32>,
        cleanup_err: &mut Option<NvStatus>,
        pending: Option<&mut PendingLegacyPcieRestore>,
    ) {
        if let Some(orig) = saved {
            if let Err(err) = io.write32(reg, orig) {
                update_cleanup_err(cleanup_err, err);
                if let Some(p) = pending {
                    p.record_prereq_reg(reg, orig);
                }
            }
        }
    }
    macro_rules! rollback_prereqs {
        ($io:expr, $restore_cfg0:expr, $cleanup_err:expr, $pending:expr) => {{
            if let Some(orig_88150) = s_88150 {
                if let Err(err) = $io.write32(NV_XVE_PRIV_XV_0, orig_88150) {
                    update_cleanup_err($cleanup_err, err);
                    if let Some(p) = $pending.as_deref_mut() {
                        p.xve_priv_xv_0 = p.xve_priv_xv_0.or(Some(orig_88150));
                    }
                }
            }
            if let Some(orig_88080) = s_88080 {
                if let Err(err) = write_xve_dev_ctrl($io, orig_88080) {
                    update_cleanup_err($cleanup_err, err);
                    if let Some(p) = $pending.as_deref_mut() {
                        p.xve_dev_ctrl = p.xve_dev_ctrl.or(Some(orig_88080));
                    }
                }
            }
            restore_prereq_reg(
                $io,
                NV_XVE_PRIV_MISC_2,
                s_88484,
                $cleanup_err,
                $pending.as_deref_mut(),
            );
            restore_prereq_reg(
                $io,
                NV_XVE_PRIV_XV_708,
                s_88708,
                $cleanup_err,
                $pending.as_deref_mut(),
            );
            restore_prereq_reg(
                $io,
                NV_XP_CYA_8C384,
                s_8c384,
                $cleanup_err,
                $pending.as_deref_mut(),
            );
            restore_prereq_reg(
                $io,
                NV_XP_CYA_8B940,
                s_8b940,
                $cleanup_err,
                $pending.as_deref_mut(),
            );
            if $restore_cfg0 {
                if let Some(orig_cfg0) = s_cfg0 {
                    if let Err(err) = write_xp_cfg0_rmw_idle(
                        $io,
                        0x000c_0000,
                        orig_cfg0 & 0x000c_0000,
                        true,
                        &mut delay_us,
                    ) {
                        update_cleanup_err($cleanup_err, err);
                        if let Some(p) = $pending.as_deref_mut() {
                            p.prereq_cfg0_rate =
                                p.prereq_cfg0_rate.or(Some(orig_cfg0 & 0x000c_0000));
                        }
                    }
                }
            }
            restore_prereq_reg(
                $io,
                NV_XP_PL_CYA_1,
                s_cya1,
                $cleanup_err,
                $pending.as_deref_mut(),
            );
            restore_prereq_reg(
                $io,
                NV_XP_PL_CYA_0,
                s_cya0,
                $cleanup_err,
                $pending.as_deref_mut(),
            );
            if let Some(orig_lcs2) = s_lcs2 {
                if let Err(err) = write_xve_link_ctrl2($io, orig_lcs2) {
                    update_cleanup_err($cleanup_err, err);
                    if let Some(p) = $pending.as_deref_mut() {
                        p.xve_lcs2 = p.xve_lcs2.or(Some(orig_lcs2));
                    }
                }
            }
            restore_prereq_reg(
                $io,
                NV_XVE_PRIV_MISC_1,
                s_8841c,
                $cleanup_err,
                $pending.as_deref_mut(),
            );
            restore_prereq_reg(
                $io,
                NV_THERM_PCIE_GEN_CTRL,
                s_2241c,
                $cleanup_err,
                $pending.as_deref_mut(),
            );
            restore_prereq_reg(
                $io,
                NV_XP_CYA_8C300,
                s_8c300,
                $cleanup_err,
                $pending.as_deref_mut(),
            );
        }};
    }
    // Records every saved prerequisite baseline into pending state without writing
    // any target or prerequisite register (used when a still-busy PEX command defers
    // all restores to a later open).
    macro_rules! record_prereqs_pending {
        ($pending:expr) => {{
            if let Some(p) = $pending.as_deref_mut() {
                if let Some(v) = s_88150 {
                    p.xve_priv_xv_0 = p.xve_priv_xv_0.or(Some(v));
                }
                if let Some(v) = s_88080 {
                    p.xve_dev_ctrl = p.xve_dev_ctrl.or(Some(v));
                }
                if let Some(v) = s_88484 {
                    p.record_prereq_reg(NV_XVE_PRIV_MISC_2, v);
                }
                if let Some(v) = s_88708 {
                    p.record_prereq_reg(NV_XVE_PRIV_XV_708, v);
                }
                if let Some(v) = s_8c384 {
                    p.record_prereq_reg(NV_XP_CYA_8C384, v);
                }
                if let Some(v) = s_8b940 {
                    p.record_prereq_reg(NV_XP_CYA_8B940, v);
                }
                if let Some(v) = s_cfg0 {
                    // When recovery_retrain_to owns rate restoration, the
                    // deferred retrain normalizes the CFG0 rate bits; replaying
                    // this pre-normalization snapshot afterwards would undo it.
                    if p.recovery_retrain_to.is_none() {
                        p.prereq_cfg0_rate = p.prereq_cfg0_rate.or(Some(v & 0x000c_0000));
                    }
                }
                if let Some(v) = s_cya1 {
                    p.record_prereq_reg(NV_XP_PL_CYA_1, v);
                }
                if let Some(v) = s_cya0 {
                    p.record_prereq_reg(NV_XP_PL_CYA_0, v);
                }
                if let Some(v) = s_lcs2 {
                    p.xve_lcs2 = p.xve_lcs2.or(Some(v));
                }
                if let Some(v) = s_8841c {
                    p.record_prereq_reg(NV_XVE_PRIV_MISC_1, v);
                }
                if let Some(v) = s_2241c {
                    p.record_prereq_reg(NV_THERM_PCIE_GEN_CTRL, v);
                }
                if let Some(v) = s_8c300 {
                    p.record_prereq_reg(NV_XP_CYA_8C300, v);
                }
            }
        }};
    }
    if let Err(err) = prereq_res {
        let mut cleanup_status = None;
        rollback_prereqs!(io, true, &mut cleanup_status, pending_restore);
        return Err(LegacyBifError {
            status: err,
            cleanup_status,
        });
    }

    if before >= target {
        return Ok(Some((before, target, before)));
    }

    let mut upstream_tls = match UpstreamTlsState::raise_from_validated(
        target,
        validated_upstream_tls,
        upstream_port,
        pending_restore.is_some(),
        &mut set_upstream_tls,
    ) {
        Ok(state) => state,
        Err(status) => {
            let mut cleanup_status = None;
            rollback_prereqs!(io, true, &mut cleanup_status, pending_restore);
            return Err(LegacyBifError {
                status,
                cleanup_status,
            });
        }
    };

    match trigger_pascal_xp_link_change(
        io,
        before,
        target,
        &mut upstream_tls,
        &mut set_upstream_tls,
        s_lcs2,
        pending_restore.as_deref_mut(),
        pex_fallback,
        &mut delay_us,
    ) {
        Ok((b, after)) => Ok(Some((b, target, after))),
        Err(XpLinkChangeError {
            mut error,
            promoted,
            pex_busy,
        }) => {
            if pex_busy {
                // PEX is still busy: defer every saved-target restore (upstream TLS,
                // endpoint target, CFG0 rate, prerequisites) to a later open and only
                // record the obligations.
                upstream_tls.record_pending(pending_restore.as_deref_mut());
                record_prereqs_pending!(pending_restore);
                // Keep `recovery_retrain_to` and `recovery_cfg0_width` even when no
                // endpoint target was saved (`s_lcs2` None): the deferred baseline
                // recovery (`retry_recovery_retrain_to_before`) needs only those two
                // fields and does not read the saved endpoint target.
            } else if !promoted {
                let mut outer_only = None;
                upstream_tls.restore(&mut set_upstream_tls, &mut outer_only);
                upstream_tls.record_pending(pending_restore.as_deref_mut());
                // Preserve `cfg0`'s settled link-rate bits and idle directive rather than
                // restoring an arbitrary pre-existing rate mismatch (e.g. Gen3 over Gen1).
                rollback_prereqs!(io, false, &mut outer_only, pending_restore);
                let mut outer_cleanup = outer_only;
                if let Some(inner_err) = error.cleanup_status {
                    update_cleanup_err(&mut outer_cleanup, inner_err);
                }
                error.cleanup_status = outer_cleanup;
            }
            Err(error)
        }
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
    pub fn read_link_status(&self, io: &mut impl RegisterIo) -> Result<PcieLinkStatus, NvStatus> {
        let reg = read_valid_bar0(io, NV_XVE_LINK_CONTROL_STATUS)?;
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

    /// Programs target PCIe generation in `NV_XVE_LINK_CONTROL_STATUS_2` and triggers link retrain.
    pub fn set_target_speed(
        &self,
        io: &mut impl RegisterIo,
        target: PcieSpeed,
    ) -> Result<(), NvStatus> {
        if target > self.max_speed {
            return Err(NvStatus(0x1f)); // NV_ERR_INVALID_ARGUMENT
        }
        let cur2 = read_valid_bar0(io, NV_XVE_LINK_CONTROL_STATUS_2)?;
        let cur1 = read_valid_bar0(io, NV_XVE_LINK_CONTROL_STATUS)?;
        let next2 = (cur2 & !0xf) | (target as u32);
        write_xve_link_ctrl2(io, next2)?;
        write_xve_link_ctrl(io, cur1 | LINK_CTRL_RETRAIN_BIT)
    }

    fn wait_for_link_training_clear(
        io: &mut impl RegisterIo,
        delay_us: &mut impl FnMut(u32),
    ) -> Result<u32, NvStatus> {
        poll_link_training_clear(io, delay_us, 500)
    }

    fn strobe_retrain_and_wait_settled(
        io: &mut impl RegisterIo,
        cur1: u32,
        retrain_triggered: Option<&mut bool>,
        delay_us: &mut impl FnMut(u32),
    ) -> Result<Option<PcieSpeed>, NvStatus> {
        write_xve_link_ctrl(io, cur1 | LINK_CTRL_RETRAIN_BIT)?;
        if let Some(flag) = retrain_triggered {
            *flag = true;
        }
        // Allow hardware time to assert `LINK_STATUS_TRAINING_BIT` after the strobe so the
        // first status read cannot observe the pre-retrain speed before training begins.
        delay_us(500);
        let settled = Self::wait_for_link_training_clear(io, delay_us)?;
        Ok(PcieSpeed::from_raw(((settled >> 16) & 0xf) as u8))
    }

    /// Restores the endpoint's saved `NV_XVE_LINK_CONTROL_STATUS_2` target and, if a retrain had
    /// already been kicked off, waits for any in-flight training to clear before issuing a
    /// recovery retrain strobe (and when `wait_for_settle` is true, temporarily targets
    /// `orig_negotiated` if `orig_lcs2` had a higher TLS, verifies the link settles back to
    /// `orig_negotiated`, and then restores `orig_lcs2`).
    fn rollback_endpoint_target(
        io: &mut impl RegisterIo,
        orig_lcs2: u32,
        orig_negotiated: PcieSpeed,
        retrain_triggered: bool,
        wait_for_settle: bool,
        delay_us: &mut impl FnMut(u32),
    ) -> Result<(), NvStatus> {
        if retrain_triggered && wait_for_settle {
            let target_bits = (orig_negotiated as u32) & 0xf;
            let temp_lcs2 = (orig_lcs2 & !0xf) | target_bits;
            write_xve_link_ctrl2(io, temp_lcs2)?;
            // Do not issue a recovery retrain strobe while prior training is still active;
            // otherwise hardware can ignore the strobe and the post-strobe poll can mistake
            // completion of the original request for successful recovery.
            let retrain_res = Self::wait_for_link_training_clear(io, delay_us).and_then(|cur1| {
                let after = Self::strobe_retrain_and_wait_settled(io, cur1, None, delay_us)?
                    .ok_or(NvStatus(0x56))?;
                if after != orig_negotiated {
                    return Err(NvStatus(0x65));
                }
                Ok(())
            });
            let restore_res = if temp_lcs2 != orig_lcs2 {
                write_xve_link_ctrl2(io, orig_lcs2)
            } else {
                Ok(())
            };
            restore_res?;
            return retrain_res;
        }
        write_xve_link_ctrl2(io, orig_lcs2)?;
        if retrain_triggered {
            let st = read_valid_bar0(io, NV_XVE_LINK_CONTROL_STATUS)?;
            if (st & LINK_STATUS_TRAINING_BIT) != 0 {
                return Err(NvStatus(0x65));
            }
            write_xve_link_ctrl(io, st | LINK_CTRL_RETRAIN_BIT)?;
        }
        Ok(())
    }

    fn retrain_to_effective_speed_deferred(
        &self,
        io: &mut impl RegisterIo,
        before: PcieSpeed,
        effective: PcieSpeed,
        rollback_on_shortfall: bool,
        delay_us: &mut impl FnMut(u32),
    ) -> Result<(PcieSpeed, PcieSpeed), (NvStatus, Option<(u32, bool)>)> {
        let orig_lcs2 = read_valid_bar0(io, NV_XVE_LINK_CONTROL_STATUS_2).map_err(|e| (e, None))?
            & !LINK_STATUS2_RW1C_MASK;
        write_xve_link_ctrl2(io, (orig_lcs2 & !0xf) | (effective as u32)).map_err(|e| (e, None))?;
        let mut retrain_triggered = false;
        let res = (|| {
            // Wait for any unrelated in-flight training to clear before issuing the forward
            // retrain strobe so hardware does not ignore the strobe.
            let cur1 = Self::wait_for_link_training_clear(io, delay_us)?;
            let after = Self::strobe_retrain_and_wait_settled(
                io,
                cur1,
                Some(&mut retrain_triggered),
                delay_us,
            )?
            .ok_or(NvStatus(0x56))?;
            if rollback_on_shortfall && after < effective {
                return Err(NvStatus(0x65));
            }
            Ok((before, after))
        })();
        res.map_err(|e| (e, Some((orig_lcs2, retrain_triggered))))
    }

    fn retrain_to_effective_speed(
        &self,
        io: &mut impl RegisterIo,
        before: PcieSpeed,
        effective: PcieSpeed,
        mut delay_us: impl FnMut(u32),
    ) -> Result<(PcieSpeed, PcieSpeed), NvStatus> {
        match self.retrain_to_effective_speed_deferred(io, before, effective, false, &mut delay_us)
        {
            Ok(ok) => Ok(ok),
            Err((err, endpoint_rollback)) => {
                if let Some((orig_lcs2, retrain_triggered)) = endpoint_rollback {
                    // Once the target write succeeds, restore the original target on any
                    // subsequent error; issue a rollback retrain strobe only if restoring
                    // `orig_lcs2` succeeded and a retrain was already kicked off.
                    let _ = Self::rollback_endpoint_target(
                        io,
                        orig_lcs2,
                        before,
                        retrain_triggered,
                        false,
                        &mut delay_us,
                    );
                }
                Err(err)
            }
        }
    }

    fn read_settled_entry_speed(
        io: &mut impl RegisterIo,
        delay_us: &mut impl FnMut(u32),
    ) -> Result<PcieSpeed, (NvStatus, Option<PcieSpeed>)> {
        let lcs0 = read_valid_bar0(io, NV_XVE_LINK_CONTROL_STATUS).map_err(|st| (st, None))?;
        let entry_speed =
            PcieSpeed::from_raw(((lcs0 >> 16) & 0xf) as u8).unwrap_or(PcieSpeed::Gen1);
        if (lcs0 & LINK_STATUS_TRAINING_BIT) != 0 {
            // Never report a no-op match or mid-training baseline while an earlier
            // (e.g. rollback) retrain is still in flight: wait for training to settle
            // and decode the settled sample directly so training cannot restart
            // between the wait and a second status read.
            let settled = Self::wait_for_link_training_clear(io, delay_us)
                .map_err(|st| (st, Some(entry_speed)))?;
            Ok(PcieSpeed::from_raw(((settled >> 16) & 0xf) as u8).unwrap_or(PcieSpeed::Gen1))
        } else {
            Ok(entry_speed)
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
        mut delay_us: impl FnMut(u32),
    ) -> Result<(PcieSpeed, PcieSpeed), NvStatus> {
        let before = Self::read_settled_entry_speed(io, &mut delay_us).map_err(|(st, _)| st)?;
        let effective = requested.min(self.max_speed).min(upstream_max);
        if before >= effective {
            return Ok((before, before));
        }
        self.retrain_to_effective_speed(io, before, effective, delay_us)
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
        let cur = read_valid_bar0(io, NV_XVE_LINK_CONTROL_STATUS)?;
        write_xve_link_ctrl(io, (cur & !LINK_CTRL_ASPM_MASK) | bits)?;
        Ok(match bits {
            1 => AspmMode::L0s,
            2 => AspmMode::L1,
            3 => AspmMode::L0sL1,
            _ => AspmMode::Disabled,
        })
    }

    fn decode_link_status_pex(reg: u32) -> Result<PcieLinkStatus, NvStatus> {
        let width = ((reg >> 20) & 0x3f) as u8;
        let aspm = match (reg & LINK_CTRL_ASPM_MASK) as u8 {
            1 => AspmMode::L0s,
            2 => AspmMode::L1,
            3 => AspmMode::L0sL1,
            _ => AspmMode::Disabled,
        };
        let speed = Self::decode_settled_speed_pex(reg)?;
        Ok(PcieLinkStatus { speed, width, aspm })
    }

    /// Fallible speed decode for completed retrains and rollback verification:
    /// encoding 0 is not a valid link generation and must not be reported as Gen1.
    fn decode_settled_speed_pex(reg: u32) -> Result<PcieSpeed, NvStatus> {
        PcieSpeed::from_raw(((reg >> 16) & 0xf) as u8).ok_or(NvStatus(0x56))
    }

    fn read_link_status_pex(&self, io: &mut impl RegisterIo) -> Result<PcieLinkStatus, NvStatus> {
        let reg = read_bar0_or_gpu_lost(io, NV_XVE_LINK_CONTROL_STATUS)?;
        Self::decode_link_status_pex(reg)
    }

    /// Reads the settled link speed with strict speed decoding for completed
    /// PEX commands, rejecting invalid speed encoding 0 as `0x56`.
    ///
    /// Deliberately does not wait for `LINK_STATUS_TRAINING_BIT` to clear:
    /// this mirrors the stock `_nv017105` phase-3 sequence (`gv100_link.rs`),
    /// which samples the link speed immediately after PEX command-idle and
    /// never checks the training bit. PEX command-idle is the completion
    /// barrier on this path: callers take the returned observed speed as the
    /// completion sample (comparing it with the retained baseline in
    /// `recover_pending_pcie_baseline` or returning it as the override result
    /// in the legacy BIF override stage) and do not
    /// re-sample the link with a training-clear wait. No hardware evidence
    /// exists that Pascal reports PEX command-idle while training is still
    /// set; adding a training-clear wait here would be a new stock divergence
    /// and risks a false `PEX_LINK_TRAIN_TIMEOUT` on cards with a slow-clearing
    /// training bit.
    ///
    /// The outer `Err` is a read or PRI/bus-loss failure. The inner `Err` is an
    /// invalid speed encoding, which the caller reports only after its poll
    /// budget has been checked.
    fn read_completed_speed_pex(
        &self,
        io: &mut impl RegisterIo,
    ) -> Result<Result<PcieSpeed, NvStatus>, NvStatus> {
        let reg = read_bar0_or_gpu_lost(io, NV_XVE_LINK_CONTROL_STATUS)?;
        Ok(Self::decode_settled_speed_pex(reg))
    }

    fn read_settled_link_status_pex(
        &self,
        io: &mut impl RegisterIo,
        delay_us: &mut impl FnMut(u32),
    ) -> Result<PcieLinkStatus, NvStatus> {
        let mut reg = read_bar0_or_gpu_lost(io, NV_XVE_LINK_CONTROL_STATUS)?;
        if (reg & LINK_STATUS_TRAINING_BIT) != 0 {
            reg = Self::wait_for_training_clear_word_pex(io, delay_us)?;
        }
        Self::decode_link_status_pex(reg)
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
    /// deferred if PEX idle cannot be confirmed after an error. A failed restore keeps the held word
    /// (the hold bit stays visible in the register) so the next call retries clearing it
    /// before touching the link again; the restore failure is returned even when the
    /// link operation also failed.
    ///
    /// Deliberately omitted from the full `_nv017105` sequence (stock divergence SD-3320):
    /// the `NV_XVE_PRIV_XV_0` bits 7/8 force-and-restore (the controls are already set on
    /// this board and the helper has no BIF policy callbacks to restore them) and the
    /// `0x137450 = 3` write when `gpu_4de5` is present.
    pub fn force_link_speed_with_pex(
        &self,
        io: &mut impl RegisterIo,
        target: PcieSpeed,
        delay_us: impl FnMut(u32),
    ) -> Result<PcieSpeed, NvStatus> {
        self.force_link_speed_with_pex_tracked(io, target, delay_us)
            .0
    }

    fn force_link_speed_with_pex_tracked(
        &self,
        io: &mut impl RegisterIo,
        target: PcieSpeed,
        mut delay_us: impl FnMut(u32),
    ) -> (Result<PcieSpeed, NvStatus>, bool) {
        if !matches!(target, PcieSpeed::Gen1 | PcieSpeed::Gen2 | PcieSpeed::Gen3) {
            return (Err(NvStatus(0x1f)), false); // NV_ERR_INVALID_ARGUMENT
        }
        let current = match read_link_speed_control(io) {
            Ok(current) => current,
            Err(error) => return (Err(error), false),
        };
        // Confirm any previous PEX command is idle before clearing an inherited
        // link-speed control hold: a busy command must leave the inherited hold
        // untouched for a later retry. Any early error still reports the
        // inherited hold observation separately from a failed restore owned by
        // this attempt, so later idle-confirmed cleanup stays strict.
        let inherited_hold = (current & 4) != 0;
        let mut initial = match read_pex_link_control(io) {
            Ok(value) => value,
            Err(error) => return (Err(error), inherited_hold),
        };
        for _ in 0..200 {
            if initial & PEX_COMMAND_MASK == 0 {
                break;
            }
            delay_us(PEX_POLL_DELAY_US);
            initial = match read_pex_link_control(io) {
                Ok(value) => value,
                Err(error) => return (Err(error), inherited_hold),
            };
        }
        if initial & PEX_COMMAND_MASK != 0 {
            return (Err(PEX_LINK_TRAIN_TIMEOUT), inherited_hold); // NV_ERR_TIMEOUT
        }
        let saved = match clear_link_speed_control_hold(io, current) {
            Ok(saved) => saved,
            Err(error) => return (Err(error), (current & 4) != 0),
        };
        let result = (|| -> Result<PcieSpeed, NvStatus> {
            io.write32(NV_XVE_LINK_SPEED_CONTROL, saved | 4)?;
            let width = match self.read_link_status_pex(io)?.width {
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
            let mut observed = self.read_completed_speed_pex(io)?;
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
                if expired {
                    // The command never completed; report the timeout before
                    // validating a completion speed sample.
                    break;
                }
                observed = self.read_completed_speed_pex(io)?;
                if observed.is_err() || observed == Ok(target) {
                    break;
                }
            }
            if expired {
                // The shared poll budget ran out with the command still busy:
                // the sampled speed is not a completed observation, and the
                // command word must not be rewritten while it is busy. This
                // check runs before an invalid speed encoding is reported.
                return Err(PEX_LINK_TRAIN_TIMEOUT);
            }
            let observed = observed?;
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
        // A failed command may still be active. Preserve its error and defer
        // the hold restore until a caller confirms idle.
        if result.is_err() && confirm_pex_idle(io).is_err() {
            return (result, true);
        }
        // A failed restore takes precedence over the link operation error.
        match io.write32(NV_XVE_LINK_SPEED_CONTROL, saved) {
            Ok(()) => (result, false),
            Err(error) => (Err(error), true),
        }
    }

    fn wait_for_training_clear_word_pex(
        io: &mut impl RegisterIo,
        delay_us: &mut impl FnMut(u32),
    ) -> Result<u32, NvStatus> {
        for _ in 0..200 {
            let st = read_bar0_or_gpu_lost(io, NV_XVE_LINK_CONTROL_STATUS)?;
            if (st & LINK_STATUS_TRAINING_BIT) == 0 {
                return Ok(st);
            }
            delay_us(500);
        }
        Err(PEX_LINK_TRAIN_TIMEOUT)
    }

    fn wait_for_training_clear_pex(
        io: &mut impl RegisterIo,
        delay_us: &mut impl FnMut(u32),
    ) -> Result<PcieSpeed, NvStatus> {
        let settled = Self::wait_for_training_clear_word_pex(io, delay_us)?;
        Self::decode_settled_speed_pex(settled)
    }

    fn retrain_to_effective_speed_pex(
        &self,
        io: &mut impl RegisterIo,
        before: PcieSpeed,
        recovery_baseline: PcieSpeed,
        effective: PcieSpeed,
        mut delay_us: impl FnMut(u32),
        mut restore_upstream: impl FnMut() -> Result<(), i32>,
    ) -> Result<RetrainOutcome, RetrainFailure> {
        let saved_lcs2 = read_bar0_or_gpu_lost(io, NV_XVE_LINK_CONTROL_STATUS_2).map_err(|status| {
            RetrainFailure::Clean {
                status,
                mutated: false,
            }
        })?;
        write_xve_link_ctrl2(io, (saved_lcs2 & !0xf) | (effective as u32)).map_err(|status| {
            RetrainFailure::Clean {
                status,
                mutated: false,
            }
        })?;
        let mut retrain_triggered = false;
        let mut forward_wait_unsettled = false;
        let result: Result<PcieSpeed, NvStatus> = (|| {
            let cur1 = match Self::wait_for_training_clear_word_pex(io, &mut delay_us) {
                Ok(st) => st,
                Err(status) => {
                    forward_wait_unsettled = true;
                    return Err(status);
                }
            };
            write_xve_link_ctrl(io, cur1 | LINK_CTRL_RETRAIN_BIT)?;
            retrain_triggered = true;
            delay_us(500);
            let settled = Self::wait_for_training_clear_word_pex(io, &mut delay_us)?;
            Self::decode_settled_speed_pex(settled)
        })();
        let retrain = match result {
            Ok(after) => return Ok(RetrainOutcome { before, after }),
            Err(status) => status,
        };
        let rollback: Result<(), RetrainFailure> = (|| {
            // Retrain back toward the caller's pre-attempt recovery baseline:
            // temporarily program `recovery_baseline` as the endpoint target,
            // verify the link settles at that baseline, then restore the saved
            // target word without another strobe (stock
            // `rollback_endpoint_target` pattern). Without the temporary
            // baseline a saved target above the baseline would retrain the
            // link away from it; using the caller's baseline (not a fresh
            // helper sample) keeps recovery on the speed captured before this
            // open began mutating hardware.
            let recovery_target = if retrain_triggered {
                (saved_lcs2 & !0xf) | ((recovery_baseline as u32) & 0xf)
            } else {
                saved_lcs2
            };
            let endpoint = write_xve_link_ctrl2(io, recovery_target);
            if let Err(errno) = restore_upstream() {
                // Upstream restore failure keeps its error precedence, but do
                // not leave the temporary baseline target installed: restore
                // the saved endpoint target without another strobe. A failed
                // restore keeps the saved target in the retained obligation.
                if endpoint.is_ok() && recovery_target != saved_lcs2 {
                    let _ = write_endpoint_target(io, saved_lcs2);
                }
                return Err(RetrainFailure::UpstreamRestore {
                    retrain,
                    errno,
                    saved_lcs2: Some(saved_lcs2),
                });
            }
            endpoint.map_err(|rollback| RetrainFailure::Rollback {
                retrain,
                rollback,
                saved_lcs2: Some(saved_lcs2),
            })?;
            if forward_wait_unsettled {
                return Err(RetrainFailure::Rollback {
                    retrain,
                    rollback: retrain,
                    saved_lcs2: Some(saved_lcs2),
                });
            }
            let verify: Result<(), NvStatus> = if retrain_triggered {
                (|| {
                    let cur1 = Self::wait_for_training_clear_word_pex(io, &mut delay_us)?;
                    write_xve_link_ctrl(io, cur1 | LINK_CTRL_RETRAIN_BIT)?;
                    delay_us(500);
                    let settled = Self::wait_for_training_clear_word_pex(io, &mut delay_us)?;
                    let after = Self::decode_settled_speed_pex(settled)?;
                    if after != recovery_baseline {
                        return Err(NvStatus(0x65));
                    }
                    Ok(())
                })()
            } else {
                Ok(())
            };
            // Restore the saved endpoint target after the recovery strobe; a
            // target write does not trigger another retrain.
            let restore_saved = if recovery_target != saved_lcs2 {
                write_endpoint_target(io, saved_lcs2)
            } else {
                Ok(())
            };
            verify.map_err(|rollback| RetrainFailure::Rollback {
                retrain,
                rollback,
                saved_lcs2: Some(saved_lcs2),
            })?;
            restore_saved.map_err(|rollback| RetrainFailure::Rollback {
                retrain,
                rollback,
                saved_lcs2: Some(saved_lcs2),
            })?;
            Ok(())
        })();
        match rollback {
            Ok(()) => Err(RetrainFailure::Clean {
                status: retrain,
                mutated: true,
            }),
            Err(failure) => Err(failure),
        }
    }

    /// Forces a target PCIe generation (`#168`: mining card Gen1->Gen2 / legacy host Gen3),
    /// clamping to `min(self.max_speed, upstream_max)`, polling `LINK_STATUS_TRAINING_BIT` to
    /// completion, and attempting to restore the original target on subsequent failure.
    pub fn force_link_speed_with_retrain_pex(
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
        self.force_link_speed_with_retrain_checked_with_upstream(
            io,
            requested,
            upstream_max,
            None,
            delay_us,
            || Ok(()),
        )
    }

    fn force_link_speed_with_retrain_checked_with_upstream(
        &self,
        io: &mut impl RegisterIo,
        requested: PcieSpeed,
        upstream_max: PcieSpeed,
        recovery_baseline: Option<PcieSpeed>,
        mut delay_us: impl FnMut(u32),
        mut restore_upstream: impl FnMut() -> Result<(), i32>,
    ) -> Result<RetrainOutcome, RetrainFailure> {
        let before = self
            .read_settled_link_status_pex(io, &mut delay_us)
            .map_err(|status| RetrainFailure::Clean {
                status,
                mutated: false,
            })?
            .speed;
        let effective = requested.min(self.max_speed).min(upstream_max);
        if before >= effective {
            return Ok(RetrainOutcome {
                before,
                after: before,
            });
        }
        self.retrain_to_effective_speed_pex(
            io,
            before,
            recovery_baseline.unwrap_or(before),
            effective,
            &mut delay_us,
            &mut restore_upstream,
        )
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
        pex_fallback: bool,
        mut delay_us: impl FnMut(u32),
    ) -> Result<(PcieSpeed, PcieSpeed), (NvStatus, Option<PcieSpeed>)> {
        let lcs0 = read_bar0_or_gpu_lost(io, NV_XVE_LINK_CONTROL_STATUS).map_err(|st| (st, None))?;
        // Invalid speed encoding 0 is not a generation: decode fallibly, as the
        // settled and rollback paths do, instead of reporting it as Gen1.
        let entry_speed = PcieSpeed::from_raw(((lcs0 >> 16) & 0xf) as u8);
        let effective = requested.min(self.max_speed).min(upstream_max);
        let mut before = if (lcs0 & LINK_STATUS_TRAINING_BIT) != 0 {
            // Never report a no-op match or mid-training baseline while an earlier
            // (e.g. rollback) retrain is still in flight: wait for training to settle
            // and use the settled pre-change speed as `before`.
            Self::wait_for_training_clear_pex(io, &mut delay_us).map_err(|st| (st, entry_speed))?
        } else {
            entry_speed.ok_or((NvStatus(0x56), None))?
        };
        if pex_fallback {
            // A previous PEX command left busy by a timeout blocks hold cleanup:
            // leave the inherited hold untouched and fail before touching it.
            confirm_pex_idle(io).map_err(|st| (st, Some(before)))?;
            // A settled speed readback does not complete a pending control-word
            // restore left by an earlier failed PEX attempt; finish it before
            // accepting the matching-speed result, retraining, or reporting the
            // saved target as restored, then resample so a PEX completion in that
            // window is reflected in both the comparison and returned baseline.
            restore_link_speed_control_hold(io).map_err(|st| (st, Some(before)))?;
            before = self
                .read_settled_link_status_pex(io, &mut delay_us)
                .map_err(|st| (st, Some(before)))?
                .speed;
        }
        if before == effective {
            if pex_fallback {
                let settled = self
                    .read_settled_link_status_pex(io, &mut delay_us)
                    .map_err(|st| (st, Some(before)))?
                    .speed;
                return Ok((before, settled));
            }
            return Ok((before, before));
        }
        let outcome = self
            .retrain_to_effective_speed_pex(io, before, before, effective, &mut delay_us, || Ok(()))
            .map_err(|failure| (failure.retrain(), Some(before)))?;
        if !pex_fallback {
            return Ok((before, outcome.after));
        }
        // An earlier PEX command left busy by a timeout can still complete and
        // move the link after the mirror retrain: confirm it is idle and
        // re-sample the negotiated speed before reporting the transition.
        confirm_pex_idle(io).map_err(|st| (st, Some(before)))?;
        let settled = self
            .read_settled_link_status_pex(io, &mut delay_us)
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
        pex_fallback: bool,
        delay_us: impl FnMut(u32),
    ) -> Result<(PcieSpeed, PcieSpeed), NvStatus> {
        self.transition_link_speed_with_retrain_tracked(
            io,
            requested,
            upstream_max,
            pex_fallback,
            delay_us,
        )
        .map_err(|(st, _)| st)
    }
}

#[cfg(test)]
#[path = "pcie_bif_link_tests.rs"]
mod link_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn apply_pcie_gen_override_checked<R: RegisterIo>(
        req_gen: u32,
        device_max: PcieSpeed,
        upstream_raw: u32,
        get_upstream_tls: impl FnOnce() -> i32,
        set_upstream_tls: impl FnMut(u32) -> i32,
        io: &mut R,
        delay_us: impl FnMut(u32),
    ) -> Result<Option<(PcieSpeed, PcieSpeed, PcieSpeed)>, LegacyBifError> {
        apply_pcie_gen_override_with_upstream_and_pending(
            req_gen,
            device_max,
            upstream_raw,
            None,
            get_upstream_tls,
            set_upstream_tls,
            None,
            io,
            delay_us,
        )
    }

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

    // Shared LCS / LCS2 register-read dispatch for override and BIF test fixtures (AGENTS.md §4).
    fn read_lcs_pair(offset: u32, lcs: u32, lcs2: u32) -> Result<u32, NvStatus> {
        match offset {
            NV_XVE_LINK_CONTROL_STATUS => Ok(lcs),
            NV_XVE_LINK_CONTROL_STATUS_2 => Ok(lcs2),
            _ => Ok(0),
        }
    }

    struct MockBifRegs {
        lcs: u32,
        lcs2: u32,
    }

    impl RegisterIo for MockBifRegs {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            read_lcs_pair(offset, self.lcs, self.lcs2)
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
        // LCS read (4), retrain write (5), poll read (6); speed is decoded from the settled poll.
        for fail_at in 4..=6 {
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
        let mut regs = FaultBifRegs::new(6);
        let mut bridge_tls = 1u32;
        let res = apply_pcie_gen_override_checked(
            3,
            PcieSpeed::Gen3,
            3,
            || 1,
            |v| {
                bridge_tls = v;
                0
            },
            &mut regs,
            |_| {},
        );
        assert_eq!(res, Err(LegacyBifError::primary(NvStatus(0x56))));
        assert_eq!(bridge_tls, 1);
        assert_eq!(regs.inner.lcs2, 0xa1);
        assert_eq!(regs.rollback_writes, 1);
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
            Err(NvStatus(0x65))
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
        let map = b"0000:01:00.0=2, 02:00.0=0, 0001:81:00.0=3, 04:00.0=1";
        assert_eq!(effective_pcie_gen_for_bdf(3, map, 0, 0x01, 0, 0), 2);
        assert_eq!(effective_pcie_gen_for_bdf(3, map, 0, 0x02, 0, 0), 0);
        assert_eq!(effective_pcie_gen_for_bdf(0, map, 1, 0x81, 0, 0), 3);
        assert_eq!(effective_pcie_gen_for_bdf(2, map, 0, 0x03, 0, 0), 2);

        // Legacy action resolution separates unset global default (`0` -> AutoLegacyBif) from
        // explicit global `1` or explicit per-BDF `=0`/`=1` opt-outs (`Untouched`).
        assert_eq!(
            resolve_pcie_gen_action_for_bdf(0, b"", 0, 0x03, 0, 0),
            LegacyPcieGenAction::AutoLegacyBif
        );
        assert_eq!(
            resolve_pcie_gen_action_for_bdf(1, b"", 0, 0x03, 0, 0),
            LegacyPcieGenAction::Untouched
        );
        assert_eq!(
            resolve_pcie_gen_action_for_bdf(2, b"", 0, 0x03, 0, 0),
            LegacyPcieGenAction::OptInOverride(2)
        );
        assert_eq!(
            resolve_pcie_gen_action_for_bdf(0, map, 0, 0x01, 0, 0),
            LegacyPcieGenAction::OptInOverride(2)
        );
        assert_eq!(
            resolve_pcie_gen_action_for_bdf(0, map, 0, 0x02, 0, 0),
            LegacyPcieGenAction::Untouched
        );
        assert_eq!(
            resolve_pcie_gen_action_for_bdf(0, map, 0, 0x04, 0, 0),
            LegacyPcieGenAction::Untouched
        );
        assert_eq!(
            resolve_pcie_gen_action_for_bdf(0, map, 0, 0x03, 0, 0),
            LegacyPcieGenAction::AutoLegacyBif
        );
        assert_eq!(
            resolve_pcie_gen_action_for_bdf(1, map, 1, 0x81, 0, 0),
            LegacyPcieGenAction::OptInOverride(3)
        );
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
        let init_tls = upstream_tls as i32;
        let res = apply_pcie_gen_override_checked(
            258,
            PcieSpeed::Gen3,
            3,
            || init_tls,
            |v| {
                upstream_tls = v;
                writes += 1;
                0
            },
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
        let gen5_res = apply_pcie_gen_override_checked(
            5,
            PcieSpeed::Gen4,
            5,
            || 5,
            |v| {
                gen5_upstream_tls = v;
                gen5_writes += 1;
                0
            },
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

        // Timed-out retrain must roll back both GPU lcs2 and upstream bridge TLS to Gen1,
        // and report recovery retrain timeout in `cleanup_status`.
        struct LcsRetrainMock {
            lcs: u32,
            lcs2: u32,
            retrains: u32,
            stuck_on_retrain: bool,
        }
        impl RegisterIo for LcsRetrainMock {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                read_lcs_pair(offset, self.lcs, self.lcs2)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS => {
                        if (value & LINK_CTRL_RETRAIN_BIT) != 0 {
                            self.retrains += 1;
                            if self.stuck_on_retrain {
                                self.lcs |= LINK_STATUS_TRAINING_BIT;
                            } else {
                                self.lcs = (value & !LINK_CTRL_RETRAIN_BIT & !(0xf << 16))
                                    | ((self.lcs2 & 0xf) << 16);
                            }
                        } else if !self.stuck_on_retrain {
                            self.lcs = value;
                        }
                    }
                    NV_XVE_LINK_CONTROL_STATUS_2 => self.lcs2 = value,
                    _ => {}
                }
                Ok(())
            }
        }
        let mut stuck = LcsRetrainMock {
            lcs: 1 << 16,
            lcs2: 1,
            retrains: 0,
            stuck_on_retrain: true,
        };
        let mut bridge_tls = 1u32;
        let init_bridge = bridge_tls as i32;
        let res = apply_pcie_gen_override_checked(
            3,
            PcieSpeed::Gen3,
            3,
            || init_bridge,
            |v| {
                bridge_tls = v;
                0
            },
            &mut stuck,
            |_| {},
        );
        assert_eq!(
            res,
            Err(LegacyBifError {
                status: NvStatus(0x65),
                cleanup_status: Some(NvStatus(0x65)),
            })
        );
        assert_eq!(stuck.lcs2 & 0xf, 1);
        assert_eq!(bridge_tls, 1);
        // Recovery must NOT issue a second retrain strobe while prior training never cleared.
        assert_eq!(stuck.retrains, 1);

        // Successful retrain retains the new upstream bridge TLS.
        let mut ok_regs = LcsRetrainMock {
            lcs: (16 << 20) | (1 << 16),
            lcs2: 1,
            retrains: 0,
            stuck_on_retrain: false,
        };
        let mut ok_bridge_tls = 1u32;
        let init_ok_bridge = ok_bridge_tls as i32;
        let res = apply_pcie_gen_override_checked(
            3,
            PcieSpeed::Gen3,
            3,
            || init_ok_bridge,
            |v| {
                ok_bridge_tls = v;
                0
            },
            &mut ok_regs,
            |_| {},
        );
        assert_eq!(
            res,
            Ok(Some((PcieSpeed::Gen1, PcieSpeed::Gen3, PcieSpeed::Gen3)))
        );
        assert_eq!(ok_bridge_tls, 3);
        assert_eq!(ok_regs.lcs2 & 0xf, 3);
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
            false,
            |_| {},
        );
        assert_eq!(res, Err((NvStatus(0x65), Some(PcieSpeed::Gen3))));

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
            false,
            |_| {},
        );
        assert_eq!(err, Err((NvStatus(0x20), Some(PcieSpeed::Gen3))));
        assert_eq!(rf.lcs2_writes, 2);
        assert_eq!(rf.retrain_strobes, 1);

        // 3. If post-strobe and rollback LCS reads return a `0xbad3_0000` sentinel while LCS2
        //    restore succeeds, preserve LCS2 restoration and the primary PRI-fault error (GPU_IS_LOST)
        //    but skip the rollback strobe so `0xbad3_0020` is never written.
        struct RollbackSentinelRegs {
            lcs: u32,
            lcs2: u32,
            lcs2_writes: u32,
            retrain_strobes: u32,
            saw_sentinel_write: bool,
        }
        impl RegisterIo for RollbackSentinelRegs {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS => {
                        if self.retrain_strobes > 0 {
                            return Ok(0xbad3_0000);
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
                        self.lcs2 = value;
                        Ok(())
                    }
                    NV_XVE_LINK_CONTROL_STATUS => {
                        if (value >> 20) == 0xbad {
                            self.saw_sentinel_write = true;
                        }
                        if (value & LINK_CTRL_RETRAIN_BIT) != 0 {
                            self.retrain_strobes += 1;
                        }
                        Ok(())
                    }
                    _ => Ok(()),
                }
            }
        }
        let mut rsr = RollbackSentinelRegs {
            lcs: 1 << 16,
            lcs2: 1,
            lcs2_writes: 0,
            retrain_strobes: 0,
            saw_sentinel_write: false,
        };
        let err_sentinel = bif.transition_link_speed_with_retrain_tracked(
            &mut rsr,
            PcieSpeed::Gen3,
            PcieSpeed::Gen3,
            false,
            |_| {},
        );
        assert_eq!(
            err_sentinel,
            Err((crate::gpu::stage::GPU_IS_LOST, Some(PcieSpeed::Gen1)))
        );
        assert_eq!(rsr.lcs2_writes, 2);
        assert_eq!(rsr.lcs2 & 0xf, 1);
        assert_eq!(rsr.retrain_strobes, 1);
        assert!(!rsr.saw_sentinel_write);
    }

    #[test]
    fn legacy_bif_max_speed_and_transition_match_pascal_rea() {
        struct LegacyBifMock {
            r21250: u32,
            r2241c: u32,
            r8807c: u32,
            r88080: u32,
            lcs: u32,
            lcs2: u32,
            r88150: u32,
            r8841c: u32,
            r88484: u32,
            r88610: u32,
            r88708: u32,
            r8b8c0: u32,
            r8b940: u32,
            cfg0: u32,
            cya0: u32,
            cya1: u32,
            r8c300: u32,
            r8c384: u32,
            promote_on_trigger: Option<u32>,
            keep_cfg0_busy: bool,
            fail_read_offset: Option<u32>,
            fail_write_offset: Option<(u32, u32)>, // (offset, succeed_count_before_fail)
            cfg0_bad_reads: u32,
            write_counts: [u32; 3], // [0x8b8c0, 0x88088, 0x8c300]
            triggers: u32,
            saw_dl_mgr_safe_mode: bool,
        }
        impl LegacyBifMock {
            fn pascal_p4_gen1() -> Self {
                Self {
                    r21250: 0,
                    r2241c: 0,
                    r8807c: 0x012c_8de1, // PCI_EXP_DEVCAP with ExtTagSupported (bit 5)
                    r88080: 0x0010_2000,
                    lcs: (16 << 20) | (1 << 16) | 0x3, // Gen1 x16, ASPM L0s+L1
                    lcs2: 1,
                    r88150: 0,
                    r8841c: 0x4000_2000,
                    r88484: 0,
                    r88610: 0x0000_1001, // Gen2 + Gen3 HW fuses
                    r88708: 0,
                    r8b8c0: 0x10,
                    r8b940: 0,
                    cfg0: 0x0008_5800,
                    cya0: 0x0003_0036,
                    cya1: 0x00f0_0001,
                    r8c300: 0x10, // Bit 4 set prior to _nv017282rm
                    r8c384: 0,
                    promote_on_trigger: Some(3),
                    keep_cfg0_busy: false,
                    fail_read_offset: None,
                    fail_write_offset: None,
                    cfg0_bad_reads: 0,
                    write_counts: [0; 3],
                    triggers: 0,
                    saw_dl_mgr_safe_mode: false,
                }
            }
        }
        impl RegisterIo for LegacyBifMock {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if self.fail_read_offset == Some(offset) {
                    return Err(NvStatus(0x56));
                }
                if offset == NV_XP_PL_LINK_CONFIG_0 && self.cfg0_bad_reads > 0 {
                    self.cfg0_bad_reads -= 1;
                    return Ok(0xbadf_5000);
                }
                Ok(match offset {
                    NV_FUSE_OPT_PCIE_GEN3_DISABLE => self.r21250,
                    NV_THERM_PCIE_GEN_CTRL => self.r2241c,
                    NV_XVE_DEVICE_CAPABILITY => self.r8807c,
                    NV_XVE_DEVICE_CONTROL_STATUS => self.r88080,
                    NV_XVE_LINK_CONTROL_STATUS => self.lcs,
                    NV_XVE_LINK_CONTROL_STATUS_2 => self.lcs2,
                    NV_XVE_PRIV_XV_0 => self.r88150,
                    NV_XVE_PRIV_MISC_1 => self.r8841c,
                    NV_XVE_PRIV_MISC_2 => self.r88484,
                    NV_XVE_PRIV_XV_BLKCG2_PCIE => self.r88610,
                    NV_XVE_PRIV_XV_708 => self.r88708,
                    NV_XP_DL_MGR_0 => self.r8b8c0,
                    NV_XP_CYA_8B940 => self.r8b940,
                    NV_XP_PL_LINK_CONFIG_0 => self.cfg0,
                    NV_XP_PL_CYA_0 => self.cya0,
                    NV_XP_PL_CYA_1 => self.cya1,
                    NV_XP_CYA_8C300 => self.r8c300,
                    NV_XP_CYA_8C384 => self.r8c384,
                    _ => 0,
                })
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                let idx = match offset {
                    NV_XP_DL_MGR_0 => Some(0),
                    NV_XVE_LINK_CONTROL_STATUS => Some(1),
                    NV_XP_CYA_8C300 => Some(2),
                    _ => None,
                };
                if let Some((fail_off, allow)) = self.fail_write_offset {
                    if fail_off == offset {
                        if let Some(i) = idx {
                            if self.write_counts[i] >= allow {
                                return Err(NvStatus(0x56));
                            }
                        } else if allow == 0 {
                            return Err(NvStatus(0x56));
                        }
                    }
                }
                if let Some(i) = idx {
                    self.write_counts[i] += 1;
                }
                match offset {
                    NV_THERM_PCIE_GEN_CTRL => self.r2241c = value,
                    NV_XVE_DEVICE_CONTROL_STATUS => self.r88080 = value,
                    NV_XVE_LINK_CONTROL_STATUS => self.lcs = value,
                    NV_XVE_LINK_CONTROL_STATUS_2 => self.lcs2 = value,
                    NV_XVE_PRIV_XV_0 => self.r88150 = value,
                    NV_XVE_PRIV_MISC_1 => self.r8841c = value,
                    NV_XVE_PRIV_MISC_2 => self.r88484 = value,
                    NV_XVE_PRIV_XV_708 => self.r88708 = value,
                    NV_XP_DL_MGR_0 => {
                        if value == 0x14 {
                            self.saw_dl_mgr_safe_mode = true;
                        }
                        self.r8b8c0 = value;
                    }
                    NV_XP_CYA_8B940 => self.r8b940 = value,
                    NV_XP_PL_LINK_CONFIG_0 => {
                        if (value & 1) != 0 {
                            self.triggers += 1;
                            if self.keep_cfg0_busy {
                                self.cfg0 = value;
                            } else {
                                self.cfg0 = value & !0x1f;
                                if let Some(sp) = self.promote_on_trigger {
                                    self.lcs = (self.lcs & !(0xf << 16)) | ((sp & 0xf) << 16);
                                }
                            }
                        } else {
                            self.cfg0 = value;
                        }
                    }
                    NV_XP_PL_CYA_0 => self.cya0 = value,
                    NV_XP_PL_CYA_1 => self.cya1 = value,
                    NV_XP_CYA_8C300 => self.r8c300 = value,
                    NV_XP_CYA_8C384 => self.r8c384 = value,
                    _ => {}
                }
                Ok(())
            }
        }

        // 1. Cap resolution (`_nv017281rm` strap dispatch `0x8c1c0[23:20]` + upstream clamp):
        //    0 -> keep Gen2+Gen3, 1 -> Gen3 off / keep Gen2, 2 and 3..=15 -> both off.
        let mut p4 = LegacyBifMock::pascal_p4_gen1();
        assert_eq!(
            resolve_legacy_bif_max_speed(&mut p4, 4),
            Ok(PcieSpeed::Gen3)
        );
        assert_eq!(
            resolve_legacy_bif_max_speed(&mut p4, 2),
            Ok(PcieSpeed::Gen2)
        );
        p4.cya0 = 0x0011_0000;
        assert_eq!(
            resolve_legacy_bif_max_speed(&mut p4, 4),
            Ok(PcieSpeed::Gen2)
        );
        p4.cya0 = 0x0003_0036;
        p4.r21250 = 1; // `_nv017821rm` fuse_policy(0xff00001f) != 0 disables Gen3 -> Gen2
        assert_eq!(
            resolve_legacy_bif_max_speed(&mut p4, 4),
            Ok(PcieSpeed::Gen2)
        );
        p4.r21250 = 0;
        for strap in [2u32, 3, 15] {
            p4.cya0 = (strap << 20) | 0x0001_0000;
            assert_eq!(
                resolve_legacy_bif_max_speed(&mut p4, 4),
                Ok(PcieSpeed::Gen1)
            );
        }
        p4.cya0 = 0x0001_0000;
        p4.r88610 = 0; // Gen1-only mining card fuse
        assert_eq!(
            resolve_legacy_bif_max_speed(&mut p4, 4),
            Ok(PcieSpeed::Gen1)
        );
        assert_eq!(
            apply_legacy_bif_link_speed_with_upstream(
                LegacyBifChip::Gp102ToGp104,
                4,
                || 4,
                |_| 0,
                &mut p4,
                |_| {}
            ),
            Ok(None)
        );

        // 2. Full Pascal Gen1 -> Gen3 transition matches `_nv017282rm` + `_nv017281rm` +
        //    `_nv017786rm` + `_nv017590rm` (`_nv017586rm`) + `_nv017286rm` + `_nv017105rm`,
        //    leaves upstream Gen4 TLS untouched, triggers `0x8c040`, and restores ASPM & `0x8b8c0`.
        let mut p4 = LegacyBifMock::pascal_p4_gen1();
        let mut upstream_tls = 4u32;
        let init_upstream = upstream_tls as i32;
        let mut upstream_writes = 0u32;
        let res = apply_legacy_bif_link_speed_with_upstream(
            LegacyBifChip::Gp102ToGp104,
            4,
            || init_upstream,
            |v| {
                upstream_tls = v;
                upstream_writes += 1;
                0
            },
            &mut p4,
            |_| {},
        );
        assert_eq!(
            res,
            Ok(Some((PcieSpeed::Gen1, PcieSpeed::Gen3, PcieSpeed::Gen3)))
        );
        assert_eq!(upstream_writes, 0);
        assert_eq!(p4.triggers, 1);
        assert_eq!(p4.r8c300 & 0x10, 0);
        assert_eq!(p4.r2241c & 0x81, 0x81);
        assert_eq!(p4.r8841c & 0x4000_2000, 0);
        assert_eq!(p4.lcs2 & 0xf, 3);
        assert_eq!(p4.cya0 & 0x000f_0000, 0x0003_0000);
        assert_eq!(p4.cya1 & 0x00f0_2001, 0);
        assert_eq!(p4.r8b940 & 0x1f, 0x2);
        assert_eq!(p4.r8c384 & 0xc000_0004, 0xc000_0004);
        assert_eq!(p4.r88708 & 0x1, 0x1);
        assert_eq!(p4.r88484, 0x11b);
        assert_eq!(p4.r88080 & 0x100, 0x100);
        assert_eq!(p4.r88150 & 0x180, 0x180);
        assert_eq!((p4.cfg0 >> 18) & 0x3, 0); // Pascal Gen3 rate encoding = 0x00000
        assert_eq!((p4.cfg0 >> 20) & 0x7, 0); // x16 width = 0
        assert_eq!(p4.r8b8c0, 0x10);
        assert_eq!(p4.lcs & LINK_CTRL_ASPM_MASK, 0x3);
        assert!(p4.saw_dl_mgr_safe_mode);

        // 2b. Chip-specific HAL matrix (`Gm107ToGm108`, `Gm200ToGm206`, `Gp100`, `Gp106`, `Gp107ToGp108`).
        let mut gm107 = LegacyBifMock::pascal_p4_gen1();
        assert_eq!(
            apply_legacy_bif_link_speed_with_upstream(
                LegacyBifChip::Gm107ToGm108,
                4,
                || 4,
                |_| 0,
                &mut gm107,
                |_| {}
            ),
            Ok(Some((PcieSpeed::Gen1, PcieSpeed::Gen3, PcieSpeed::Gen3)))
        );
        assert_eq!(gm107.r8c300, 0x10); // Maxwell binds `_nv017281rm` directly
        assert_eq!(gm107.r8b940 & 0x1f, 0x4); // `_nv017584rm`
        assert_eq!(gm107.r88484, 0x13); // `_nv017286rm`

        let mut gm200 = LegacyBifMock::pascal_p4_gen1();
        assert_eq!(
            apply_legacy_bif_link_speed_with_upstream(
                LegacyBifChip::Gm200ToGm206,
                4,
                || 4,
                |_| 0,
                &mut gm200,
                |_| {}
            ),
            Ok(Some((PcieSpeed::Gen1, PcieSpeed::Gen3, PcieSpeed::Gen3)))
        );
        assert_eq!(gm200.r8c300, 0x10);
        assert_eq!(gm200.r8b940 & 0x1f, 0x4);
        assert_eq!(gm200.r88484, 0x11b); // `_nv017287rm`

        let mut gp100 = LegacyBifMock::pascal_p4_gen1();
        assert_eq!(
            apply_legacy_bif_link_speed_with_upstream(
                LegacyBifChip::Gp100,
                4,
                || 4,
                |_| 0,
                &mut gp100,
                |_| {}
            ),
            Ok(Some((PcieSpeed::Gen1, PcieSpeed::Gen3, PcieSpeed::Gen3)))
        );
        assert_eq!(gp100.r8c300 & 0x10, 0);
        assert_eq!(gp100.r8b940 & 0x1f, 0x8); // `_nv017585rm`
        assert_eq!(gp100.r88484, 0x11b);

        let mut gp106 = LegacyBifMock::pascal_p4_gen1();
        assert_eq!(
            apply_legacy_bif_link_speed_with_upstream(
                LegacyBifChip::Gp106,
                4,
                || 4,
                |_| 0,
                &mut gp106,
                |_| {}
            ),
            Ok(Some((PcieSpeed::Gen1, PcieSpeed::Gen3, PcieSpeed::Gen3)))
        );
        assert_eq!(gp106.r8c300 & 0x10, 0);
        assert_eq!(gp106.r8b940, 0); // `_nv017589rm` no-op
        assert_eq!(gp106.r8c384, 0);
        assert_eq!(gp106.r88708, 0);
        assert_eq!(gp106.r88484, 0x11b); // `_nv017287rm`

        let mut gp107 = LegacyBifMock::pascal_p4_gen1();
        gp107.r88484 = 0x2; // e.g. value set by `+0x600` (`_nv017302rm`)
        assert_eq!(
            apply_legacy_bif_link_speed_with_upstream(
                LegacyBifChip::Gp107ToGp108,
                4,
                || 4,
                |_| 0,
                &mut gp107,
                |_| {}
            ),
            Ok(Some((PcieSpeed::Gen1, PcieSpeed::Gen3, PcieSpeed::Gen3)))
        );
        assert_eq!(gp107.r8c300 & 0x10, 0);
        assert_eq!(gp107.r8b940, 0);
        assert_eq!(gp107.r88484, 0x2); // `_nv017284rm` stub leaves `0x88484` untouched

        // 3. Gen2 slot with x8 lanes + Gen1 upstream TLS raises bridge to Gen2 and trains 0x880a8=2,
        //    0x8c040 rate=1 (0x40000) & width=x8 (0x400000).
        let mut gen2_x8 = LegacyBifMock {
            lcs: (8 << 20) | (1 << 16),
            cya1: 0x0050_0001,
            ..LegacyBifMock::pascal_p4_gen1()
        };
        gen2_x8.promote_on_trigger = Some(2);
        let mut gen2_tls = 1u32;
        let init_gen2_tls = gen2_tls as i32;
        let res2 = apply_legacy_bif_link_speed_with_upstream(
            LegacyBifChip::Gp102ToGp104,
            2,
            || init_gen2_tls,
            |v| {
                gen2_tls = v;
                0
            },
            &mut gen2_x8,
            |_| {},
        );
        assert_eq!(
            res2,
            Ok(Some((PcieSpeed::Gen1, PcieSpeed::Gen2, PcieSpeed::Gen2)))
        );
        assert_eq!(gen2_tls, 2);
        assert_eq!(gen2_x8.r8841c & 0xc000_2000, 0xc000_0000);
        assert_eq!(gen2_x8.cya1, 0x00d0_0001);
        assert_eq!(gen2_x8.cfg0, 0x0044_5800);

        // 4. Failed link change restores prerequisites, `0x8c300`, LCS2, upstream TLS, ASPM, and `0x8b8c0`.
        let mut fail = LegacyBifMock::pascal_p4_gen1();
        fail.promote_on_trigger = None;
        let mut fail_tls = 1u32;
        let init_fail_tls = fail_tls as i32;
        let res_fail = apply_legacy_bif_link_speed_with_upstream(
            LegacyBifChip::Gp102ToGp104,
            3,
            || init_fail_tls,
            |v| {
                fail_tls = v;
                0
            },
            &mut fail,
            |_| {},
        );
        assert_eq!(res_fail, Err(LegacyBifError::primary(NvStatus(0xffff))));
        assert_eq!(fail.triggers, 11);
        assert_eq!(fail_tls, 1);
        assert_eq!(fail.lcs2 & 0xf, 1);
        assert_eq!((fail.cfg0 >> 18) & 0x3, 2); // reverted to Gen1 (0x80000)
        assert_eq!(fail.r8c300, 0x10);
        assert_eq!(fail.r2241c, 0);
        assert_eq!(fail.r88484, 0);
        assert_eq!(fail.r8b8c0, 0x10);
        assert_eq!(fail.lcs & LINK_CTRL_ASPM_MASK, 0x3);

        // 5. Polling timeout when XP directive stays permanently busy (`keep_cfg0_busy`) refuses
        //    to overwrite active CFG0 during cleanup, surfaces `cleanup_status: Some(0x65)`, and
        //    still restores upstream TLS, `0x8b8c0`, prerequisites, and ASPM.
        let mut busy = LegacyBifMock::pascal_p4_gen1();
        busy.keep_cfg0_busy = true;
        let mut busy_tls = 1u32;
        let init_busy_tls = busy_tls as i32;
        let res_busy = apply_legacy_bif_link_speed_with_upstream(
            LegacyBifChip::Gp102ToGp104,
            3,
            || init_busy_tls,
            |v| {
                busy_tls = v;
                0
            },
            &mut busy,
            |_| {},
        );
        assert_eq!(
            res_busy,
            Err(LegacyBifError {
                status: NvStatus(0x65),
                cleanup_status: Some(NvStatus(0x65)),
            })
        );
        assert_eq!(busy.triggers, 1);
        assert_eq!(busy_tls, 1);
        assert_eq!(busy.cfg0 & 0x1, 1);
        assert_eq!(busy.r8b8c0, 0x10);
        assert_eq!(busy.r88484, 0);
        assert_eq!(busy.lcs & LINK_CTRL_ASPM_MASK, 0x3);

        // 5b. Permanently busy XP directive when `cfg0` started Gen3-encoded over a Gen1 link also
        //     refuses to clobber active CFG0 and reports `cleanup_status: Some(0x65)`.
        let mut busy_gen3_cfg0 = LegacyBifMock::pascal_p4_gen1();
        busy_gen3_cfg0.cfg0 = 0x0000_5800;
        busy_gen3_cfg0.keep_cfg0_busy = true;
        let res_busy_gen3 = apply_legacy_bif_link_speed_with_upstream(
            LegacyBifChip::Gp102ToGp104,
            4,
            || 4,
            |_| 0,
            &mut busy_gen3_cfg0,
            |_| {},
        );
        assert_eq!(
            res_busy_gen3,
            Err(LegacyBifError {
                status: NvStatus(0x65),
                cleanup_status: Some(NvStatus(0x65)),
            })
        );
        assert_eq!(busy_gen3_cfg0.cfg0 & 0x1, 1);

        // 5c. XP directive that times out initial `poll_xp_link_config_idle` (200 reads) and then
        //     goes idle before cleanup settles must wait for idle, restore settled Gen1 rate,
        //     clear `[3:0]`, and return `cleanup_status: None`.
        struct BusyThenIdleCfg0Io {
            inner: LegacyBifMock,
            busy_polls_left: u32,
        }
        impl RegisterIo for BusyThenIdleCfg0Io {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if offset == NV_XP_PL_LINK_CONFIG_0
                    && self.inner.triggers > 0
                    && self.busy_polls_left > 0
                {
                    self.busy_polls_left -= 1;
                    return Ok(self.inner.cfg0 | 0x1);
                }
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                self.inner.write32(offset, value)
            }
        }
        let mut busy_then_idle_mock = LegacyBifMock::pascal_p4_gen1();
        busy_then_idle_mock.cfg0 = 0x0000_5800;
        busy_then_idle_mock.promote_on_trigger = None;
        let mut busy_then_idle = BusyThenIdleCfg0Io {
            inner: busy_then_idle_mock,
            busy_polls_left: 205,
        };
        let res_busy_then_idle = apply_legacy_bif_link_speed_with_upstream(
            LegacyBifChip::Gp102ToGp104,
            4,
            || 4,
            |_| 0,
            &mut busy_then_idle,
            |_| {},
        );
        assert_eq!(
            res_busy_then_idle,
            Err(LegacyBifError::primary(NvStatus(0x65)))
        );
        assert_eq!(busy_then_idle.busy_polls_left, 0);
        assert_eq!((busy_then_idle.inner.cfg0 >> 18) & 0x3, 2);
        assert_eq!(busy_then_idle.inner.cfg0 & 0xf, 0);

        // 6. Prerequisite write failure aborts even when before == target and rolls back prior writes.
        let mut prereq_fail = LegacyBifMock::pascal_p4_gen1();
        prereq_fail.lcs = (16 << 20) | (3 << 16) | 0x3;
        prereq_fail.lcs2 = 3;
        prereq_fail.fail_write_offset = Some((NV_XVE_PRIV_MISC_2, 0));
        let res_prereq = apply_legacy_bif_link_speed_with_upstream(
            LegacyBifChip::Gp102ToGp104,
            4,
            || 4,
            |_| 0,
            &mut prereq_fail,
            |_| {},
        );
        assert_eq!(res_prereq, Err(LegacyBifError::primary(NvStatus(0x56))));
        assert_eq!(prereq_fail.r8c300, 0x10);
        assert_eq!(prereq_fail.r2241c, 0);
        assert_eq!(prereq_fail.r8841c, 0x4000_2000);
        assert_eq!(prereq_fail.r88484, 0);
        assert_eq!(prereq_fail.r8b940, 0);

        // 7. Read failure on 0x8b8c0 happens before ASPM is disabled, leaving ASPM intact.
        let mut dl_read_fail = LegacyBifMock::pascal_p4_gen1();
        dl_read_fail.fail_read_offset = Some(NV_XP_DL_MGR_0);
        let res_dl = apply_legacy_bif_link_speed_with_upstream(
            LegacyBifChip::Gp102ToGp104,
            4,
            || 4,
            |_| 0,
            &mut dl_read_fail,
            |_| {},
        );
        assert_eq!(res_dl, Err(LegacyBifError::primary(NvStatus(0x56))));
        assert_eq!(dl_read_fail.lcs & LINK_CTRL_ASPM_MASK, 0x3);
        assert_eq!(dl_read_fail.write_counts[1], 0);

        // 8. Cleanup failure restoring ASPM or `NV_XP_DL_MGR_0` after successful link promotion
        //    sets `cleanup_status` so startup fails closed without rolling back the promotion.
        let mut aspm_restore_fail = LegacyBifMock::pascal_p4_gen1();
        aspm_restore_fail.fail_write_offset = Some((NV_XVE_LINK_CONTROL_STATUS, 1));
        let mut tls_after_ok = 1u32;
        let init_tls_after_ok = tls_after_ok as i32;
        let res_aspm = apply_legacy_bif_link_speed_with_upstream(
            LegacyBifChip::Gp102ToGp104,
            4,
            || init_tls_after_ok,
            |v| {
                tls_after_ok = v;
                0
            },
            &mut aspm_restore_fail,
            |_| {},
        );
        assert_eq!(
            res_aspm,
            Err(LegacyBifError {
                status: NvStatus(0x56),
                cleanup_status: Some(NvStatus(0x56)),
            })
        );
        assert_eq!(tls_after_ok, 3);
        assert_eq!(aspm_restore_fail.lcs2 & 0xf, 3);
        assert_eq!(aspm_restore_fail.r8b8c0, 0x10);

        let mut dl_restore_fail = LegacyBifMock::pascal_p4_gen1();
        dl_restore_fail.fail_write_offset = Some((NV_XP_DL_MGR_0, 1));
        let mut tls_dl_fail = 1u32;
        let res_dl_restore = apply_legacy_bif_pcie_gen_override_with_upstream(
            LegacyBifChip::Gp102ToGp104,
            3,
            4,
            || 1,
            |v| {
                tls_dl_fail = v;
                0
            },
            &mut dl_restore_fail,
            |_| {},
        );
        assert_eq!(
            res_dl_restore,
            Err(LegacyBifError {
                status: NvStatus(0x56),
                cleanup_status: Some(NvStatus(0x56)),
            })
        );
        assert_eq!(tls_dl_fail, 3);
        assert_eq!(dl_restore_fail.lcs2 & 0xf, 3);
        assert_eq!(dl_restore_fail.lcs & LINK_CTRL_ASPM_MASK, 0x3);

        // 9. Cleanup failure when training ALSO failed preserves primary error AND surfaces cleanup_status.
        let mut both_fail = LegacyBifMock::pascal_p4_gen1();
        both_fail.promote_on_trigger = None;
        both_fail.fail_write_offset = Some((NV_XVE_LINK_CONTROL_STATUS, 1));
        let res_both = apply_legacy_bif_link_speed_with_upstream(
            LegacyBifChip::Gp102ToGp104,
            4,
            || 4,
            |_| 0,
            &mut both_fail,
            |_| {},
        );
        assert_eq!(
            res_both,
            Err(LegacyBifError {
                status: NvStatus(0xffff),
                cleanup_status: Some(NvStatus(0x56)),
            })
        );

        // 10. Outer rollback failure (e.g. `0x8c300` or upstream bridge TLS) surfaces `cleanup_status`.
        let mut outer_prereq_fail = LegacyBifMock::pascal_p4_gen1();
        outer_prereq_fail.fail_write_offset = Some((NV_XP_CYA_8C300, 1));
        outer_prereq_fail.fail_read_offset = Some(NV_XVE_DEVICE_CAPABILITY);
        let res_outer_prereq = apply_legacy_bif_link_speed_with_upstream(
            LegacyBifChip::Gp102ToGp104,
            4,
            || 4,
            |_| 0,
            &mut outer_prereq_fail,
            |_| {},
        );
        assert_eq!(
            res_outer_prereq,
            Err(LegacyBifError {
                status: NvStatus(0x56),
                cleanup_status: Some(NvStatus(0x56)),
            })
        );

        let mut bridge_restore_fail = LegacyBifMock::pascal_p4_gen1();
        bridge_restore_fail.promote_on_trigger = None;
        let mut bridge_tls = 1u32;
        let mut bridge_calls = 0u32;
        let res_bridge_fail = apply_legacy_bif_link_speed_with_upstream(
            LegacyBifChip::Gp102ToGp104,
            3,
            || 1,
            |v| {
                bridge_calls += 1;
                if bridge_calls == 1 {
                    bridge_tls = v;
                    0
                } else {
                    -5
                }
            },
            &mut bridge_restore_fail,
            |_| {},
        );
        assert_eq!(
            res_bridge_fail,
            Err(LegacyBifError {
                status: NvStatus(0xffff),
                cleanup_status: Some(NvStatus(0x56)),
            })
        );
        assert_eq!(bridge_tls, 3);
        assert_eq!(bridge_restore_fail.r8c300, 0x10);

        // 11. Idle poll rejects `0xbad`-prefixed reads with bits [4:0] clear instead of latching them.
        let mut bad_poll = LegacyBifMock::pascal_p4_gen1();
        bad_poll.cfg0_bad_reads = 200;
        assert_eq!(
            poll_xp_link_config_idle(&mut bad_poll, &mut |_| {}),
            Err(NvStatus(0x65))
        );

        // 12. Prerequisite read returning `0xbadf_5000` on `cfg0` aborts before writing/saving it and rolls back prerequisites.
        let mut bad_cfg0_prereq = LegacyBifMock::pascal_p4_gen1();
        bad_cfg0_prereq.cfg0_bad_reads = 1;
        let res_bad_cfg0 = apply_legacy_bif_link_speed_with_upstream(
            LegacyBifChip::Gp102ToGp104,
            4,
            || 4,
            |_| 0,
            &mut bad_cfg0_prereq,
            |_| {},
        );
        assert_eq!(res_bad_cfg0, Err(LegacyBifError::primary(NvStatus(0x56))));
        assert_eq!(bad_cfg0_prereq.cfg0, 0x0008_5800);
        assert_eq!(bad_cfg0_prereq.triggers, 0);
        assert_eq!(bad_cfg0_prereq.r8c300, 0x10);
        assert_eq!(bad_cfg0_prereq.lcs & LINK_CTRL_ASPM_MASK, 0x3);

        // 13. Invalid `0xbadf_...` snapshot on temporary-control register (`0x88150`) aborts before clearing ASPM.
        let mut bad_snap = LegacyBifMock::pascal_p4_gen1();
        bad_snap.r88150 = 0xbadf_0000;
        let res_bad_snap = apply_legacy_bif_link_speed_with_upstream(
            LegacyBifChip::Gp102ToGp104,
            4,
            || 4,
            |_| 0,
            &mut bad_snap,
            |_| {},
        );
        assert_eq!(res_bad_snap, Err(LegacyBifError::primary(NvStatus(0x56))));
        assert_eq!(bad_snap.lcs & LINK_CTRL_ASPM_MASK, 0x3);
        assert_eq!(bad_snap.triggers, 0);

        // 14. Failed training after programming `[22:20]` lane-width bits restores original width AND rate.
        let mut width_fail = LegacyBifMock::pascal_p4_gen1();
        width_fail.cfg0 = 0x0048_5800; // pre-existing x8 width (`4 << 20`) + Gen1 rate
        width_fail.promote_on_trigger = None;
        let res_width_fail = apply_legacy_bif_link_speed_with_upstream(
            LegacyBifChip::Gp102ToGp104,
            4,
            || 4,
            |_| 0,
            &mut width_fail,
            |_| {},
        );
        assert_eq!(
            res_width_fail,
            Err(LegacyBifError::primary(NvStatus(0xffff)))
        );
        assert_eq!((width_fail.cfg0 >> 20) & 0x7, 0x4);
        assert_eq!((width_fail.cfg0 >> 18) & 0x3, 2);
        assert_eq!(width_fail.cfg0 & 0xf, 0);

        // 15. Failed `set_upstream_tls(target)` aborts before training and rolls back prerequisites.
        let mut bridge_raise_fail = LegacyBifMock::pascal_p4_gen1();
        let res_bridge_raise = apply_legacy_bif_link_speed_with_upstream(
            LegacyBifChip::Gp102ToGp104,
            4,
            || 1,
            |_| -5,
            &mut bridge_raise_fail,
            |_| {},
        );
        assert_eq!(
            res_bridge_raise,
            Err(LegacyBifError::primary(NvStatus(0x56)))
        );
        assert_eq!(bridge_raise_fail.triggers, 0);
        assert_eq!(bridge_raise_fail.r8c300, 0x10);
        assert_eq!(bridge_raise_fail.r88484, 0);
        assert_eq!(bridge_raise_fail.lcs2 & 0xf, 1);

        // 16. Poisoned BAR0 link-status sentinel (e.g. `0xbad3_0000`, whose [19:16] nibble is 3)
        //     must be rejected both initially (without false Gen3 early return) and after failed
        //     training (preserving upstream TLS + prerequisite rollback).
        let mut bad_init = LegacyBifMock::pascal_p4_gen1();
        bad_init.lcs = 0xbad3_0000;
        let res_bad_init = apply_legacy_bif_link_speed_with_upstream(
            LegacyBifChip::Gp102ToGp104,
            4,
            || 1,
            |_| 0,
            &mut bad_init,
            |_| {},
        );
        assert_eq!(res_bad_init, Err(LegacyBifError::primary(NvStatus(0x56))));
        assert_eq!(bad_init.triggers, 0);

        struct PoisonPostFailIo {
            inner: LegacyBifMock,
            poison_lcs_after_trigger: bool,
        }
        impl RegisterIo for PoisonPostFailIo {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if offset == NV_XVE_LINK_CONTROL_STATUS && self.poison_lcs_after_trigger {
                    return Ok(0xbad3_0000);
                }
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                let res = self.inner.write32(offset, value);
                if offset == NV_XP_DL_MGR_0 && self.inner.triggers == 11 {
                    self.poison_lcs_after_trigger = true;
                }
                res
            }
        }
        let mut fail_mock = LegacyBifMock::pascal_p4_gen1();
        fail_mock.lcs &= !LINK_CTRL_ASPM_MASK;
        fail_mock.promote_on_trigger = None;
        let mut poison_post_fail = PoisonPostFailIo {
            inner: fail_mock,
            poison_lcs_after_trigger: false,
        };
        let mut restored_upstream = None;
        let res_poison_post_fail = apply_legacy_bif_link_speed_with_upstream(
            LegacyBifChip::Gp102ToGp104,
            4,
            || 1,
            |v| {
                restored_upstream = Some(v);
                0
            },
            &mut poison_post_fail,
            |_| {},
        );
        assert_eq!(
            res_poison_post_fail,
            Err(LegacyBifError::primary(NvStatus(0xffff)))
        );
        assert_eq!(restored_upstream, Some(1));
        assert_eq!(poison_post_fail.inner.r88484, 0);
        assert_eq!(poison_post_fail.inner.lcs2 & 0xf, 1);

        // 17. Blocking review regressions (`gpt-6.3-astra`):
        //   (a) Initially busy `NV_XP_PL_LINK_CONFIG_0` (`[4:0] != 0`) with mismatched rate bits must
        //       settle to idle before rewriting `[19:18]` (and abort before writing if stuck busy);
        struct BusyInitCfg0Io {
            inner: LegacyBifMock,
            busy_cfg0_reads: u32,
            saw_busy_cfg0_write: bool,
        }
        impl RegisterIo for BusyInitCfg0Io {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if offset == NV_XP_PL_LINK_CONFIG_0 && self.busy_cfg0_reads > 0 {
                    self.busy_cfg0_reads -= 1;
                    return Ok(self.inner.cfg0 | 0x1);
                }
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == NV_XP_PL_LINK_CONFIG_0 && self.busy_cfg0_reads > 0 {
                    self.saw_busy_cfg0_write = true;
                }
                self.inner.write32(offset, value)
            }
        }
        let mut busy_settles = BusyInitCfg0Io {
            inner: LegacyBifMock::pascal_p4_gen1(), // `cfg0` starts at Gen3 mismatch while `lcs` is Gen1
            busy_cfg0_reads: 3,
            saw_busy_cfg0_write: false,
        };
        let res_busy_settles = apply_legacy_bif_link_speed_with_upstream(
            LegacyBifChip::Gp102ToGp104,
            4,
            || 1,
            |_| 0,
            &mut busy_settles,
            |_| {},
        );
        assert_eq!(
            res_busy_settles,
            Ok(Some((PcieSpeed::Gen1, PcieSpeed::Gen3, PcieSpeed::Gen3)))
        );
        assert!(!busy_settles.saw_busy_cfg0_write);
        assert_eq!(busy_settles.inner.write_counts[1], 2); // ASPM cleared & restored cleanly

        let mut stuck_busy_cfg0 = LegacyBifMock::pascal_p4_gen1();
        stuck_busy_cfg0.cfg0 = 0x000c_5801; // busy directive + mismatched Gen3 rate
        let res_stuck_cfg0 = apply_legacy_bif_link_speed_with_upstream(
            LegacyBifChip::Gp102ToGp104,
            4,
            || 1,
            |_| 0,
            &mut stuck_busy_cfg0,
            |_| {},
        );
        assert_eq!(res_stuck_cfg0, Err(LegacyBifError::primary(NvStatus(0x65))));
        assert_eq!(stuck_busy_cfg0.cfg0, 0x000c_5801);
        assert_eq!(stuck_busy_cfg0.triggers, 0);

        //   (b) Transient `target` speed with `LINK_STATUS_TRAINING_BIT` still set, followed by
        //       settled `Gen1` fallback, must NOT report `Ok(Gen3)` or skip rollback.
        struct TransientTrainingIo {
            inner: LegacyBifMock,
            reads_since_trigger: u32,
        }
        impl RegisterIo for TransientTrainingIo {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if offset == NV_XVE_LINK_CONTROL_STATUS && self.inner.triggers > 0 {
                    self.reads_since_trigger += 1;
                    // On the first post-trigger check inside the loop, report transient Gen3
                    // with active training bit; on every subsequent check (and outer rollback)
                    // report settled Gen1.
                    if self.reads_since_trigger == 1 {
                        return Ok((16 << 20) | LINK_STATUS_TRAINING_BIT | (3 << 16));
                    }
                }
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                let res = self.inner.write32(offset, value);
                if offset == NV_XP_PL_LINK_CONFIG_0 && (value & 1) != 0 {
                    self.reads_since_trigger = 0;
                }
                res
            }
        }
        let mut transient_mock = LegacyBifMock::pascal_p4_gen1();
        transient_mock.promote_on_trigger = None;
        let mut transient = TransientTrainingIo {
            inner: transient_mock,
            reads_since_trigger: 0,
        };
        let mut transient_upstream = Some(1u32);
        let res_transient = apply_legacy_bif_link_speed_with_upstream(
            LegacyBifChip::Gp102ToGp104,
            4,
            || 1,
            |v| {
                transient_upstream = Some(v);
                0
            },
            &mut transient,
            |_| {},
        );
        assert_eq!(
            res_transient,
            Err(LegacyBifError::primary(NvStatus(0xffff)))
        );
        assert_eq!(transient_upstream, Some(1));
        assert_eq!(transient.inner.triggers, 11);
        assert_eq!(transient.inner.r88484, 0);
        assert_eq!(transient.inner.lcs2 & 0xf, 1);

        // 18. Regressions on settled training/cleanup, upstream TLS abort, and promotion preservation:
        //   (a) Failed training where each attempt initially flashes `TRAINING_BIT` before settling
        //       to Gen1 (allowing all 11 retries) and cleanup sees transient Gen3 (`TRAINING_BIT`
        //       set) must wait for CFG0 idle + settled Gen1 before writing CFG0 rate, and report
        //       cleanup timeout `0x65` if training never settles in cleanup.
        struct TransientThenSettledGen1Io {
            inner: LegacyBifMock,
            attempt_training_polls: u32,
            in_cleanup_polls_left: u32,
            attempt11_settled_reads: u32,
            in_cleanup_phase: bool,
        }
        impl RegisterIo for TransientThenSettledGen1Io {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if offset == NV_XP_PL_LINK_CONFIG_0
                    && self.inner.triggers == 11
                    && self.attempt11_settled_reads > 0
                {
                    self.in_cleanup_phase = true;
                }
                if offset == NV_XVE_LINK_CONTROL_STATUS && self.inner.triggers > 0 {
                    if self.attempt_training_polls > 0 {
                        self.attempt_training_polls -= 1;
                        return Ok((16 << 20) | LINK_STATUS_TRAINING_BIT | (3 << 16));
                    }
                    if self.in_cleanup_phase && self.in_cleanup_polls_left > 0 {
                        self.in_cleanup_polls_left -= 1;
                        return Ok((16 << 20) | LINK_STATUS_TRAINING_BIT | (3 << 16));
                    }
                    if self.inner.triggers == 11 {
                        self.attempt11_settled_reads += 1;
                    }
                }
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                let res = self.inner.write32(offset, value);
                if offset == NV_XP_PL_LINK_CONFIG_0 && (value & 1) != 0 {
                    self.attempt_training_polls = 1;
                }
                res
            }
        }
        let mut rollback_settle_mock = LegacyBifMock::pascal_p4_gen1();
        rollback_settle_mock.promote_on_trigger = None;
        let mut rollback_settle = TransientThenSettledGen1Io {
            inner: rollback_settle_mock,
            attempt_training_polls: 0,
            in_cleanup_polls_left: 2,
            attempt11_settled_reads: 0,
            in_cleanup_phase: false,
        };
        let res_rollback_settle = apply_legacy_bif_link_speed_with_upstream(
            LegacyBifChip::Gp102ToGp104,
            4,
            || 4,
            |_| 0,
            &mut rollback_settle,
            |_| {},
        );
        assert_eq!(
            res_rollback_settle,
            Err(LegacyBifError::primary(NvStatus(0xffff)))
        );
        assert_eq!(rollback_settle.inner.triggers, 11);
        assert_eq!(rollback_settle.in_cleanup_polls_left, 0);
        assert_eq!((rollback_settle.inner.cfg0 >> 18) & 0x3, 2); // settled Gen1 rate

        let mut stuck_train_mock = LegacyBifMock::pascal_p4_gen1();
        stuck_train_mock.promote_on_trigger = None;
        let mut stuck_train = TransientThenSettledGen1Io {
            inner: stuck_train_mock,
            attempt_training_polls: 0,
            in_cleanup_polls_left: 250,
            attempt11_settled_reads: 0,
            in_cleanup_phase: false,
        };
        let res_stuck_train = apply_legacy_bif_link_speed_with_upstream(
            LegacyBifChip::Gp102ToGp104,
            4,
            || 4,
            |_| 0,
            &mut stuck_train,
            |_| {},
        );
        assert_eq!(
            res_stuck_train,
            Err(LegacyBifError {
                status: NvStatus(0xffff),
                cleanup_status: Some(NvStatus(0x65)),
            })
        );
        assert_eq!(stuck_train.inner.triggers, 11);
        assert!(stuck_train.in_cleanup_phase);

        //   (d) Delayed training completion after single XP trigger waits for `TRAINING_BIT` to
        //       clear instead of firing a second trigger while training is active.
        struct DelayedTrainingSuccessIo {
            inner: LegacyBifMock,
            training_polls_left: u32,
        }
        impl RegisterIo for DelayedTrainingSuccessIo {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if offset == NV_XVE_LINK_CONTROL_STATUS
                    && self.inner.triggers > 0
                    && self.training_polls_left > 0
                {
                    self.training_polls_left -= 1;
                    return Ok((16 << 20) | LINK_STATUS_TRAINING_BIT | (1 << 16));
                }
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                self.inner.write32(offset, value)
            }
        }
        let mut delayed_ok = DelayedTrainingSuccessIo {
            inner: LegacyBifMock::pascal_p4_gen1(),
            training_polls_left: 3,
        };
        let res_delayed = apply_legacy_bif_link_speed_with_upstream(
            LegacyBifChip::Gp102ToGp104,
            4,
            || 4,
            |_| 0,
            &mut delayed_ok,
            |_| {},
        );
        assert_eq!(
            res_delayed,
            Ok(Some((PcieSpeed::Gen1, PcieSpeed::Gen3, PcieSpeed::Gen3)))
        );
        assert_eq!(delayed_ok.training_polls_left, 0);
        assert_eq!(delayed_ok.inner.triggers, 1);

        //   (e) `set_upstream_tls` failure on override path aborts before touching endpoint `lcs2`.
        let mut tls_write_fail_regs = MockBifRegs {
            lcs: (16 << 20) | (1 << 16),
            lcs2: 1,
        };
        assert_eq!(
            apply_pcie_gen_override_checked(
                3,
                PcieSpeed::Gen3,
                4,
                || 1,
                |_| -16,
                &mut tls_write_fail_regs,
                |_| {},
            ),
            Err(LegacyBifError::primary(NvStatus(0x56)))
        );
        assert_eq!(tls_write_fail_regs.lcs2, 1);

        //   (f) Post-promotion cleanup failure (`NV_XVE_LINK_CONTROL_STATUS` ASPM restore write fails
        //       and a subsequent LCS read sees transient training or fails) must NOT roll back
        //       upstream TLS or endpoint prerequisites because promotion already succeeded.
        struct PostPromoCleanupFailIo {
            inner: LegacyBifMock,
            promoted_once: bool,
        }
        impl RegisterIo for PostPromoCleanupFailIo {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if offset == NV_XVE_LINK_CONTROL_STATUS && self.promoted_once {
                    return Err(NvStatus(0x56));
                }
                let val = self.inner.read32(offset);
                if offset == NV_XVE_LINK_CONTROL_STATUS
                    && self.inner.triggers > 0
                    && val.is_ok_and(|v| ((v >> 16) & 0xf) == 3)
                {
                    self.promoted_once = true;
                }
                val
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                self.inner.write32(offset, value)
            }
        }
        let mut post_promo_mock = LegacyBifMock::pascal_p4_gen1();
        post_promo_mock.fail_write_offset = Some((NV_XVE_LINK_CONTROL_STATUS, 1));
        let mut post_promo = PostPromoCleanupFailIo {
            inner: post_promo_mock,
            promoted_once: false,
        };
        let mut post_promo_tls = 1u32;
        let init_post_promo_tls = post_promo_tls as i32;
        let res_post_promo = apply_legacy_bif_link_speed_with_upstream(
            LegacyBifChip::Gp102ToGp104,
            4,
            || init_post_promo_tls,
            |v| {
                post_promo_tls = v;
                0
            },
            &mut post_promo,
            |_| {},
        );
        assert_eq!(
            res_post_promo,
            Err(LegacyBifError {
                status: NvStatus(0x56),
                cleanup_status: Some(NvStatus(0x56)),
            })
        );
        assert!(post_promo.promoted_once);
        assert_eq!(post_promo_tls, 3);
        assert_eq!(post_promo.inner.r88484, 0x11b);
        assert_eq!(post_promo.inner.lcs2 & 0xf, 3);

        //   (b) Entry training / CFG0-wait speed fallback from transient Gen3 to settled Gen1 must
        //       not take the `before >= target` no-op shortcut, and must train to Gen3.
        struct StaleEntryAndCfg0FallbackIo {
            inner: LegacyBifMock,
            entry_training_polls: u32,
            cfg0_busy_polls: u32,
            fallback_to_gen1_once_idle: bool,
        }
        impl RegisterIo for StaleEntryAndCfg0FallbackIo {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if offset == NV_XVE_LINK_CONTROL_STATUS && self.inner.triggers == 0 {
                    if self.entry_training_polls > 0 {
                        self.entry_training_polls -= 1;
                        return Ok((16 << 20) | LINK_STATUS_TRAINING_BIT | (3 << 16));
                    }
                    if self.fallback_to_gen1_once_idle && self.cfg0_busy_polls > 0 {
                        return Ok((16 << 20) | (3 << 16)); // settled Gen3 before CFG0 finishes
                    }
                }
                if offset == NV_XP_PL_LINK_CONFIG_0 && self.cfg0_busy_polls > 0 {
                    self.cfg0_busy_polls -= 1;
                    return Ok(self.inner.cfg0 | 0x1);
                }
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                self.inner.write32(offset, value)
            }
        }
        let mut stale_entry = StaleEntryAndCfg0FallbackIo {
            inner: LegacyBifMock::pascal_p4_gen1(),
            entry_training_polls: 2,
            cfg0_busy_polls: 2,
            fallback_to_gen1_once_idle: true,
        };
        let res_stale_entry = apply_legacy_bif_link_speed_with_upstream(
            LegacyBifChip::Gp102ToGp104,
            4,
            || 4,
            |_| 0,
            &mut stale_entry,
            |_| {},
        );
        assert_eq!(
            res_stale_entry,
            Ok(Some((PcieSpeed::Gen1, PcieSpeed::Gen3, PcieSpeed::Gen3)))
        );
        assert_eq!(stale_entry.inner.triggers, 1);

        //   (c) Upstream TLS read error (`< 0`) fails before modifying upstream TLS or training
        //       and rolls back prerequisites (plus returns `None` on override path).
        let mut upstream_read_fail = LegacyBifMock::pascal_p4_gen1();
        let mut upstream_set_called = false;
        let res_tls_read_fail = apply_legacy_bif_link_speed_with_upstream(
            LegacyBifChip::Gp102ToGp104,
            4,
            || -5,
            |_| {
                upstream_set_called = true;
                0
            },
            &mut upstream_read_fail,
            |_| {},
        );
        assert_eq!(
            res_tls_read_fail,
            Err(LegacyBifError::primary(NvStatus(0x56)))
        );
        assert!(!upstream_set_called);
        assert_eq!(upstream_read_fail.triggers, 0);
        assert_eq!(upstream_read_fail.r8c300, 0x10);
        assert_eq!(upstream_read_fail.r88484, 0);

        let mut override_regs = MockBifRegs {
            lcs: (16 << 20) | (1 << 16),
            lcs2: 1,
        };
        assert_eq!(
            apply_pcie_gen_override_checked(
                3,
                PcieSpeed::Gen3,
                4,
                || -5,
                |_| {
                    upstream_set_called = true;
                    0
                },
                &mut override_regs,
                |_| {},
            ),
            Err(LegacyBifError::primary(NvStatus(0x56)))
        );
        assert!(!upstream_set_called);
        assert_eq!(override_regs.lcs2, 1);

        //   (d) Retrain settling below effective target restores bridge TLS and endpoint LCS2
        //       BEFORE issuing a single settled recovery retrain, and returns `Err(0x65)`.
        struct OrderedShortfallRegs<'a> {
            lcs: u32,
            lcs2: u32,
            recovery_training_polls: u32,
            bridge_tls: &'a core::cell::Cell<u32>,
            bridge_restored_before_recovery_retrain: bool,
            endpoint_restored_before_recovery_retrain: bool,
            retrains: u32,
            fail_endpoint_restore: bool,
        }
        impl RegisterIo for OrderedShortfallRegs<'_> {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS => {
                        if self.retrains == 2 && self.recovery_training_polls > 0 {
                            self.recovery_training_polls -= 1;
                            if self.recovery_training_polls == 0 {
                                self.lcs &= !LINK_STATUS_TRAINING_BIT;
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
                        if self.retrains == 1 && (value & 0xf) == 1 && self.fail_endpoint_restore {
                            return Err(NvStatus(0x1f));
                        }
                        self.lcs2 = value;
                    }
                    NV_XVE_LINK_CONTROL_STATUS if (value & LINK_CTRL_RETRAIN_BIT) != 0 => {
                        self.retrains += 1;
                        if self.retrains == 2 {
                            self.bridge_restored_before_recovery_retrain =
                                self.bridge_tls.get() == 1;
                            self.endpoint_restored_before_recovery_retrain = (self.lcs2 & 0xf) == 1;
                            self.lcs |= LINK_STATUS_TRAINING_BIT;
                        }
                    }
                    _ => {}
                }
                Ok(())
            }
        }
        let bridge_tls_cell = core::cell::Cell::new(1u32);
        let mut shortfall_regs = OrderedShortfallRegs {
            lcs: (16 << 20) | (1 << 16),
            lcs2: 1,
            recovery_training_polls: 2,
            bridge_tls: &bridge_tls_cell,
            bridge_restored_before_recovery_retrain: false,
            endpoint_restored_before_recovery_retrain: false,
            retrains: 0,
            fail_endpoint_restore: false,
        };
        let mut tls_history = [0u32; 4];
        let mut tls_count = 0usize;
        assert_eq!(
            apply_pcie_gen_override_checked(
                3,
                PcieSpeed::Gen3,
                4,
                || 1,
                |target| {
                    tls_history[tls_count] = target;
                    tls_count += 1;
                    bridge_tls_cell.set(target);
                    0
                },
                &mut shortfall_regs,
                |_| {},
            ),
            Err(LegacyBifError::primary(NvStatus(0x65)))
        );
        assert_eq!(&tls_history[..tls_count], &[3, 1]);
        assert_eq!(shortfall_regs.lcs2 & 0xf, 1);
        assert_eq!(shortfall_regs.retrains, 2);
        assert!(shortfall_regs.bridge_restored_before_recovery_retrain);
        assert!(shortfall_regs.endpoint_restored_before_recovery_retrain);
        assert_eq!(shortfall_regs.recovery_training_polls, 0);
        assert_eq!(shortfall_regs.lcs & LINK_STATUS_TRAINING_BIT, 0);

        //   (e) Failed endpoint LCS2 restore on settled shortfall still restores bridge TLS
        //       independently, skips the recovery retrain strobe, and reports `cleanup_status`.
        let ep_bridge_tls = core::cell::Cell::new(1u32);
        let mut ep_fail_regs = OrderedShortfallRegs {
            lcs: (16 << 20) | (1 << 16),
            lcs2: 1,
            recovery_training_polls: 0,
            bridge_tls: &ep_bridge_tls,
            bridge_restored_before_recovery_retrain: false,
            endpoint_restored_before_recovery_retrain: false,
            retrains: 0,
            fail_endpoint_restore: true,
        };
        let mut ep_tls_history = [0u32; 4];
        let mut ep_tls_count = 0usize;
        assert_eq!(
            apply_pcie_gen_override_checked(
                3,
                PcieSpeed::Gen3,
                4,
                || 1,
                |target| {
                    ep_tls_history[ep_tls_count] = target;
                    ep_tls_count += 1;
                    0
                },
                &mut ep_fail_regs,
                |_| {},
            ),
            Err(LegacyBifError {
                status: NvStatus(0x65),
                cleanup_status: Some(NvStatus(0x1f)),
            })
        );
        assert_eq!(&ep_tls_history[..ep_tls_count], &[3, 1]);
        assert_eq!(ep_fail_regs.lcs2 & 0xf, 3);
        assert_eq!(ep_fail_regs.retrains, 1);

        //   (f) Failed bridge TLS restore on settled shortfall still restores endpoint LCS2,
        //       settles recovery retrain, and surfaces bridge restore error in `cleanup_status`.
        let br_bridge_tls = core::cell::Cell::new(1u32);
        let mut br_fail_regs = OrderedShortfallRegs {
            lcs: (16 << 20) | (1 << 16),
            lcs2: 1,
            recovery_training_polls: 1,
            bridge_tls: &br_bridge_tls,
            bridge_restored_before_recovery_retrain: false,
            endpoint_restored_before_recovery_retrain: false,
            retrains: 0,
            fail_endpoint_restore: false,
        };
        assert_eq!(
            apply_pcie_gen_override_checked(
                3,
                PcieSpeed::Gen3,
                4,
                || 1,
                |target| if target == 1 { -5 } else { 0 },
                &mut br_fail_regs,
                |_| {},
            ),
            Err(LegacyBifError {
                status: NvStatus(0x65),
                cleanup_status: Some(NvStatus(0x56)),
            })
        );
        assert_eq!(br_fail_regs.lcs2 & 0xf, 1);
        assert_eq!(br_fail_regs.retrains, 2);
        assert_eq!(br_fail_regs.recovery_training_polls, 0);
    }

    #[test]
    fn override_waits_for_settled_link_speed_before_early_return() {
        struct SettlingRegs {
            training_polls: u32,
            settled_speed: u32,
            polls: u32,
        }
        impl RegisterIo for SettlingRegs {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if offset == NV_XVE_LINK_CONTROL_STATUS {
                    self.polls += 1;
                    if self.training_polls > 0 {
                        self.training_polls -= 1;
                        return Ok((16 << 20) | (3 << 16) | LINK_STATUS_TRAINING_BIT);
                    }
                    return Ok((16 << 20) | (self.settled_speed << 16));
                }
                Ok(0)
            }
            fn write32(&mut self, _offset: u32, _value: u32) -> Result<(), NvStatus> {
                Ok(())
            }
        }

        // Link starts in training at Gen3, settles at Gen3 -> early return after waiting.
        let mut settled_gen3 = SettlingRegs {
            training_polls: 2,
            settled_speed: 3,
            polls: 0,
        };
        assert_eq!(
            apply_pcie_gen_override_checked(
                3,
                PcieSpeed::Gen3,
                4,
                || 3,
                |_| 0,
                &mut settled_gen3,
                |_| {},
            ),
            Ok(Some((PcieSpeed::Gen3, PcieSpeed::Gen3, PcieSpeed::Gen3)))
        );
        assert_eq!(settled_gen3.polls, 3);

        // Training never clears -> fails with timeout (0x65) instead of returning early success.
        let mut stuck_training = SettlingRegs {
            training_polls: u32::MAX,
            settled_speed: 3,
            polls: 0,
        };
        assert_eq!(
            apply_pcie_gen_override_checked(
                3,
                PcieSpeed::Gen3,
                4,
                || 3,
                |_| 0,
                &mut stuck_training,
                |_| {},
            ),
            Err(LegacyBifError::primary(NvStatus(0x65)))
        );
    }

    #[test]
    fn override_preserves_gen6_upstream_tls_on_failed_retrain() {
        struct StuckAfterRetrainRegs {
            lcs: u32,
            lcs2: u32,
            retrains: u32,
        }
        impl RegisterIo for StuckAfterRetrainRegs {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                read_lcs_pair(offset, self.lcs, self.lcs2)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS_2 => {
                        self.lcs2 = value;
                        Ok(())
                    }
                    NV_XVE_LINK_CONTROL_STATUS => {
                        if (value & LINK_CTRL_RETRAIN_BIT) != 0 {
                            self.retrains += 1;
                            // First retrain fails to reach Gen3 (stays Gen1); recovery settles.
                            self.lcs = (16 << 20) | (1 << 16);
                        }
                        Ok(())
                    }
                    _ => Ok(()),
                }
            }
        }

        let mut regs = StuckAfterRetrainRegs {
            lcs: (16 << 20) | (1 << 16),
            lcs2: 1,
            retrains: 0,
        };
        let mut upstream_tls = 6u32;
        let init_tls = upstream_tls as i32;
        let mut upstream_writes = 0u32;
        assert_eq!(
            apply_pcie_gen_override_checked(
                3,
                PcieSpeed::Gen3,
                6,
                || init_tls,
                |v| {
                    upstream_writes += 1;
                    upstream_tls = v;
                    0
                },
                &mut regs,
                |_| {},
            ),
            Err(LegacyBifError::primary(NvStatus(0x65)))
        );
        assert_eq!(upstream_tls, 6);
        assert_eq!(upstream_writes, 0);
        assert_eq!(regs.lcs2 & 0xf, 1);
        assert_eq!(regs.retrains, 2);
    }

    #[test]
    fn retrain_decodes_speed_from_settled_sample_without_second_read() {
        struct SingleSettledReadRegs {
            lcs2: u32,
            post_strobe_reads: u32,
            retrains: u32,
        }
        impl RegisterIo for SingleSettledReadRegs {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS => {
                        if self.retrains == 0 {
                            return Ok((16 << 20) | (1 << 16));
                        }
                        self.post_strobe_reads += 1;
                        if self.post_strobe_reads == 1 {
                            // First read after retrain strobe is settled at Gen3.
                            Ok((16 << 20) | (3 << 16))
                        } else {
                            // Any extra second read would observe re-entered training at Gen1.
                            Ok((16 << 20) | (1 << 16) | LINK_STATUS_TRAINING_BIT)
                        }
                    }
                    NV_XVE_LINK_CONTROL_STATUS_2 => Ok(self.lcs2),
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS_2 => {
                        self.lcs2 = value;
                        Ok(())
                    }
                    NV_XVE_LINK_CONTROL_STATUS => {
                        if (value & LINK_CTRL_RETRAIN_BIT) != 0 {
                            self.retrains += 1;
                        }
                        Ok(())
                    }
                    _ => Ok(()),
                }
            }
        }

        let mut regs = SingleSettledReadRegs {
            lcs2: 1,
            post_strobe_reads: 0,
            retrains: 0,
        };
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        assert_eq!(
            bif.force_link_speed_with_retrain(&mut regs, PcieSpeed::Gen3, PcieSpeed::Gen3, |_| {}),
            Ok((PcieSpeed::Gen1, PcieSpeed::Gen3))
        );
        assert_eq!(regs.post_strobe_reads, 1);
    }

    #[test]
    fn override_partial_promotion_gen3_settles_gen2_rolls_back_cleanly() {
        struct PartialPromotionRegs {
            lcs: u32,
            lcs2: u32,
            retrains: u32,
        }
        impl RegisterIo for PartialPromotionRegs {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                read_lcs_pair(offset, self.lcs, self.lcs2)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS_2 => {
                        self.lcs2 = value;
                        Ok(())
                    }
                    NV_XVE_LINK_CONTROL_STATUS => {
                        if (value & LINK_CTRL_RETRAIN_BIT) != 0 {
                            self.retrains += 1;
                            // First retrain only reaches Gen2 (short of Gen3); rollback returns Gen1.
                            self.lcs = if self.retrains == 1 {
                                (16 << 20) | (2 << 16)
                            } else {
                                (16 << 20) | (1 << 16)
                            };
                        }
                        Ok(())
                    }
                    _ => Ok(()),
                }
            }
        }

        let mut regs = PartialPromotionRegs {
            lcs: (16 << 20) | (1 << 16),
            lcs2: 1,
            retrains: 0,
        };
        let mut upstream_tls = 1u32;
        let init_tls = upstream_tls as i32;
        assert_eq!(
            apply_pcie_gen_override_checked(
                3,
                PcieSpeed::Gen3,
                3,
                || init_tls,
                |v| {
                    upstream_tls = v;
                    0
                },
                &mut regs,
                |_| {},
            ),
            Err(LegacyBifError {
                status: NvStatus(0x65),
                cleanup_status: None,
            })
        );
        assert_eq!(upstream_tls, 1);
        assert_eq!(regs.lcs2 & 0xf, 1);
        assert_eq!((regs.lcs >> 16) & 0xf, 1);
        assert_eq!(regs.retrains, 2);
    }

    #[test]
    fn override_zero_upstream_tls_never_written_and_recovery_waits_for_idle() {
        // 1. Zero upstream TLS (unprogrammed/unrestorable) must never be written on the override
        //    path, matching the automatic legacy BIF path.
        struct FailRetrainRegs {
            lcs: u32,
            lcs2: u32,
        }
        impl RegisterIo for FailRetrainRegs {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                read_lcs_pair(offset, self.lcs, self.lcs2)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == NV_XVE_LINK_CONTROL_STATUS_2 {
                    self.lcs2 = value;
                }
                Ok(())
            }
        }
        let mut regs = FailRetrainRegs {
            lcs: (16 << 20) | (1 << 16),
            lcs2: 1,
        };
        let mut writes = 0u32;
        let res = apply_pcie_gen_override_checked(
            3,
            PcieSpeed::Gen3,
            3,
            || 0,
            |_| {
                writes += 1;
                0
            },
            &mut regs,
            |_| {},
        );
        assert_eq!(
            res,
            Err(LegacyBifError {
                status: NvStatus(0x65),
                cleanup_status: None,
            })
        );
        assert_eq!(writes, 0);

        // 2. When initial training times out and clears during recovery wait, rollback waits for
        //    training idle before issuing recovery retrain and verifies the settled speed.
        struct DelayedIdleRecoveryRegs {
            lcs: u32,
            lcs2: u32,
            busy_reads: u32,
            retrains: u32,
            strobed_while_busy: bool,
        }
        impl RegisterIo for DelayedIdleRecoveryRegs {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS => {
                        if self.busy_reads > 0 {
                            self.busy_reads -= 1;
                            if self.busy_reads == 0 {
                                self.lcs &= !LINK_STATUS_TRAINING_BIT;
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
                        self.lcs2 = value;
                        Ok(())
                    }
                    NV_XVE_LINK_CONTROL_STATUS => {
                        if (value & LINK_CTRL_RETRAIN_BIT) != 0 {
                            if (self.lcs & LINK_STATUS_TRAINING_BIT) != 0 {
                                self.strobed_while_busy = true;
                            }
                            self.retrains += 1;
                            if self.retrains == 1 {
                                // Stay busy past the 200-poll initial wait, then settle at Gen2.
                                self.busy_reads = 205;
                                self.lcs = (16 << 20) | (2 << 16) | LINK_STATUS_TRAINING_BIT;
                            } else {
                                // Recovery retrain settles cleanly at Gen1.
                                self.lcs = (16 << 20) | (1 << 16);
                            }
                        }
                        Ok(())
                    }
                    _ => Ok(()),
                }
            }
        }
        let mut delayed = DelayedIdleRecoveryRegs {
            lcs: (16 << 20) | (1 << 16),
            lcs2: 1,
            busy_reads: 0,
            retrains: 0,
            strobed_while_busy: false,
        };
        let mut bridge_tls = 1u32;
        let res2 = apply_pcie_gen_override_checked(
            3,
            PcieSpeed::Gen3,
            3,
            || 1,
            |v| {
                bridge_tls = v;
                0
            },
            &mut delayed,
            |_| {},
        );
        assert_eq!(
            res2,
            Err(LegacyBifError {
                status: NvStatus(0x65),
                cleanup_status: None,
            })
        );
        assert!(!delayed.strobed_while_busy);
        assert_eq!(delayed.retrains, 2);
        assert_eq!(bridge_tls, 1);
        assert_eq!(delayed.lcs2 & 0xf, 1);
        assert_eq!((delayed.lcs >> 16) & 0xf, 1);
    }

    #[test]
    fn automatic_legacy_bif_partial_promotion_recovers_back_to_initial_speed() {
        // Automatic path requesting Gen3 from Gen1 settles partially at Gen2 on all 11 attempts;
        // rollback must restore upstream TLS + LCS2, trigger XP recovery back to Gen1, and leave
        // CFG0, LCS2, upstream TLS, and negotiated link speed coherently at Gen1.
        struct AutoPartialMock {
            regs: [u32; 16],
            xp_triggers: u32,
            recover_to_gen1: bool,
        }
        impl AutoPartialMock {
            fn idx(offset: u32) -> Option<usize> {
                Some(match offset {
                    NV_XVE_LINK_CONTROL_STATUS => 0,
                    NV_XVE_LINK_CONTROL_STATUS_2 => 1,
                    NV_XVE_DEVICE_CONTROL_STATUS => 2,
                    NV_XVE_PRIV_XV_0 => 3,
                    NV_XVE_PRIV_MISC_1 => 4,
                    NV_XVE_PRIV_MISC_2 => 5,
                    NV_XVE_PRIV_XV_708 => 6,
                    NV_XP_DL_MGR_0 => 7,
                    NV_XP_CYA_8B940 => 8,
                    NV_XP_PL_LINK_CONFIG_0 => 9,
                    NV_XP_PL_CYA_0 => 10,
                    NV_XP_PL_CYA_1 => 11,
                    NV_XP_CYA_8C300 => 12,
                    NV_XP_CYA_8C384 => 13,
                    NV_THERM_PCIE_GEN_CTRL => 14,
                    NV_XVE_PRIV_XV_BLKCG2_PCIE => 15,
                    _ => return None,
                })
            }
            fn new(recover_to_gen1: bool) -> Self {
                let mut regs = [0u32; 16];
                regs[0] = (16 << 20) | (1 << 16); // Gen1 x16
                regs[1] = 1; // LCS2 target Gen1
                regs[9] = 0x0040_0000; // CFG0 Gen1 x16 idle
                regs[10] = 0x0000_0000; // NV_XP_PL_CYA_0 (0x8c1c0) straps: Gen3 capable
                regs[15] = (1 << 12) | 1; // NV_XVE_PRIV_XV_BLKCG2_PCIE: Gen2 + Gen3 capable
                Self {
                    regs,
                    xp_triggers: 0,
                    recover_to_gen1,
                }
            }
        }
        impl RegisterIo for AutoPartialMock {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                Ok(Self::idx(offset).map_or(0, |i| self.regs[i]))
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if let Some(i) = Self::idx(offset) {
                    if offset == NV_XP_PL_LINK_CONFIG_0 && (value & 0x1) != 0 {
                        self.xp_triggers += 1;
                        let rate_bits = value & 0x000c_0000;
                        if rate_bits == pascal_link_rate_bits(PcieSpeed::Gen3) {
                            // Partial promotion: settles at Gen2 instead of Gen3.
                            self.regs[0] = (16 << 20) | (2 << 16);
                        } else if rate_bits == pascal_link_rate_bits(PcieSpeed::Gen1)
                            && self.recover_to_gen1
                        {
                            self.regs[0] = (16 << 20) | (1 << 16);
                        }
                        self.regs[i] = value & !0x1f;
                    } else {
                        self.regs[i] = value;
                    }
                }
                Ok(())
            }
        }

        // Case A: recovery XP link change returns link cleanly to Gen1.
        let mut mock_ok = AutoPartialMock::new(true);
        let mut bridge_tls = 1u32;
        let res_ok = apply_legacy_bif_link_speed_with_upstream(
            LegacyBifChip::Gp102ToGp104,
            3,
            || 1,
            |v| {
                bridge_tls = v;
                0
            },
            &mut mock_ok,
            |_| {},
        );
        assert_eq!(
            res_ok,
            Err(LegacyBifError {
                status: NvStatus(0xffff),
                cleanup_status: None,
            })
        );
        assert_eq!(bridge_tls, 1);
        assert_eq!(mock_ok.regs[1] & 0xf, 1);
        assert_eq!((mock_ok.regs[0] >> 16) & 0xf, 1);
        assert_eq!(
            mock_ok.regs[9] & 0x000c_0000,
            pascal_link_rate_bits(PcieSpeed::Gen1)
        );
        assert_eq!(mock_ok.xp_triggers, 12); // 11 Gen3 attempts + 1 Gen1 recovery

        // Case B: recovery XP link change stays stuck at Gen2 -> normalizes CFG0 to settled Gen2
        // and reports cleanup error `0x65`.
        let mut mock_stuck = AutoPartialMock::new(false);
        let mut bridge_tls2 = 1u32;
        let res_stuck = apply_legacy_bif_link_speed_with_upstream(
            LegacyBifChip::Gp102ToGp104,
            3,
            || 1,
            |v| {
                bridge_tls2 = v;
                0
            },
            &mut mock_stuck,
            |_| {},
        );
        assert_eq!(
            res_stuck,
            Err(LegacyBifError {
                status: NvStatus(0xffff),
                cleanup_status: Some(NvStatus(0x65)),
            })
        );
        assert_eq!(bridge_tls2, 1);
        assert_eq!(mock_stuck.regs[1] & 0xf, 1);
        assert_eq!(
            mock_stuck.regs[9] & 0x000c_0000,
            pascal_link_rate_bits(PcieSpeed::Gen2)
        );

        // Case C: inner upstream TLS restore fails once (-5); outer rollback retries and succeeds,
        // clearing the recovered TLS cleanup error while preserving the primary failure status.
        let mut mock_retry = AutoPartialMock::new(true);
        let mut bridge_tls3 = 1u32;
        let mut restore_attempts = 0u32;
        let res_retry = apply_legacy_bif_link_speed_with_upstream(
            LegacyBifChip::Gp102ToGp104,
            3,
            || 1,
            |v| {
                if v == 1 {
                    restore_attempts += 1;
                    if restore_attempts == 1 {
                        return -5;
                    }
                }
                bridge_tls3 = v;
                0
            },
            &mut mock_retry,
            |_| {},
        );
        assert_eq!(
            res_retry,
            Err(LegacyBifError {
                status: NvStatus(0xffff),
                cleanup_status: None,
            })
        );
        assert_eq!(restore_attempts, 2);
        assert_eq!(bridge_tls3, 1);

        // Case D: inner AND outer upstream TLS restores both fail (-5); cleanup_status stays Some(0x56).
        let mut mock_tls_fail = AutoPartialMock::new(true);
        let mut tls_fail_attempts = 0u32;
        let res_tls_fail = apply_legacy_bif_link_speed_with_upstream(
            LegacyBifChip::Gp102ToGp104,
            3,
            || 1,
            |v| {
                if v == 1 {
                    tls_fail_attempts += 1;
                    return -5;
                }
                0
            },
            &mut mock_tls_fail,
            |_| {},
        );
        assert_eq!(
            res_tls_fail,
            Err(LegacyBifError {
                status: NvStatus(0xffff),
                cleanup_status: Some(NvStatus(0x56)),
            })
        );
        assert_eq!(tls_fail_attempts, 2);
    }

    #[test]
    fn legacy_bif_override_rejects_out_of_range_req_gen_without_register_access() {
        struct PanicIo;
        impl RegisterIo for PanicIo {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                panic!("unexpected read32({offset:#x}) for invalid req_gen");
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                panic!("unexpected write32({offset:#x}, {value:#x}) for invalid req_gen");
            }
        }

        for req in [0u32, 1, 6, 258, u32::MAX] {
            let mut io = PanicIo;
            let mut get_tls_called = false;
            let mut set_tls_called = false;
            let res = apply_legacy_bif_pcie_gen_override_with_upstream(
                LegacyBifChip::Gp102ToGp104,
                req,
                3,
                || {
                    get_tls_called = true;
                    1
                },
                |_| {
                    set_tls_called = true;
                    0
                },
                &mut io,
                |_| {},
            );
            assert_eq!(res, Ok(None), "req_gen={req} must be a no-op");
            assert!(
                !get_tls_called && !set_tls_called,
                "req_gen={req} must not touch upstream TLS"
            );
        }
    }

    #[test]
    fn automatic_legacy_bif_preserves_settled_before_when_training_restarts_before_xp_trigger() {
        struct RestartingTrainingMock {
            regs: [u32; 12],
            lcs_reads: usize,
            xp_triggers: usize,
            saw_gen1_recovery: bool,
        }
        impl RestartingTrainingMock {
            fn new() -> Self {
                Self {
                    regs: [
                        (16 << 20) | (1 << 16), // 0: LCS (Gen1 x16)
                        0x0000_0001,            // 1: LCS2 (Gen1)
                        0x0000_0000,            // 2: 0x8841c
                        0x0000_0020,            // 3: 0x8807c
                        0x0000_0000,            // 4: 0x88080
                        0x0000_0000,            // 5: 0x88150
                        0x0000_0000,            // 6: 0x88484
                        0x0000_0000,            // 7: 0x88708
                        0x0000_0000,            // 8: 0x8b8c0
                        0x0008_0000,            // 9: CFG0 (Gen1 idle)
                        0x0000_0000,            // 10: CYA_0
                        0x0000_0000,            // 11: CYA_1
                    ],
                    lcs_reads: 0,
                    xp_triggers: 0,
                    saw_gen1_recovery: false,
                }
            }
        }
        impl RegisterIo for RestartingTrainingMock {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                Ok(match offset {
                    NV_XVE_PRIV_XV_BLKCG2_PCIE => (1 << 12) | 1,
                    NV_XVE_LINK_CONTROL_STATUS => {
                        self.lcs_reads += 1;
                        // Read 1 is initial `poll_settled_link_speed` (Gen1).
                        // Read 2 is the pre-CFG0 `poll_settled_link_speed` refresh (Gen1).
                        // Read 3 is `poll_link_training_clear` inside `trigger_pascal_xp_link_change`
                        // (after `NV_XVE_PRIV_XV_0` |= 0x180): simulate link training transiently
                        // active with a spurious Gen2 x8 state, then clear back to Gen1 x16 on Read 4.
                        if self.lcs_reads == 3 {
                            assert_eq!(self.regs[5] & 0x180, 0x180);
                            (8 << 20) | (2 << 16) | LINK_STATUS_TRAINING_BIT
                        } else {
                            self.regs[0]
                        }
                    }
                    NV_XVE_LINK_CONTROL_STATUS_2 => self.regs[1],
                    NV_XVE_PRIV_MISC_1 => self.regs[2],
                    NV_XVE_DEVICE_CAPABILITY => self.regs[3],
                    NV_XVE_DEVICE_CONTROL_STATUS => self.regs[4],
                    NV_XVE_PRIV_XV_0 => self.regs[5],
                    NV_XVE_PRIV_MISC_2 => self.regs[6],
                    NV_XVE_PRIV_XV_708 => self.regs[7],
                    NV_XP_DL_MGR_0 => self.regs[8],
                    NV_XP_PL_LINK_CONFIG_0 => self.regs[9],
                    NV_XP_PL_CYA_0 => self.regs[10],
                    NV_XP_PL_CYA_1 => self.regs[11],
                    _ => 0,
                })
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS => {
                        self.regs[0] =
                            (self.regs[0] & !LINK_CTRL_ASPM_MASK) | (value & LINK_CTRL_ASPM_MASK);
                    }
                    NV_XVE_LINK_CONTROL_STATUS_2 => self.regs[1] = value,
                    NV_XVE_PRIV_MISC_1 => self.regs[2] = value,
                    NV_XVE_DEVICE_CONTROL_STATUS => self.regs[4] = value,
                    NV_XVE_PRIV_XV_0 => self.regs[5] = value,
                    NV_XVE_PRIV_MISC_2 => self.regs[6] = value,
                    NV_XVE_PRIV_XV_708 => self.regs[7] = value,
                    NV_XP_DL_MGR_0 => self.regs[8] = value,
                    NV_XP_PL_LINK_CONFIG_0 => {
                        if (value & 0xf) == 1 {
                            self.xp_triggers += 1;
                            self.regs[9] = value & !0x1f;
                            if self.xp_triggers <= 11 {
                                // Forward attempts must use settled x16 width, not spurious x8 from Read 3.
                                assert_eq!(value & 0x0070_0000, pascal_lane_width_bits(16));
                                // Partial promotion to Gen2 during Gen3 attempts.
                                self.regs[0] = (16 << 20) | (2 << 16);
                            } else {
                                // Recovery attempt must target original Gen1 (rate bits 0x8_0000).
                                if (value & 0x000c_0000) == pascal_link_rate_bits(PcieSpeed::Gen1) {
                                    self.saw_gen1_recovery = true;
                                    self.regs[0] = (16 << 20) | (1 << 16);
                                }
                            }
                        } else {
                            self.regs[9] = value;
                        }
                    }
                    NV_XP_PL_CYA_0 => self.regs[10] = value,
                    NV_XP_PL_CYA_1 => self.regs[11] = value,
                    _ => {}
                }
                Ok(())
            }
        }

        let mut mock = RestartingTrainingMock::new();
        let mut bridge_tls = 1u32;
        let res = apply_legacy_bif_link_speed_with_upstream(
            LegacyBifChip::Gp102ToGp104,
            3,
            || 1,
            |v| {
                bridge_tls = v;
                0
            },
            &mut mock,
            |_| {},
        );
        assert_eq!(
            res,
            Err(LegacyBifError {
                status: NvStatus(0xffff),
                cleanup_status: None,
            })
        );
        assert!(mock.saw_gen1_recovery);
        assert_eq!(bridge_tls, 1);
        assert_eq!((mock.regs[0] >> 16) & 0xf, 1);
    }

    #[test]
    fn override_rollback_checks_original_negotiated_speed_not_lcs2_target() {
        struct HighTargetGen1Mock {
            lcs: u32,
            lcs2: u32,
            retrains: usize,
        }
        impl RegisterIo for HighTargetGen1Mock {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                read_lcs_pair(offset, self.lcs, self.lcs2)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS_2 => self.lcs2 = value,
                    NV_XVE_LINK_CONTROL_STATUS => {
                        if (value & LINK_CTRL_RETRAIN_BIT) != 0 {
                            self.retrains += 1;
                            // First retrain partially promotes Gen1 -> Gen2; rollback retrain
                            // stays stuck at Gen2 even though `orig_lcs2` targeted Gen3.
                            self.lcs = (16 << 20) | (2 << 16);
                        } else {
                            self.lcs = value;
                        }
                    }
                    _ => {}
                }
                Ok(())
            }
        }

        let mut mock = HighTargetGen1Mock {
            lcs: (16 << 20) | (1 << 16), // negotiated Gen1
            lcs2: 0xa3,                  // endpoint LCS2 already targeted Gen3
            retrains: 0,
        };
        let mut bridge_tls = 1u32;
        let res = apply_pcie_gen_override_checked(
            3,
            PcieSpeed::Gen3,
            3,
            || 1,
            |v| {
                bridge_tls = v;
                0
            },
            &mut mock,
            |_| {},
        );
        assert_eq!(
            res,
            Err(LegacyBifError {
                status: NvStatus(0x65),
                cleanup_status: Some(NvStatus(0x65)),
            })
        );
        assert_eq!(mock.retrains, 2);
        assert_eq!(mock.lcs2, 0xa3);
        assert_eq!(bridge_tls, 1);
    }

    #[test]
    fn override_rollback_rejects_downgrade_below_original_negotiated_speed() {
        struct DowngradeOnRollbackMock {
            lcs: u32,
            lcs2: u32,
            retrains: usize,
        }
        impl RegisterIo for DowngradeOnRollbackMock {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                read_lcs_pair(offset, self.lcs, self.lcs2)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS_2 => self.lcs2 = value,
                    NV_XVE_LINK_CONTROL_STATUS if (value & LINK_CTRL_RETRAIN_BIT) != 0 => {
                        self.retrains += 1;
                        // Forward Gen3 attempt stays at Gen2 (shortfall); rollback drops to Gen1.
                        self.lcs = if self.retrains == 1 {
                            (16 << 20) | (2 << 16)
                        } else {
                            (16 << 20) | (1 << 16)
                        };
                    }
                    _ => {}
                }
                Ok(())
            }
        }

        let mut mock = DowngradeOnRollbackMock {
            lcs: (16 << 20) | (2 << 16), // negotiated Gen2
            lcs2: 2,
            retrains: 0,
        };
        let mut bridge_tls = 2u32;
        let res = apply_pcie_gen_override_checked(
            3,
            PcieSpeed::Gen3,
            3,
            || 2,
            |v| {
                bridge_tls = v;
                0
            },
            &mut mock,
            |_| {},
        );
        assert_eq!(
            res,
            Err(LegacyBifError {
                status: NvStatus(0x65),
                cleanup_status: Some(NvStatus(0x65)),
            })
        );
        assert_eq!(mock.retrains, 2);
        assert_eq!(mock.lcs2, 2);
        assert_eq!(bridge_tls, 2);
    }

    #[test]
    fn retrain_waits_for_idle_before_forward_retrain_strobe() {
        struct InterleavedTrainingMock {
            lcs: u32,
            lcs2: u32,
            busy_reads_after_lcs2_write: u32,
            strobed_while_busy: bool,
            retrains: u32,
        }
        impl RegisterIo for InterleavedTrainingMock {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS => {
                        if self.busy_reads_after_lcs2_write > 0 {
                            self.busy_reads_after_lcs2_write -= 1;
                            if self.busy_reads_after_lcs2_write == 0 {
                                self.lcs &= !LINK_STATUS_TRAINING_BIT;
                            }
                        }
                        Ok(self.lcs)
                    }
                    _ => read_lcs_pair(offset, self.lcs, self.lcs2),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS_2 => {
                        self.lcs2 = value;
                        // Simulate unrelated link training starting after the initial settled
                        // sample and before the forward retrain strobe.
                        if (value & 0xf) == 3 {
                            self.lcs |= LINK_STATUS_TRAINING_BIT;
                            self.busy_reads_after_lcs2_write = 3;
                        }
                    }
                    NV_XVE_LINK_CONTROL_STATUS if (value & LINK_CTRL_RETRAIN_BIT) != 0 => {
                        if (self.lcs & LINK_STATUS_TRAINING_BIT) != 0 {
                            self.strobed_while_busy = true;
                        }
                        self.retrains += 1;
                        self.lcs = (16 << 20) | ((self.lcs2 & 0xf) << 16);
                    }
                    _ => {}
                }
                Ok(())
            }
        }

        let mut mock = InterleavedTrainingMock {
            lcs: (16 << 20) | (1 << 16),
            lcs2: 1,
            busy_reads_after_lcs2_write: 0,
            strobed_while_busy: false,
            retrains: 0,
        };
        let mut bridge_tls = 1u32;
        let res = apply_pcie_gen_override_checked(
            3,
            PcieSpeed::Gen3,
            3,
            || 1,
            |v| {
                bridge_tls = v;
                0
            },
            &mut mock,
            |_| {},
        );
        assert_eq!(
            res,
            Ok(Some((PcieSpeed::Gen1, PcieSpeed::Gen3, PcieSpeed::Gen3)))
        );
        assert!(!mock.strobed_while_busy);
        assert_eq!(mock.retrains, 1);
        assert_eq!(bridge_tls, 3);
    }

    #[test]
    fn retrain_delays_after_strobe_for_delayed_training_assertion() {
        use core::cell::Cell;

        struct DelayedTrainingAssertMock<'a> {
            lcs: u32,
            lcs2: u32,
            strobed: bool,
            post_strobe_delay_us: &'a Cell<u32>,
            training_reads_remaining: u32,
            retrains: u32,
        }
        impl RegisterIo for DelayedTrainingAssertMock<'_> {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS => {
                        if self.strobed && self.post_strobe_delay_us.get() > 0 {
                            if self.training_reads_remaining > 0 {
                                self.training_reads_remaining -= 1;
                                return Ok(self.lcs | LINK_STATUS_TRAINING_BIT);
                            }
                            self.lcs = (16 << 20) | ((self.lcs2 & 0xf) << 16);
                            self.strobed = false;
                        }
                        Ok(self.lcs)
                    }
                    _ => read_lcs_pair(offset, self.lcs, self.lcs2),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS_2 => self.lcs2 = value,
                    NV_XVE_LINK_CONTROL_STATUS if (value & LINK_CTRL_RETRAIN_BIT) != 0 => {
                        self.retrains += 1;
                        self.strobed = true;
                        self.post_strobe_delay_us.set(0);
                        self.training_reads_remaining = 2;
                    }
                    _ => {}
                }
                Ok(())
            }
        }

        let post_strobe_delay = Cell::new(0u32);
        let mut mock = DelayedTrainingAssertMock {
            lcs: (16 << 20) | (1 << 16),
            lcs2: 1,
            strobed: false,
            post_strobe_delay_us: &post_strobe_delay,
            training_reads_remaining: 0,
            retrains: 0,
        };
        let mut bridge_tls = 1u32;
        let res = apply_pcie_gen_override_checked(
            3,
            PcieSpeed::Gen3,
            3,
            || 1,
            |v| {
                bridge_tls = v;
                0
            },
            &mut mock,
            |us| post_strobe_delay.set(post_strobe_delay.get().saturating_add(us)),
        );
        assert_eq!(
            res,
            Ok(Some((PcieSpeed::Gen1, PcieSpeed::Gen3, PcieSpeed::Gen3)))
        );
        assert_eq!(mock.retrains, 1);
        assert_eq!(bridge_tls, 3);
    }

    #[test]
    fn partial_promotion_recovery_skips_xp_trigger_when_lcs2_restore_fails() {
        struct Lcs2RestoreFailMock {
            lcs: u32,
            lcs2: u32,
            cfg0: u32,
            cya0: u32,
            cya1: u32,
            dl_mgr: u32,
            priv_xv0: u32,
            fail_lcs2_restore: bool,
            xp_triggers: u32,
        }
        impl RegisterIo for Lcs2RestoreFailMock {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS => Ok(self.lcs),
                    NV_XVE_LINK_CONTROL_STATUS_2 => Ok(self.lcs2),
                    NV_XP_PL_LINK_CONFIG_0 => Ok(self.cfg0),
                    NV_XP_PL_CYA_0 => Ok(self.cya0),
                    NV_XP_PL_CYA_1 => Ok(self.cya1),
                    NV_XP_DL_MGR_0 => Ok(self.dl_mgr),
                    NV_XVE_PRIV_XV_0 => Ok(self.priv_xv0),
                    NV_XVE_PRIV_XV_BLKCG2_PCIE => Ok(0x1001),
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS_2 => {
                        if self.fail_lcs2_restore && (value & 0xf) == 1 {
                            return Err(NvStatus(0x55));
                        }
                        self.lcs2 = value;
                    }
                    NV_XP_PL_LINK_CONFIG_0 => {
                        if (value & 0x1) != 0 {
                            self.xp_triggers += 1;
                            // Partially promote Gen1 -> Gen2 when Gen3 is requested.
                            self.lcs = (16 << 20) | (2 << 16);
                            self.cfg0 = value & !0x1f;
                        } else {
                            self.cfg0 = value;
                        }
                    }
                    NV_XP_PL_CYA_0 => self.cya0 = value,
                    NV_XP_PL_CYA_1 => self.cya1 = value,
                    NV_XP_DL_MGR_0 => self.dl_mgr = value,
                    NV_XVE_PRIV_XV_0 => self.priv_xv0 = value,
                    _ => {}
                }
                Ok(())
            }
        }

        let mut mock = Lcs2RestoreFailMock {
            lcs: (16 << 20) | (1 << 16),
            lcs2: 1,
            cfg0: 0,
            cya0: 0,
            cya1: 0,
            dl_mgr: 0,
            priv_xv0: 0,
            fail_lcs2_restore: true,
            xp_triggers: 0,
        };
        let mut bridge_tls = 1u32;
        let res = apply_legacy_bif_link_speed_with_upstream(
            LegacyBifChip::Gp102ToGp104,
            3,
            || 1,
            |v| {
                bridge_tls = v;
                0
            },
            &mut mock,
            |_| {},
        );
        assert_eq!(
            res,
            Err(LegacyBifError {
                status: NvStatus(0xffff),
                cleanup_status: Some(NvStatus(0x55)),
            })
        );
        // Only the 11 forward attempts ran; recovery skipped the 12th XP trigger because
        // `orig_lcs2` restoration failed, while still normalizing idle CFG0 to the settled Gen2 rate.
        assert_eq!(mock.xp_triggers, 11);
        assert_eq!(
            mock.cfg0 & 0x000c_0000,
            pascal_link_rate_bits(PcieSpeed::Gen2)
        );
        assert_eq!(mock.cfg0 & 0x0070_0000, 0);
        assert_eq!(mock.cfg0 & 0x1f, 0);
        assert_eq!(bridge_tls, 1);
    }

    #[test]
    fn legacy_bif_refreshes_before_when_cfg0_already_idle() {
        struct IdleDriftMock {
            lcs_reads: u32,
            lcs2: u32,
            cfg0: u32,
            cfg0_writes: u32,
            xp_triggers: u32,
        }
        impl RegisterIo for IdleDriftMock {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS => {
                        self.lcs_reads += 1;
                        // Initial read reports Gen1; by the time CFG0 is read (already idle),
                        // the link has drifted to Gen3.
                        let speed = if self.lcs_reads == 1 { 1 } else { 3 };
                        Ok((16 << 20) | (speed << 16))
                    }
                    NV_XVE_LINK_CONTROL_STATUS_2 => Ok(self.lcs2),
                    NV_XP_PL_LINK_CONFIG_0 => Ok(self.cfg0),
                    NV_XVE_PRIV_XV_BLKCG2_PCIE => Ok(0x1001),
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS_2 => self.lcs2 = value,
                    NV_XP_PL_LINK_CONFIG_0 => {
                        self.cfg0_writes += 1;
                        if (value & 0x1) != 0 {
                            self.xp_triggers += 1;
                        }
                        self.cfg0 = value & !0x1f;
                    }
                    _ => {}
                }
                Ok(())
            }
        }

        let mut mock = IdleDriftMock {
            lcs_reads: 0,
            lcs2: 1,
            cfg0: 0,
            cfg0_writes: 0,
            xp_triggers: 0,
        };
        let res = apply_legacy_bif_link_speed_with_upstream(
            LegacyBifChip::Gp102ToGp104,
            3,
            || 3,
            |_| 0,
            &mut mock,
            |_| {},
        );
        assert_eq!(
            res,
            Ok(Some((PcieSpeed::Gen3, PcieSpeed::Gen3, PcieSpeed::Gen3)))
        );
        // CFG0 was updated to Gen3 (`pascal_link_rate_bits(Gen3)`) without triggering a redundant
        // XP link change because `before` was refreshed before computing `cfg0_new`.
        assert_eq!(
            mock.cfg0 & 0x000c_0000,
            pascal_link_rate_bits(PcieSpeed::Gen3)
        );
        assert_eq!(mock.xp_triggers, 0);
    }

    #[test]
    fn xp_retry_revalidates_cfg0_idle_and_link_training_after_delay() {
        struct RetryBusyMock {
            cfg0: u32,
            lcs: u32,
            triggers: usize,
            retry_cfg0_busy: bool,
            retry_training: bool,
            saw_retry_cfg0_poll: bool,
            saw_retry_training_poll: bool,
        }
        impl RegisterIo for RetryBusyMock {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    NV_XP_PL_LINK_CONFIG_0 => {
                        if self.retry_cfg0_busy {
                            self.retry_cfg0_busy = false;
                            self.saw_retry_cfg0_poll = true;
                            Ok(self.cfg0 | 0x1)
                        } else {
                            Ok(self.cfg0)
                        }
                    }
                    NV_XVE_LINK_CONTROL_STATUS => {
                        if self.retry_training {
                            self.retry_training = false;
                            self.saw_retry_training_poll = true;
                            Ok(self.lcs | LINK_STATUS_TRAINING_BIT)
                        } else {
                            Ok(self.lcs)
                        }
                    }
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == NV_XP_PL_LINK_CONFIG_0 {
                    if (value & 0x1) != 0 {
                        assert!(
                            !self.retry_cfg0_busy && !self.retry_training,
                            "XP retry fired before CFG0 idle and link training cleared"
                        );
                        self.triggers += 1;
                        self.cfg0 = value & !0x1f;
                        if self.triggers == 1 {
                            // First attempt stays at Gen1, then hardware starts training during
                            // the 1 ms inter-attempt delay.
                            self.lcs = (16 << 20) | (1 << 16);
                        } else {
                            self.lcs = (16 << 20) | (3 << 16);
                        }
                    } else {
                        self.cfg0 = value;
                    }
                }
                Ok(())
            }
        }

        let mock = RetryBusyMock {
            cfg0: 0x0008_0000,
            lcs: (16 << 20) | (1 << 16),
            triggers: 0,
            retry_cfg0_busy: false,
            retry_training: false,
            saw_retry_cfg0_poll: false,
            saw_retry_training_poll: false,
        };
        struct PostAttempt1Mock {
            inner: RetryBusyMock,
            armed: bool,
            post_trigger1_lcs_seen: bool,
        }
        impl RegisterIo for PostAttempt1Mock {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                let v = self.inner.read32(offset)?;
                if self.armed && offset == NV_XVE_LINK_CONTROL_STATUS {
                    self.armed = false;
                    self.post_trigger1_lcs_seen = true;
                    self.inner.retry_cfg0_busy = true;
                    self.inner.retry_training = true;
                }
                Ok(v)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                self.inner.write32(offset, value)?;
                if offset == NV_XP_PL_LINK_CONFIG_0
                    && (value & 0x1) != 0
                    && self.inner.triggers == 1
                {
                    self.armed = true;
                }
                Ok(())
            }
        }
        let mut post_mock = PostAttempt1Mock {
            inner: mock,
            armed: false,
            post_trigger1_lcs_seen: false,
        };
        let res = run_pascal_xp_link_change_attempts(
            &mut post_mock,
            PcieSpeed::Gen3,
            pascal_lane_width_bits(16),
            3,
            None,
            &mut |_| {},
        );
        assert!(post_mock.post_trigger1_lcs_seen);
        assert!(post_mock.inner.saw_retry_cfg0_poll);
        assert!(post_mock.inner.saw_retry_training_poll);
        assert_eq!(post_mock.inner.triggers, 2);
        assert_eq!(res, Ok(PcieSpeed::Gen3));
    }

    #[test]
    fn legacy_bif_preserves_rw1c_device_status_on_enable_and_rollback() {
        struct Rw1cMock {
            lcs: u32,
            lcs2: u32,
            dev_ctrl_status: u32,
            cfg0: u32,
        }
        impl RegisterIo for Rw1cMock {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                Ok(match offset {
                    NV_XVE_PRIV_XV_BLKCG2_PCIE => (1 << 12) | 1,
                    NV_XVE_LINK_CONTROL_STATUS => self.lcs,
                    NV_XVE_LINK_CONTROL_STATUS_2 => self.lcs2,
                    NV_XVE_DEVICE_CAPABILITY => 0x20,
                    NV_XVE_DEVICE_CONTROL_STATUS => self.dev_ctrl_status,
                    NV_XP_PL_LINK_CONFIG_0 => self.cfg0,
                    _ => 0,
                })
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS_2 => self.lcs2 = value,
                    NV_XVE_DEVICE_CONTROL_STATUS => {
                        // Bits [19:16] are RW1C: writing 1 clears pending status bits.
                        let cleared = value & 0x000f_0000;
                        let kept_status = (self.dev_ctrl_status & 0x000f_0000) & !cleared;
                        self.dev_ctrl_status = (value & !0x000f_0000) | kept_status;
                    }
                    NV_XP_PL_LINK_CONFIG_0 => {
                        self.cfg0 = value & !0x1f;
                        if (value & 0x1) != 0 {
                            self.lcs = (16 << 20) | (3 << 16);
                        }
                    }
                    _ => {}
                }
                Ok(())
            }
        }

        // Case 1: successful Gen3 promotion enables Extended Tag (`0x100`) without clearing RW1C bits.
        let mut ok_mock = Rw1cMock {
            lcs: (16 << 20) | (1 << 16),
            lcs2: 1,
            dev_ctrl_status: 0x000f_0000 | 0x0020,
            cfg0: 0x0008_0000,
        };
        let ok = apply_legacy_bif_link_speed_with_upstream(
            LegacyBifChip::Gp102ToGp104,
            3,
            || 3,
            |_| 0,
            &mut ok_mock,
            |_| {},
        );
        assert_eq!(
            ok,
            Ok(Some((PcieSpeed::Gen1, PcieSpeed::Gen3, PcieSpeed::Gen3)))
        );
        assert_eq!(ok_mock.dev_ctrl_status, 0x000f_0120);

        // Case 2: rollback on upstream TLS failure restores `0x100` to 0 without clearing RW1C bits.
        let mut rb_mock = Rw1cMock {
            lcs: (16 << 20) | (1 << 16),
            lcs2: 1,
            dev_ctrl_status: 0x000f_0000 | 0x0020,
            cfg0: 0x0008_0000,
        };
        let err = apply_legacy_bif_link_speed_with_upstream(
            LegacyBifChip::Gp102ToGp104,
            3,
            || 1,
            |_| -5,
            &mut rb_mock,
            |_| {},
        );
        assert!(err.is_err());
        assert_eq!(rb_mock.dev_ctrl_status, 0x000f_0020);
    }

    #[test]
    fn legacy_bif_rereads_cfg0_after_poll_settled_link_speed() {
        struct PostWaitCfg0Mock {
            lcs_reads: usize,
            cfg0_reads: usize,
            cfg0: u32,
            saw_busy_cfg0: bool,
        }
        impl RegisterIo for PostWaitCfg0Mock {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    NV_XVE_PRIV_XV_BLKCG2_PCIE => Ok((1 << 12) | 1),
                    NV_XVE_LINK_CONTROL_STATUS => {
                        self.lcs_reads += 1;
                        if self.lcs_reads == 1 {
                            Ok((16 << 20) | (1 << 16))
                        } else if self.lcs_reads == 2 {
                            // During the first `poll_settled_link_speed`, hardware reports Gen2
                            // while updating unrelated CFG0 bits (`0x0040_0000`) and briefly
                            // marking CFG0 busy; the loop must retry and refresh `before` to Gen3.
                            self.cfg0 = 0x0048_0001;
                            Ok((16 << 20) | (2 << 16))
                        } else {
                            Ok((16 << 20) | (3 << 16))
                        }
                    }
                    NV_XP_PL_LINK_CONFIG_0 => {
                        self.cfg0_reads += 1;
                        let v = self.cfg0;
                        if (v & 0x1f) != 0 {
                            self.saw_busy_cfg0 = true;
                            self.cfg0 &= !0x1f;
                        }
                        Ok(v)
                    }
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == NV_XP_PL_LINK_CONFIG_0 {
                    self.cfg0 = value & !0x1f;
                }
                Ok(())
            }
        }

        let mut mock = PostWaitCfg0Mock {
            lcs_reads: 0,
            cfg0_reads: 0,
            cfg0: 0x0008_0000,
            saw_busy_cfg0: false,
        };
        let res = apply_legacy_bif_link_speed_with_upstream(
            LegacyBifChip::Gp102ToGp104,
            3,
            || 3,
            |_| 0,
            &mut mock,
            |_| {},
        );
        assert_eq!(
            res,
            Ok(Some((PcieSpeed::Gen3, PcieSpeed::Gen3, PcieSpeed::Gen3)))
        );
        assert!(mock.saw_busy_cfg0);
        // Must preserve the post-wait `0x0040_0000` width/misc bit while updating rate to Gen3.
        assert_eq!(
            mock.cfg0,
            0x0040_0000 | pascal_link_rate_bits(PcieSpeed::Gen3)
        );
        assert!(mock.lcs_reads >= 3);
    }

    #[test]
    fn xp_retry_returns_ok_if_link_reached_target_during_backoff() {
        struct DelayedPromoteMock {
            cfg0: u32,
            lcs: u32,
            triggers: usize,
            lcs_reads: usize,
        }
        impl RegisterIo for DelayedPromoteMock {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    NV_XP_PL_LINK_CONFIG_0 => Ok(self.cfg0),
                    NV_XVE_LINK_CONTROL_STATUS => {
                        self.lcs_reads += 1;
                        // Read 2 (attempt 0 post-trigger settled check) still sees Gen1;
                        // read 3 (attempt 1 pre-retry check after backoff) sees Gen3.
                        if self.lcs_reads >= 3 {
                            self.lcs = (16 << 20) | (3 << 16);
                        }
                        Ok(self.lcs)
                    }
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == NV_XP_PL_LINK_CONFIG_0 {
                    if (value & 0x1) != 0 {
                        self.triggers += 1;
                        self.cfg0 = value & !0x1f;
                    } else {
                        self.cfg0 = value;
                    }
                }
                Ok(())
            }
        }

        let mut mock = DelayedPromoteMock {
            cfg0: 0x0008_0000,
            lcs: (16 << 20) | (1 << 16),
            triggers: 0,
            lcs_reads: 0,
        };
        let mut delays = 0usize;
        let res = run_pascal_xp_link_change_attempts(
            &mut mock,
            PcieSpeed::Gen3,
            pascal_lane_width_bits(16),
            3,
            None,
            &mut |_| {
                delays += 1;
            },
        );
        assert_eq!(res, Ok(PcieSpeed::Gen3));
        // Must have reached the inter-attempt backoff and returned on attempt 1's pre-check
        // without firing a second trigger.
        assert!(delays >= 1);
        assert_eq!(mock.triggers, 1);
    }

    #[test]
    fn xp_retry_recomposes_trigger_from_refreshed_idle_cfg0_after_busy_wait() {
        struct MidTrainingBusyMock {
            cfg0: u32,
            lcs: u32,
            triggers: usize,
            lcs_reads: usize,
            inject_busy_after_lcs2: bool,
            saw_mid_busy: bool,
            last_trigger: u32,
        }
        impl RegisterIo for MidTrainingBusyMock {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    NV_XP_PL_LINK_CONFIG_0 => {
                        if self.inject_busy_after_lcs2 {
                            self.inject_busy_after_lcs2 = false;
                            self.saw_mid_busy = true;
                            // Another directive became active while training settled, and once
                            // it completes an unrelated upper bit (bit 28) is updated.
                            self.cfg0 |= 0x1000_0000;
                            Ok(self.cfg0 | 0x2)
                        } else {
                            Ok(self.cfg0)
                        }
                    }
                    NV_XVE_LINK_CONTROL_STATUS => {
                        self.lcs_reads += 1;
                        if self.lcs_reads == 2 {
                            self.inject_busy_after_lcs2 = true;
                        }
                        Ok(self.lcs)
                    }
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == NV_XP_PL_LINK_CONFIG_0 {
                    if (value & 0x1) != 0 {
                        self.triggers += 1;
                        self.last_trigger = value;
                        self.cfg0 = value & !0x1f;
                        if self.triggers >= 2 {
                            self.lcs = (16 << 20) | (3 << 16);
                        }
                    } else {
                        self.cfg0 = value;
                    }
                }
                Ok(())
            }
        }

        let mut mock = MidTrainingBusyMock {
            cfg0: 0x0008_0000,
            lcs: (16 << 20) | (1 << 16),
            triggers: 0,
            lcs_reads: 0,
            inject_busy_after_lcs2: false,
            saw_mid_busy: false,
            last_trigger: 0,
        };
        let res = run_pascal_xp_link_change_attempts(
            &mut mock,
            PcieSpeed::Gen3,
            pascal_lane_width_bits(16),
            3,
            None,
            &mut |_| {},
        );
        assert_eq!(res, Ok(PcieSpeed::Gen3));
        assert!(mock.saw_mid_busy);
        assert_eq!(mock.triggers, 2);
        assert_eq!(
            mock.last_trigger & 0x1000_0000,
            0x1000_0000,
            "retry trigger must be composed from the refreshed idle CFG0 snapshot"
        );
    }

    #[test]
    fn restore_xp_cfg0_rate_idle_times_out_without_writing_when_cfg0_stays_busy() {
        struct AlwaysBusyCfg0Mock {
            writes: usize,
        }
        impl RegisterIo for AlwaysBusyCfg0Mock {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                Ok(if offset == NV_XP_PL_LINK_CONFIG_0 {
                    0x0008_0002
                } else {
                    0
                })
            }
            fn write32(&mut self, offset: u32, _value: u32) -> Result<(), NvStatus> {
                if offset == NV_XP_PL_LINK_CONFIG_0 {
                    self.writes += 1;
                }
                Ok(())
            }
        }

        let mut mock = AlwaysBusyCfg0Mock { writes: 0 };
        let res = restore_xp_cfg0_rate_idle(&mut mock, PcieSpeed::Gen1, 0x0030_0000, &mut |_| {});
        assert_eq!(res, Err(NvStatus(0x65)));
        assert_eq!(
            mock.writes, 0,
            "busy CFG0 must not be clobbered by rollback"
        );
    }

    #[test]
    fn retrain_to_effective_speed_rejects_zero_settled_speed_and_rolls_back() {
        struct ZeroSettledSpeedMock {
            lcs: u32,
            lcs2: u32,
            retrains: usize,
        }
        impl RegisterIo for ZeroSettledSpeedMock {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                read_lcs_pair(offset, self.lcs, self.lcs2)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS_2 => {
                        self.lcs2 = value;
                    }
                    NV_XVE_LINK_CONTROL_STATUS if (value & LINK_CTRL_RETRAIN_BIT) != 0 => {
                        self.retrains += 1;
                        if self.retrains == 1 {
                            // Forward retrain settles with invalid speed encoding 0 (None).
                            self.lcs = 16 << 20;
                        } else {
                            // Rollback retrain restores Gen1.
                            self.lcs = (16 << 20) | (1 << 16);
                        }
                    }
                    _ => {}
                }
                Ok(())
            }
        }

        let mut mock = ZeroSettledSpeedMock {
            lcs: (16 << 20) | (1 << 16),
            lcs2: 0x0001,
            retrains: 0,
        };
        let state = PcieBifState::new(PcieSpeed::Gen3);
        let res =
            state.retrain_to_effective_speed(&mut mock, PcieSpeed::Gen1, PcieSpeed::Gen3, |_| {});
        assert_eq!(res, Err(NvStatus(0x56)));
        assert_eq!(
            mock.retrains, 2,
            "invalid settled speed must trigger rollback retrain"
        );
        assert_eq!(
            mock.lcs2, 0x0001,
            "rollback must restore original LCS2 target"
        );
    }

    #[test]
    fn latch_xp_link_config_0_rechecks_idle_and_refreshes_unrelated_bits_on_retry() {
        struct BusyRetryLatchMock {
            cfg0: u32,
            reads: usize,
            writes: [u32; 4],
            write_count: usize,
            wrote_while_busy: bool,
        }
        impl RegisterIo for BusyRetryLatchMock {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if offset != NV_XP_PL_LINK_CONFIG_0 {
                    return Ok(0);
                }
                self.reads += 1;
                match self.reads {
                    // Attempt 1 idle poll: idle with rate=Gen1 (0x0008_0000), unrelated bit 0x200.
                    1 => Ok(0x0038_0200),
                    // Attempt 1 readback mismatch: hardware latched stale rate and started another
                    // directive (bit 0) while setting unrelated bit 0x0000_0400.
                    2 => Ok(0x0038_0601),
                    // Attempt 2 idle poll 1: still busy.
                    3 => Ok(0x0038_0601),
                    // Attempt 2 idle poll 2: now idle with unrelated bit 0x0000_0400 preserved.
                    4 => {
                        self.cfg0 = 0x0038_0600;
                        Ok(self.cfg0)
                    }
                    // Attempt 2 readback: matches the refreshed write.
                    _ => Ok(self.cfg0),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == NV_XP_PL_LINK_CONFIG_0 {
                    if self.reads == 2 || self.reads == 3 {
                        self.wrote_while_busy = true;
                    }
                    self.writes[self.write_count] = value;
                    self.write_count += 1;
                    self.cfg0 = value;
                }
                Ok(())
            }
        }

        let mut mock = BusyRetryLatchMock {
            cfg0: 0x0038_0200,
            reads: 0,
            writes: [0; 4],
            write_count: 0,
            wrote_while_busy: false,
        };
        let res = latch_xp_link_config_0(&mut mock, 0x007c_0000, 0x0030_0000, &mut |_| {});
        assert_eq!(res, Ok(()));
        assert!(
            !mock.wrote_while_busy,
            "latch retry must wait for idle before writing CFG0"
        );
        assert_eq!(
            &mock.writes[..mock.write_count],
            &[0x0030_0200, 0x0030_0600],
            "retry must refresh unrelated CFG0 bits instead of rewriting stale snapshot"
        );
    }

    #[test]
    fn rollback_prereqs_restores_cfg0_rate_idle_preserving_unrelated_bits_and_propagates_timeout() {
        struct PrereqRollbackCfg0Mock {
            cfg0: u32,
            stay_busy_on_rollback: bool,
            cfg0_writes: [u32; 4],
            cfg0_write_count: usize,
            saw_prereq_write: bool,
        }
        impl RegisterIo for PrereqRollbackCfg0Mock {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    NV_XVE_PRIV_XV_BLKCG2_PCIE => Ok(0x0000_1001),
                    NV_XVE_LINK_CONTROL_STATUS => Ok((16 << 20) | (1 << 16)),
                    NV_XVE_LINK_CONTROL_STATUS_2 => Ok(0x0001),
                    NV_XVE_DEVICE_CAPABILITY => Ok(0),
                    NV_XP_PL_LINK_CONFIG_0 => {
                        if self.saw_prereq_write {
                            if self.stay_busy_on_rollback {
                                Ok(self.cfg0 | 0x2)
                            } else {
                                // Unrelated bit 0x0000_0800 changed before rollback.
                                Ok(self.cfg0 | 0x0000_0800)
                            }
                        } else {
                            Ok(self.cfg0)
                        }
                    }
                    // Fail on NV_XVE_PRIV_MISC_2 (`0x88484`) right after CFG0 rate adjustment.
                    NV_XVE_PRIV_MISC_2 => Err(NvStatus(0x56)),
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == NV_XP_PL_LINK_CONFIG_0 {
                    self.cfg0_writes[self.cfg0_write_count] = value;
                    self.cfg0_write_count += 1;
                    self.cfg0 = value;
                    self.saw_prereq_write = true;
                }
                Ok(())
            }
        }

        // Case 1: CFG0 stays busy during rollback -> must not clobber CFG0, propagates timeout,
        // records original CFG0 rate bits (`0x0000_0000` Gen3) in `pending.prereq_cfg0_rate`,
        // and restores them on a subsequent `force_pcie_gen=0` retry once CFG0 goes idle.
        let mut busy_mock = PrereqRollbackCfg0Mock {
            cfg0: 0x0030_0000, // Gen3 rate over Gen1 settled link -> prereq writes Gen1 (0x0038_0000)
            stay_busy_on_rollback: true,
            cfg0_writes: [0; 4],
            cfg0_write_count: 0,
            saw_prereq_write: false,
        };
        let mut pending = PendingLegacyPcieRestore::default();
        let err = apply_legacy_bif_pcie_gen_override_with_upstream_and_pending(
            LegacyBifChip::Gp102ToGp104,
            3,
            3,
            None,
            || 3,
            |_| 0,
            Some(&mut pending),
            &mut busy_mock,
            |_| {},
        )
        .unwrap_err();
        assert_eq!(err.status, NvStatus(0x56));
        assert_eq!(err.cleanup_status, Some(NvStatus(0x65)));
        assert_eq!(pending.prereq_cfg0_rate, Some(0x0000_0000));
        assert_eq!(pending.recovery_retrain_to, None);
        assert_eq!(
            &busy_mock.cfg0_writes[..busy_mock.cfg0_write_count],
            &[0x0038_0000],
            "busy CFG0 must not be written during prereq rollback"
        );
        // Subsequent open while CFG0 is idle restores the original Gen3 rate bits (`0x0000_0000`)
        // rather than treating `before == Gen1` as already restored.
        busy_mock.stay_busy_on_rollback = false;
        let retry = apply_legacy_bif_pcie_gen_override_with_upstream_and_pending(
            LegacyBifChip::Gp102ToGp104,
            0,
            3,
            None,
            || 3,
            |_| 0,
            Some(&mut pending),
            &mut busy_mock,
            |_| {},
        );
        assert_eq!(retry, Ok(None));
        assert!(pending.is_empty());
        assert_eq!(
            &busy_mock.cfg0_writes[..busy_mock.cfg0_write_count],
            &[0x0038_0000, 0x0030_0800],
            "deferred prereq CFG0 retry must restore original Gen3 rate bits and preserve unrelated bits"
        );

        // Case 2: CFG0 goes idle with unrelated bit 0x800 set -> rollback restores only rate bits.
        let mut idle_mock = PrereqRollbackCfg0Mock {
            cfg0: 0x0030_0000,
            stay_busy_on_rollback: false,
            cfg0_writes: [0; 4],
            cfg0_write_count: 0,
            saw_prereq_write: false,
        };
        let err = apply_legacy_bif_link_speed_with_upstream(
            LegacyBifChip::Gp102ToGp104,
            3,
            || 3,
            |_| 0,
            &mut idle_mock,
            |_| {},
        )
        .unwrap_err();
        assert_eq!(err.status, NvStatus(0x56));
        assert_eq!(err.cleanup_status, None);
        assert_eq!(
            &idle_mock.cfg0_writes[..idle_mock.cfg0_write_count],
            &[0x0038_0000, 0x0030_0800],
            "prereq rollback must restore only CFG0 rate bits [19:18] and preserve unrelated bits"
        );
    }

    #[test]
    fn xp_attempt_zero_revalidates_link_training_and_returns_early_if_settled() {
        struct AttemptZeroTrainingMock {
            training_polls_before_clear: u32,
            settled_speed: PcieSpeed,
            cfg0: u32,
            triggers: u32,
        }
        impl RegisterIo for AttemptZeroTrainingMock {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS => {
                        let base = (16 << 20) | ((self.settled_speed as u32) << 16);
                        if self.training_polls_before_clear > 0 {
                            self.training_polls_before_clear -= 1;
                            Ok(base | LINK_STATUS_TRAINING_BIT)
                        } else {
                            Ok(base)
                        }
                    }
                    NV_XP_PL_LINK_CONFIG_0 => Ok(self.cfg0),
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == NV_XP_PL_LINK_CONFIG_0 {
                    if (value & 0x1) != 0 {
                        assert_eq!(
                            self.training_polls_before_clear, 0,
                            "attempt 0 must wait for LINK_STATUS_TRAINING_BIT to clear before firing"
                        );
                        self.triggers += 1;
                        self.settled_speed = PcieSpeed::Gen3;
                    }
                    self.cfg0 = value & !0x1f;
                }
                Ok(())
            }
        }

        // Case 1: training starts between entry and attempt 0, clears at Gen1 -> fires once.
        let mut fire_mock = AttemptZeroTrainingMock {
            training_polls_before_clear: 2,
            settled_speed: PcieSpeed::Gen1,
            cfg0: 0x0008_0000,
            triggers: 0,
        };
        let mut fire_delays = 0u32;
        assert_eq!(
            run_pascal_xp_link_change_attempts(
                &mut fire_mock,
                PcieSpeed::Gen3,
                0,
                1,
                None,
                &mut |_| fire_delays += 1,
            ),
            Ok(PcieSpeed::Gen3)
        );
        assert_eq!(fire_mock.triggers, 1);
        assert!(fire_delays >= 2);

        // Case 2: link already reached target while attempt 0 waited -> returns Ok without firing.
        let mut settled_mock = AttemptZeroTrainingMock {
            training_polls_before_clear: 2,
            settled_speed: PcieSpeed::Gen3,
            cfg0: 0x0008_0000,
            triggers: 0,
        };
        assert_eq!(
            run_pascal_xp_link_change_attempts(
                &mut settled_mock,
                PcieSpeed::Gen3,
                0,
                1,
                None,
                &mut |_| {},
            ),
            Ok(PcieSpeed::Gen3)
        );
        assert_eq!(settled_mock.triggers, 0);
    }

    #[test]
    fn xve_link_ctrl_and_ctrl2_writes_preserve_rw1c_status_bits() {
        struct Rw1cLinkMock {
            lcs: u32,
            lcs2: u32,
            saw_lcs_write: bool,
            saw_lcs2_write: bool,
        }
        impl RegisterIo for Rw1cLinkMock {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS => Ok(self.lcs),
                    NV_XVE_LINK_CONTROL_STATUS_2 => Ok(self.lcs2),
                    NV_XVE_PRIV_XV_BLKCG2_PCIE => Ok(0x0000_1001),
                    NV_XVE_DEVICE_CAPABILITY => Ok(0),
                    NV_XP_PL_LINK_CONFIG_0 => Ok(0x0008_0000),
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS => {
                        self.saw_lcs_write = true;
                        assert_eq!(
                            value & LINK_STATUS_RW1C_MASK,
                            0,
                            "0x88088 write echoed RW1C Link Status bits: {value:#x}"
                        );
                        self.lcs =
                            (self.lcs & LINK_STATUS_RW1C_MASK) | (value & !LINK_STATUS_RW1C_MASK);
                    }
                    NV_XVE_LINK_CONTROL_STATUS_2 => {
                        self.saw_lcs2_write = true;
                        assert_eq!(
                            value & LINK_STATUS2_RW1C_MASK,
                            0,
                            "0x880a8 write echoed RW1C Link Status 2 bits: {value:#x}"
                        );
                        self.lcs2 = (self.lcs2 & LINK_STATUS2_RW1C_MASK)
                            | (value & !LINK_STATUS2_RW1C_MASK);
                    }
                    _ => {}
                }
                Ok(())
            }
        }

        let mut mock = Rw1cLinkMock {
            lcs: LINK_STATUS_RW1C_MASK | (16 << 20) | (1 << 16) | 0x3,
            lcs2: LINK_STATUS2_RW1C_MASK | 0x1,
            saw_lcs_write: false,
            saw_lcs2_write: false,
        };
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        assert_eq!(bif.set_target_speed(&mut mock, PcieSpeed::Gen3), Ok(()));
        assert!(mock.saw_lcs_write && mock.saw_lcs2_write);
        assert_eq!(mock.lcs & LINK_STATUS_RW1C_MASK, LINK_STATUS_RW1C_MASK);
        assert_eq!(mock.lcs2 & LINK_STATUS2_RW1C_MASK, LINK_STATUS2_RW1C_MASK);

        assert_eq!(
            bif.configure_aspm(&mut mock, AspmMode::Disabled),
            Ok(AspmMode::Disabled)
        );
        assert_eq!(mock.lcs & LINK_STATUS_RW1C_MASK, LINK_STATUS_RW1C_MASK);

        mock.saw_lcs_write = false;
        let saved_lcs = mock.lcs;
        let _ =
            PcieBifState::strobe_retrain_and_wait_settled(&mut mock, saved_lcs, None, &mut |_| {})
                .unwrap();
        assert!(mock.saw_lcs_write);
        assert_eq!(mock.lcs & LINK_STATUS_RW1C_MASK, LINK_STATUS_RW1C_MASK);

        let saved_lcs2 = mock.lcs2;
        assert_eq!(
            PcieBifState::rollback_endpoint_target(
                &mut mock,
                saved_lcs2,
                PcieSpeed::Gen1,
                true,
                false,
                &mut |_| {},
            ),
            Ok(())
        );
        assert_eq!(mock.lcs & LINK_STATUS_RW1C_MASK, LINK_STATUS_RW1C_MASK);
        assert_eq!(mock.lcs2 & LINK_STATUS2_RW1C_MASK, LINK_STATUS2_RW1C_MASK);
    }

    #[test]
    fn legacy_bif_chip_priv_misc_2_matches_stock_580_178_04_rea() {
        use crate::gpu::legacy_hal::chip::ChipId;
        for (chip, expected) in [
            (ChipId::Gm107, Some(0x13)),
            (ChipId::Gm108, Some(0x13)),
            (ChipId::Gm200, Some(0x11b)),
            (ChipId::Gm204, Some(0x11b)),
            (ChipId::Gm206, Some(0x11b)),
            (ChipId::Gp100, Some(0x11b)),
            (ChipId::Gp102, Some(0x11b)),
            (ChipId::Gp104, Some(0x11b)),
            (ChipId::Gp106, Some(0x11b)),
            (ChipId::Gp107, None),
            (ChipId::Gp108, None),
        ] {
            let bif_chip = LegacyBifChip::from_chip_id(chip).unwrap();
            assert_eq!(bif_chip.priv_misc_2_value(), expected, "{chip:?}");
        }
    }

    #[test]
    fn legacy_bif_opt_in_override_respects_zero_untouched_and_gen2_cap() {
        struct OptInLegacyMock {
            lcs: u32,
            lcs2: u32,
            r88610: u32,
            cfg0: u32,
            cya0: u32,
            cya1: u32,
            r8841c: u32,
            r88484: u32,
            r8c300: u32,
            r88150: u32,
            r2241c: u32,
            r8b8c0: u32,
            r8b940: u32,
            r8c384: u32,
            r88708: u32,
            writes: u32,
        }
        impl OptInLegacyMock {
            fn gp104(current_speed: u32) -> Self {
                Self {
                    lcs: (16 << 20) | (current_speed << 16),
                    lcs2: current_speed,
                    r88610: 0x0000_1001,
                    cfg0: 0x0008_5800,
                    cya0: 0x0003_0036,
                    cya1: 0x00f0_0001,
                    r8841c: 0x4000_2000,
                    r88484: 0,
                    r8c300: 0x10,
                    r88150: 0,
                    r2241c: 0,
                    r8b8c0: 0x10,
                    r8b940: 0,
                    r8c384: 0,
                    r88708: 0,
                    writes: 0,
                }
            }
        }
        impl RegisterIo for OptInLegacyMock {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                Ok(match offset {
                    NV_FUSE_OPT_PCIE_GEN3_DISABLE => 0,
                    NV_THERM_PCIE_GEN_CTRL => self.r2241c,
                    NV_XVE_DEVICE_CAPABILITY => 0,
                    NV_XVE_LINK_CONTROL_STATUS => self.lcs,
                    NV_XVE_LINK_CONTROL_STATUS_2 => self.lcs2,
                    NV_XVE_PRIV_XV_0 => self.r88150,
                    NV_XVE_PRIV_MISC_1 => self.r8841c,
                    NV_XVE_PRIV_MISC_2 => self.r88484,
                    NV_XVE_PRIV_XV_BLKCG2_PCIE => self.r88610,
                    NV_XVE_PRIV_XV_708 => self.r88708,
                    NV_XP_DL_MGR_0 => self.r8b8c0,
                    NV_XP_CYA_8B940 => self.r8b940,
                    NV_XP_PL_LINK_CONFIG_0 => self.cfg0,
                    NV_XP_PL_CYA_0 => self.cya0,
                    NV_XP_PL_CYA_1 => self.cya1,
                    NV_XP_CYA_8C300 => self.r8c300,
                    NV_XP_CYA_8C384 => self.r8c384,
                    _ => 0,
                })
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                self.writes += 1;
                match offset {
                    NV_THERM_PCIE_GEN_CTRL => self.r2241c = value,
                    NV_XVE_LINK_CONTROL_STATUS => {
                        self.lcs =
                            (self.lcs & LINK_STATUS_RW1C_MASK) | (value & !LINK_STATUS_RW1C_MASK);
                    }
                    NV_XVE_LINK_CONTROL_STATUS_2 => {
                        self.lcs2 = (self.lcs2 & LINK_STATUS2_RW1C_MASK)
                            | (value & !LINK_STATUS2_RW1C_MASK);
                    }
                    NV_XVE_PRIV_XV_0 => self.r88150 = value,
                    NV_XVE_PRIV_MISC_1 => self.r8841c = value,
                    NV_XVE_PRIV_MISC_2 => self.r88484 = value,
                    NV_XVE_PRIV_XV_708 => self.r88708 = value,
                    NV_XP_DL_MGR_0 => self.r8b8c0 = value,
                    NV_XP_CYA_8B940 => self.r8b940 = value,
                    NV_XP_PL_LINK_CONFIG_0 => {
                        if (value & 0x1) != 0 {
                            let target = match (value >> 18) & 0x3 {
                                0 => 3,
                                1 => 2,
                                _ => 1,
                            };
                            self.lcs = (self.lcs & !(0xf << 16)) | (target << 16);
                            self.cfg0 = value & !0x1f;
                        } else {
                            self.cfg0 = value;
                        }
                    }
                    NV_XP_PL_CYA_0 => self.cya0 = value,
                    NV_XP_PL_CYA_1 => self.cya1 = value,
                    NV_XP_CYA_8C300 => self.r8c300 = value,
                    NV_XP_CYA_8C384 => self.r8c384 = value,
                    _ => {}
                }
                Ok(())
            }
        }

        // req_gen = 0 and req_gen = 1 leave the link completely untouched.
        for req_gen in [0, 1] {
            let mut mock = OptInLegacyMock::gp104(1);
            let res = apply_legacy_bif_pcie_gen_override_with_upstream(
                LegacyBifChip::Gp102ToGp104,
                req_gen,
                3,
                || 3,
                |_| 0,
                &mut mock,
                |_| {},
            );
            assert_eq!(res, Ok(None));
            assert_eq!(mock.writes, 0, "req_gen={req_gen} must not write registers");
        }

        // req_gen = 2 on a Gen3-capable GP104 at Gen1 clamps to Gen2 and trains Gen1 -> Gen2.
        let mut mock = OptInLegacyMock::gp104(1);
        let res = apply_legacy_bif_pcie_gen_override_with_upstream(
            LegacyBifChip::Gp102ToGp104,
            2,
            3,
            || 3,
            |_| 0,
            &mut mock,
            |_| {},
        );
        assert_eq!(
            res,
            Ok(Some((PcieSpeed::Gen1, PcieSpeed::Gen2, PcieSpeed::Gen2)))
        );
        assert_eq!((mock.lcs >> 16) & 0xf, 2);

        // req_gen = 3 on a Gen3-capable GP104 at Gen1 trains Gen1 -> Gen3 using CFG0 rate 0.
        let mut mock = OptInLegacyMock::gp104(1);
        let res = apply_legacy_bif_pcie_gen_override_with_upstream(
            LegacyBifChip::Gp102ToGp104,
            3,
            3,
            || 3,
            |_| 0,
            &mut mock,
            |_| {},
        );
        assert_eq!(
            res,
            Ok(Some((PcieSpeed::Gen1, PcieSpeed::Gen3, PcieSpeed::Gen3)))
        );
        assert_eq!((mock.lcs >> 16) & 0xf, 3);
        assert_eq!(
            mock.cfg0 & 0x000c_0000,
            pascal_link_rate_bits(PcieSpeed::Gen3)
        );

        // req_gen = 2 when already at Gen3 returns early with zero register writes.
        let mut mock = OptInLegacyMock::gp104(3);
        let res = apply_legacy_bif_pcie_gen_override_with_upstream(
            LegacyBifChip::Gp102ToGp104,
            2,
            3,
            || 3,
            |_| 0,
            &mut mock,
            |_| {},
        );
        assert_eq!(
            res,
            Ok(Some((PcieSpeed::Gen3, PcieSpeed::Gen2, PcieSpeed::Gen3)))
        );
        assert_eq!(
            mock.writes, 0,
            "already-settled Gen3 link must not be touched by Gen2 cap"
        );
    }

    #[test]
    fn pending_dl_mgr_0_restore_recovers_on_subsequent_open_even_when_at_target() {
        struct FailDlMgrRestoreMock {
            lcs: u32,
            lcs2: u32,
            cfg0: u32,
            dl_mgr0: u32,
            priv_xv0: u32,
            fail_dl_mgr0_restore: bool,
        }
        impl RegisterIo for FailDlMgrRestoreMock {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                Ok(match offset {
                    NV_XVE_PRIV_XV_BLKCG2_PCIE => (1 << 12) | 1,
                    NV_FUSE_OPT_PCIE_GEN3_DISABLE => 0,
                    NV_XP_PL_CYA_0 => 0,
                    NV_XVE_LINK_CONTROL_STATUS => self.lcs,
                    NV_XVE_LINK_CONTROL_STATUS_2 => self.lcs2,
                    NV_XP_PL_LINK_CONFIG_0 => self.cfg0,
                    NV_XP_DL_MGR_0 => self.dl_mgr0,
                    NV_XVE_PRIV_XV_0 => self.priv_xv0,
                    _ => 0,
                })
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS => {
                        self.lcs = (self.lcs & 0xffff_0000) | (value & 0xffff)
                    }
                    NV_XVE_LINK_CONTROL_STATUS_2 => self.lcs2 = value,
                    NV_XP_DL_MGR_0 => {
                        if self.fail_dl_mgr0_restore && (value & 0x4) == 0 {
                            return Err(NvStatus(0x56));
                        }
                        self.dl_mgr0 = value;
                    }
                    NV_XVE_PRIV_XV_0 => self.priv_xv0 = value,
                    NV_XP_PL_LINK_CONFIG_0 => {
                        if (value & 0x1) != 0 {
                            let rate_bits = value & 0x000c_0000;
                            let target_gen = if rate_bits == pascal_link_rate_bits(PcieSpeed::Gen3)
                            {
                                3
                            } else if rate_bits == pascal_link_rate_bits(PcieSpeed::Gen2) {
                                2
                            } else {
                                1
                            };
                            self.lcs = (self.lcs & !(0xf << 16)) | (target_gen << 16);
                            self.cfg0 = value & !0x1f;
                        } else {
                            self.cfg0 = value;
                        }
                    }
                    _ => {}
                }
                Ok(())
            }
        }

        let orig_dl_mgr0 = 0x1234_5600;
        let mut mock = FailDlMgrRestoreMock {
            lcs: (16 << 20) | (1 << 16),
            lcs2: 1,
            cfg0: 0,
            dl_mgr0: orig_dl_mgr0,
            priv_xv0: 0,
            fail_dl_mgr0_restore: true,
        };
        let mut pending = PendingLegacyPcieRestore::default();

        // Open #1: promotes Gen1 -> Gen3, then fails restoring NV_XP_DL_MGR_0.
        let res1 = apply_legacy_bif_pcie_gen_override_with_upstream_and_pending(
            LegacyBifChip::Gp102ToGp104,
            3,
            3,
            None,
            || 3,
            |_| 0,
            Some(&mut pending),
            &mut mock,
            |_| {},
        );
        assert_eq!(
            res1,
            Err(LegacyBifError {
                status: NvStatus(0x56),
                cleanup_status: Some(NvStatus(0x56)),
            })
        );
        assert_eq!((mock.lcs >> 16) & 0xf, 3);
        assert_eq!(mock.dl_mgr0, orig_dl_mgr0 | 0x4);
        assert_eq!(pending.xp_dl_mgr_0, Some(orig_dl_mgr0));
        assert!(!pending.is_empty());

        // Open #2 while restore still fails: link is already at Gen3, but must NOT bypass cleanup.
        let res2 = apply_legacy_bif_pcie_gen_override_with_upstream_and_pending(
            LegacyBifChip::Gp102ToGp104,
            3,
            3,
            None,
            || 3,
            |_| 0,
            Some(&mut pending),
            &mut mock,
            |_| {},
        );
        assert_eq!(
            res2,
            Err(LegacyBifError {
                status: NvStatus(0x56),
                cleanup_status: Some(NvStatus(0x56)),
            })
        );
        assert_eq!(pending.xp_dl_mgr_0, Some(orig_dl_mgr0));

        // Open #3 once register write succeeds: restores original baseline before early Gen3 return.
        mock.fail_dl_mgr0_restore = false;
        let res3 = apply_legacy_bif_pcie_gen_override_with_upstream_and_pending(
            LegacyBifChip::Gp102ToGp104,
            3,
            3,
            None,
            || 3,
            |_| 0,
            Some(&mut pending),
            &mut mock,
            |_| {},
        );
        assert_eq!(
            res3,
            Ok(Some((PcieSpeed::Gen3, PcieSpeed::Gen3, PcieSpeed::Gen3)))
        );
        assert_eq!(mock.dl_mgr0, orig_dl_mgr0);
        assert!(pending.is_empty());

        // Same pending-restore contract holds for automatic default-on BIF training.
        let mut auto_mock = FailDlMgrRestoreMock {
            lcs: (16 << 20) | (1 << 16),
            lcs2: 1,
            cfg0: 0,
            dl_mgr0: orig_dl_mgr0,
            priv_xv0: 0,
            fail_dl_mgr0_restore: true,
        };
        let mut auto_pending = PendingLegacyPcieRestore::default();
        let auto_err = apply_legacy_bif_link_speed_with_upstream_and_pending(
            LegacyBifChip::Gp102ToGp104,
            3,
            None,
            || 3,
            |_| 0,
            Some(&mut auto_pending),
            &mut auto_mock,
            |_| {},
        );
        assert_eq!(
            auto_err,
            Err(LegacyBifError {
                status: NvStatus(0x56),
                cleanup_status: Some(NvStatus(0x56)),
            })
        );
        assert_eq!(auto_pending.xp_dl_mgr_0, Some(orig_dl_mgr0));
        auto_mock.fail_dl_mgr0_restore = false;
        let auto_ok = apply_legacy_bif_link_speed_with_upstream_and_pending(
            LegacyBifChip::Gp102ToGp104,
            3,
            None,
            || 3,
            |_| 0,
            Some(&mut auto_pending),
            &mut auto_mock,
            |_| {},
        );
        assert_eq!(
            auto_ok,
            Ok(Some((PcieSpeed::Gen3, PcieSpeed::Gen3, PcieSpeed::Gen3)))
        );
        assert_eq!(auto_mock.dl_mgr0, orig_dl_mgr0);
        assert!(auto_pending.is_empty());
    }

    #[test]
    fn skipped_recovery_retrain_after_lcs2_failure_recovers_on_next_open() {
        struct PartialThenRecoverMock {
            lcs: u32,
            lcs2: u32,
            cfg0: u32,
            dl_mgr0: u32,
            priv_xv0: u32,
            fail_lcs2_restore_once: bool,
            fail_recovery_retrain: bool,
        }
        impl RegisterIo for PartialThenRecoverMock {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                Ok(match offset {
                    NV_XVE_PRIV_XV_BLKCG2_PCIE => (1 << 12) | 1,
                    NV_FUSE_OPT_PCIE_GEN3_DISABLE => 0,
                    NV_XP_PL_LINK_CONFIG_0 => self.cfg0,
                    NV_XVE_LINK_CONTROL_STATUS => self.lcs,
                    NV_XVE_LINK_CONTROL_STATUS_2 => self.lcs2,
                    NV_XP_DL_MGR_0 => self.dl_mgr0,
                    NV_XVE_PRIV_XV_0 => self.priv_xv0,
                    NV_XVE_PRIV_MISC_1 => 0xc0b4_0500,
                    NV_XP_PL_CYA_0 => 0x0002_0036,
                    NV_XP_PL_CYA_1 => 0x0687_11b2,
                    NV_THERM_PCIE_GEN_CTRL => 0x0000_0001,
                    NV_XP_CYA_8C300 => 0,
                    _ => 0,
                })
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS_2 => {
                        if self.fail_lcs2_restore_once && (value & 0xf) == 1 {
                            self.fail_lcs2_restore_once = false;
                            return Err(NvStatus(0x56));
                        }
                        self.lcs2 = value;
                    }
                    NV_XP_PL_LINK_CONFIG_0 => {
                        if (value & 0x1) != 0 {
                            let rate_bits = value & 0x000c_0000;
                            if rate_bits == pascal_link_rate_bits(PcieSpeed::Gen1) {
                                if !self.fail_recovery_retrain {
                                    self.lcs = (self.lcs & !(0xf << 16)) | (1 << 16);
                                }
                            } else {
                                self.lcs = (self.lcs & !(0xf << 16)) | (2 << 16);
                            }
                            self.cfg0 = value & !0x1f;
                        } else {
                            self.cfg0 = value;
                        }
                    }
                    NV_XP_DL_MGR_0 => self.dl_mgr0 = value,
                    NV_XVE_PRIV_XV_0 => self.priv_xv0 = value,
                    NV_XVE_LINK_CONTROL_STATUS => {
                        self.lcs = (self.lcs & 0xffff_0000) | (value & 0xffff);
                    }
                    _ => {}
                }
                Ok(())
            }
        }

        let mut mock = PartialThenRecoverMock {
            lcs: (16 << 20) | (1 << 16),
            lcs2: 1,
            cfg0: 0x0044_5800,
            dl_mgr0: 0x0064_0003,
            priv_xv0: 0x180,
            fail_lcs2_restore_once: true,
            fail_recovery_retrain: true,
        };
        let mut pending = PendingLegacyPcieRestore::default();

        // Open #1: Gen1 -> partial Gen2; inner LCS2 restore fails once (skipping recovery retrain),
        // outer rollback restores LCS2 to Gen1, leaving `recovery_retrain_to = Some(Gen1)`.
        let res1 = apply_legacy_bif_pcie_gen_override_with_upstream_and_pending(
            LegacyBifChip::Gp102ToGp104,
            3,
            3,
            None,
            || 3,
            |_| 0,
            Some(&mut pending),
            &mut mock,
            |_| {},
        );
        assert!(res1.is_err());
        assert_eq!((mock.lcs >> 16) & 0xf, 2);
        assert_eq!(mock.lcs2 & 0xf, 1);
        assert_eq!(pending.recovery_retrain_to, Some(PcieSpeed::Gen1));
        assert!(pending.xp_dl_mgr_0.is_none());
        assert!(pending.xve_priv_xv_0.is_none());
        assert!(pending.xve_aspm.is_none());

        // Open #2 while recovery retrain fails to settle at Gen1: stays latched and fails closed.
        let res2 = apply_legacy_bif_pcie_gen_override_with_upstream_and_pending(
            LegacyBifChip::Gp102ToGp104,
            0,
            3,
            None,
            || 3,
            |_| 0,
            Some(&mut pending),
            &mut mock,
            |_| {},
        );
        assert!(res2.is_err());
        assert_eq!(pending.recovery_retrain_to, Some(PcieSpeed::Gen1));

        // Open #3 once recovery retrain settles at Gen1: clears latch and proceeds cleanly.
        mock.fail_recovery_retrain = false;
        let res3 = apply_legacy_bif_pcie_gen_override_with_upstream_and_pending(
            LegacyBifChip::Gp102ToGp104,
            0,
            3,
            None,
            || 3,
            |_| 0,
            Some(&mut pending),
            &mut mock,
            |_| {},
        );
        assert_eq!(res3, Ok(None));
        assert_eq!((mock.lcs >> 16) & 0xf, 1);
        assert_eq!(
            mock.cfg0 & 0x0070_0000,
            0x0040_0000,
            "deferred recovery retrain must preserve original lane-width bits [22:20]"
        );
        assert!(pending.is_empty());
    }

    #[test]
    fn deferred_recovery_fixes_stale_cfg0_rate_bits_when_link_already_at_target_before() {
        struct StaleCfg0Mock {
            lcs: u32,
            cfg0: u32,
            cfg0_writes: u32,
        }
        impl RegisterIo for StaleCfg0Mock {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                Ok(match offset {
                    NV_XVE_LINK_CONTROL_STATUS => self.lcs,
                    NV_XP_PL_LINK_CONFIG_0 => self.cfg0,
                    _ => 0,
                })
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == NV_XP_PL_LINK_CONFIG_0 {
                    self.cfg0_writes += 1;
                    self.cfg0 = value & !0x1f;
                }
                Ok(())
            }
        }
        // Link independently dropped back to Gen1 while CFG0 still holds Gen2 rate bits (0x0004_0000)
        // and lane width bits 0x0040_0000.
        let mut mock = StaleCfg0Mock {
            lcs: (16 << 20) | (1 << 16),
            cfg0: 0x0044_5800,
            cfg0_writes: 0,
        };
        let mut pending = PendingLegacyPcieRestore {
            recovery_retrain_to: Some(PcieSpeed::Gen1),
            ..PendingLegacyPcieRestore::default()
        };
        assert_eq!(pending.try_restore(&mut mock, |_| {}), Ok(()));
        assert!(pending.is_empty());
        assert!(mock.cfg0_writes > 0);
        assert_eq!(
            mock.cfg0 & 0x000c_0000,
            pascal_link_rate_bits(PcieSpeed::Gen1)
        );
        assert_eq!(mock.cfg0 & 0x0070_0000, 0x0040_0000);
    }

    #[test]
    fn pending_aspm_prereq_and_upstream_tls_recover_cleanly_on_retry() {
        struct TransientRestoreMock {
            lcs: u32,
            lcs2: u32,
            cya0: u32,
            fail_writes: bool,
        }
        impl RegisterIo for TransientRestoreMock {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                Ok(match offset {
                    NV_XVE_LINK_CONTROL_STATUS => self.lcs,
                    NV_XVE_LINK_CONTROL_STATUS_2 => self.lcs2,
                    NV_XP_PL_CYA_0 => self.cya0,
                    _ => 0,
                })
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if self.fail_writes {
                    return Err(NvStatus(0x56));
                }
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS => self.lcs = value,
                    NV_XVE_LINK_CONTROL_STATUS_2 => self.lcs2 = value,
                    NV_XP_PL_CYA_0 => self.cya0 = value,
                    _ => {}
                }
                Ok(())
            }
        }
        let mut mock = TransientRestoreMock {
            lcs: (16 << 20) | (1 << 16),
            lcs2: 3,
            cya0: 0x0003_0000,
            fail_writes: true,
        };
        let port = UpstreamPortId {
            bdf_key: 0x0000_0008,
            vid_did: 0x1901_8086,
            dsn: 0,
        };
        let mut pending = PendingLegacyPcieRestore {
            xve_aspm: Some(0x3),
            xve_lcs2: Some(1),
            upstream_tls: Some(1),
            upstream_port: Some(port),
            ..PendingLegacyPcieRestore::default()
        };
        pending.record_prereq_reg(NV_XP_PL_CYA_0, 0x0001_0000);
        let mut bridge_tls = 3u32;

        // First attempt fails while hardware/bridge reject writes; state remains pending.
        assert!(pending
            .try_restore_with_upstream(&mut mock, Some(port), |_| -5, |_| {})
            .is_err());
        assert!(!pending.is_empty());

        // Second attempt succeeds once transient fault clears; every baseline is restored.
        mock.fail_writes = false;
        assert_eq!(
            pending.try_restore_with_upstream(
                &mut mock,
                Some(port),
                |tls| {
                    bridge_tls = tls;
                    0
                },
                |_| {},
            ),
            Ok(())
        );
        assert!(pending.is_empty());
        assert_eq!(mock.lcs & LINK_CTRL_ASPM_MASK, 0x3);
        assert_eq!(mock.lcs2, 1);
        assert_eq!(mock.cya0, 0x0001_0000);
        assert_eq!(bridge_tls, 1);

        // Two missing identities `(None, None)` must never clear deferred bridge TLS, and
        // pending-aware promotion rejects `upstream_port = None` before raising bridge TLS.
        let mut anon_pending = PendingLegacyPcieRestore {
            upstream_tls: Some(1),
            upstream_port: None,
            ..PendingLegacyPcieRestore::default()
        };
        let mut anon_writes = 0u32;
        assert!(anon_pending
            .try_restore_with_upstream(
                &mut mock,
                None,
                |_| {
                    anon_writes += 1;
                    0
                },
                |_| {},
            )
            .is_err());
        assert_eq!(anon_writes, 0);
        assert_eq!(anon_pending.upstream_tls, Some(1));

        // Merging an identified baseline into an existing anonymous `upstream_tls` must never
        // adopt the newer `upstream_port` (they are an inseparable pair), while merging into
        // an empty slot adopts both together.
        let port_b = UpstreamPortId {
            bdf_key: 0x0000_0010,
            vid_did: 0x1902_8086,
            dsn: 0x2222_3333_4444_5555,
        };
        let identified_pending = PendingLegacyPcieRestore {
            upstream_tls: Some(2),
            upstream_port: Some(port_b),
            ..PendingLegacyPcieRestore::default()
        };
        anon_pending.merge_from(&identified_pending);
        assert_eq!(anon_pending.upstream_tls, Some(1));
        assert_eq!(anon_pending.upstream_port, None);
        assert!(anon_pending
            .try_restore_with_upstream(
                &mut mock,
                Some(port_b),
                |_| {
                    anon_writes += 1;
                    0
                },
                |_| {},
            )
            .is_err());
        assert_eq!(anon_writes, 0);

        let mut fresh_pending = PendingLegacyPcieRestore::default();
        fresh_pending.merge_from(&identified_pending);
        assert_eq!(fresh_pending.upstream_tls, Some(2));
        assert_eq!(fresh_pending.upstream_port, Some(port_b));

        let mut raise_writes = 0u32;
        let mut empty_pending = PendingLegacyPcieRestore::default();
        let err = apply_pcie_gen_override_with_upstream_and_pending(
            3,
            PcieSpeed::Gen3,
            3,
            None,
            || 1,
            |_| {
                raise_writes += 1;
                0
            },
            Some(&mut empty_pending),
            &mut mock,
            |_| {},
        )
        .unwrap_err();
        assert_eq!(err.status, NvStatus(0x56));
        assert_eq!(raise_writes, 0);
        assert!(empty_pending.is_empty());
    }

    #[test]
    fn pending_recovery_revalidates_speed_after_cfg0_idle_and_restores_saved_width() {
        struct InflightDirectiveMock {
            lcs: u32,
            cfg0: u32,
            cfg0_reads: u32,
            dl_mgr_0: u32,
            priv_xv_0: u32,
            retrains: u32,
        }
        impl RegisterIo for InflightDirectiveMock {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS => Ok(self.lcs),
                    NV_XP_PL_LINK_CONFIG_0 => {
                        self.cfg0_reads += 1;
                        if self.cfg0_reads == 2 {
                            // Directive finishes while waiting for CFG0 idle, advancing link to Gen2.
                            self.cfg0 &= !0x1f;
                            self.lcs = (16 << 20) | (2 << 16);
                        }
                        Ok(self.cfg0)
                    }
                    NV_XP_DL_MGR_0 => Ok(self.dl_mgr_0),
                    NV_XVE_PRIV_XV_0 => Ok(self.priv_xv_0),
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    NV_XP_PL_LINK_CONFIG_0 => {
                        self.cfg0 = value & !0x1f;
                        if (value & 0x1f) == 1 {
                            self.retrains += 1;
                            let speed = match value & 0x000c_0000 {
                                0x0008_0000 => 1u32,
                                0x0004_0000 => 2,
                                0x0000_0000 => 3,
                                _ => 1,
                            };
                            self.lcs = (16 << 20) | (speed << 16);
                        }
                    }
                    NV_XP_DL_MGR_0 => self.dl_mgr_0 = value,
                    NV_XVE_PRIV_XV_0 => self.priv_xv_0 = value,
                    _ => {}
                }
                Ok(())
            }
        }
        // Starts at Gen1 with CFG0 busy and width zeroed (`0x0000_5801`).
        let mut mock = InflightDirectiveMock {
            lcs: (16 << 20) | (1 << 16),
            cfg0: 0x0000_5801,
            cfg0_reads: 0,
            dl_mgr_0: 0,
            priv_xv_0: 0,
            retrains: 0,
        };
        let mut pending = PendingLegacyPcieRestore {
            recovery_retrain_to: Some(PcieSpeed::Gen1),
            recovery_cfg0_width: Some(0x0040_0000),
            ..PendingLegacyPcieRestore::default()
        };
        assert_eq!(pending.try_restore(&mut mock, |_| {}), Ok(()));
        assert!(pending.is_empty());
        assert_eq!(mock.retrains, 1);
        assert_eq!((mock.lcs >> 16) & 0xf, 1);
        assert_eq!(
            mock.cfg0 & 0x000c_0000,
            pascal_link_rate_bits(PcieSpeed::Gen1)
        );
        assert_eq!(mock.cfg0 & 0x0070_0000, 0x0040_0000);

        // Already at Gen1 with Gen1 rate bits, but width was zeroed: deferred restore must still
        // restore `recovery_cfg0_width`.
        mock.cfg0 = pascal_link_rate_bits(PcieSpeed::Gen1) | 0x0000_5800;
        mock.cfg0_reads = 10;
        let mut pending_width = PendingLegacyPcieRestore {
            recovery_retrain_to: Some(PcieSpeed::Gen1),
            recovery_cfg0_width: Some(0x0040_0000),
            ..PendingLegacyPcieRestore::default()
        };
        assert_eq!(pending_width.try_restore(&mut mock, |_| {}), Ok(()));
        assert!(pending_width.is_empty());
        assert_eq!(mock.cfg0 & 0x0070_0000, 0x0040_0000);
    }

    #[test]
    fn generic_override_persists_unresolved_bridge_and_endpoint_rollback_across_opens() {
        struct GenericRollbackMock {
            lcs: u32,
            lcs2: u32,
            fail_lcs2_restore: bool,
            retrains: u32,
        }
        impl RegisterIo for GenericRollbackMock {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                Ok(match offset {
                    NV_XVE_LINK_CONTROL_STATUS => self.lcs,
                    NV_XVE_LINK_CONTROL_STATUS_2 => self.lcs2,
                    _ => 0,
                })
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS_2 => {
                        if self.fail_lcs2_restore && (value & 0xf) == 1 {
                            return Err(NvStatus(0x56));
                        }
                        self.lcs2 = value;
                    }
                    NV_XVE_LINK_CONTROL_STATUS if (value & LINK_CTRL_RETRAIN_BIT) != 0 => {
                        self.retrains += 1;
                        let target = self.lcs2 & 0xf;
                        // Gen3 request partially settles at Gen2 (shortfall); Gen1 recovery succeeds.
                        let settled = if target >= 3 { 2 } else { target };
                        self.lcs = (16 << 20) | (settled << 16);
                    }
                    _ => {}
                }
                Ok(())
            }
        }

        let mut mock = GenericRollbackMock {
            lcs: (16 << 20) | (1 << 16),
            lcs2: 1,
            fail_lcs2_restore: true,
            retrains: 0,
        };
        let mut bridge_tls = 1u32;
        let mut pending = PendingLegacyPcieRestore::default();

        let port_a = UpstreamPortId {
            bdf_key: 0x0000_0001_0000,
            vid_did: 0x8086_2f02,
            dsn: 0x1122_3344_5566_7788,
        };
        let port_b = UpstreamPortId {
            bdf_key: 0x0000_0002_0000,
            vid_did: 0x8086_2f04,
            dsn: 0x8877_6655_4433_2211,
        };

        // Open #1: Gen1 -> Gen3 shortfall (Gen2), and both bridge TLS and endpoint LCS2 rollbacks fail.
        let initial_bridge_tls = bridge_tls as i32;
        let err1 = apply_pcie_gen_override_with_upstream_and_pending(
            3,
            PcieSpeed::Gen3,
            3,
            Some(port_a),
            || initial_bridge_tls,
            |tls| {
                if tls == 1 {
                    return -5;
                }
                bridge_tls = tls;
                0
            },
            Some(&mut pending),
            &mut mock,
            |_| {},
        )
        .unwrap_err();
        assert!(err1.cleanup_status.is_some());
        assert_eq!(bridge_tls, 3);
        assert_eq!(mock.lcs2 & 0xf, 3);
        assert_eq!((mock.lcs >> 16) & 0xf, 2);
        assert_eq!(pending.upstream_tls, Some(1));
        assert_eq!(pending.upstream_port, Some(port_a));
        assert_eq!(pending.xve_lcs2, Some(1));
        assert_eq!(pending.generic_retrain_to, Some(PcieSpeed::Gen1));

        // Open #2 (`force_pcie_gen=0`) while rollback still fails: must fail closed and keep obligations.
        let err2 = apply_pcie_gen_override_with_upstream_and_pending(
            0,
            PcieSpeed::Gen3,
            3,
            Some(port_a),
            || bridge_tls as i32,
            |_| -5,
            Some(&mut pending),
            &mut mock,
            |_| {},
        )
        .unwrap_err();
        assert!(err2.cleanup_status.is_some());
        assert!(!pending.is_empty());

        // Replacement upstream bridge (different `UpstreamPortId`) or missing identity (`None`)
        // must never receive the previous bridge's saved TLS write.
        mock.fail_lcs2_restore = false;
        let mut wrong_port_writes = 0u32;
        for wrong_port in [Some(port_b), None] {
            let err_wrong = apply_pcie_gen_override_with_upstream_and_pending(
                0,
                PcieSpeed::Gen3,
                3,
                wrong_port,
                || bridge_tls as i32,
                |_| {
                    wrong_port_writes += 1;
                    0
                },
                Some(&mut pending),
                &mut mock,
                |_| {},
            )
            .unwrap_err();
            assert_eq!(err_wrong.cleanup_status, Some(NvStatus(0x56)));
            assert_eq!(wrong_port_writes, 0);
            assert_eq!(pending.upstream_tls, Some(1));
            assert_eq!(pending.upstream_port, Some(port_a));
        }

        // Open #3 (`force_pcie_gen=0`) once original bridge returns and faults clear: restores bridge TLS,
        // retrains link back to Gen1, clears `pending`, and returns `Ok(None)`.
        let cur_bridge_tls = bridge_tls as i32;
        let res3 = apply_pcie_gen_override_with_upstream_and_pending(
            0,
            PcieSpeed::Gen3,
            3,
            Some(port_a),
            || cur_bridge_tls,
            |tls| {
                bridge_tls = tls;
                0
            },
            Some(&mut pending),
            &mut mock,
            |_| {},
        );
        assert_eq!(res3, Ok(None));
        assert!(pending.is_empty());
        assert_eq!(pending.upstream_port, None);
        assert_eq!(bridge_tls, 1);
        assert_eq!(mock.lcs2 & 0xf, 1);
        assert_eq!((mock.lcs >> 16) & 0xf, 1);
        assert_eq!(mock.retrains, 2);

        // Legacy non-pending wrapper `apply_pcie_gen_override_with_upstream` delegates through
        // the shared core with `rollback_on_shortfall = false` so a settled shortfall returns the
        // achieved speed without attempting a rollback whose failed obligations cannot be retained.
        let mut prod_mock = GenericRollbackMock {
            lcs: (16 << 20) | (1 << 16),
            lcs2: 1,
            fail_lcs2_restore: false,
            retrains: 0,
        };
        let mut prod_bridge_tls = 1u32;
        let initial_prod_bridge_tls = prod_bridge_tls as i32;
        let res_prod = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || initial_prod_bridge_tls,
            |tls| {
                prod_bridge_tls = tls;
                0
            },
            &mut prod_mock,
            |_| {},
        );
        assert_eq!(
            res_prod,
            Some((PcieSpeed::Gen1, PcieSpeed::Gen3, PcieSpeed::Gen2))
        );
        assert_eq!(prod_bridge_tls, 3);
        assert_eq!(prod_mock.lcs2 & 0xf, 3);
        assert_eq!((prod_mock.lcs >> 16) & 0xf, 2);
        assert_eq!(prod_mock.retrains, 1);

        // Negative upstream TLS read errors abort before touching the bridge or endpoint.
        let mut err_mock = GenericRollbackMock {
            lcs: (16 << 20) | (1 << 16),
            lcs2: 1,
            fail_lcs2_restore: false,
            retrains: 0,
        };
        let mut set_called = false;
        let res_err = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || -5,
            |_| {
                set_called = true;
                0
            },
            &mut err_mock,
            |_| {},
        );
        assert_eq!(res_err, None);
        assert!(!set_called);
        assert_eq!(err_mock.retrains, 0);
    }

    #[test]
    fn deferred_generic_retrain_targets_before_when_saved_lcs2_is_higher() {
        struct HigherLcs2Mock {
            lcs: u32,
            lcs2: u32,
            retrains: u32,
        }
        impl RegisterIo for HigherLcs2Mock {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                Ok(match offset {
                    NV_XVE_LINK_CONTROL_STATUS => self.lcs,
                    NV_XVE_LINK_CONTROL_STATUS_2 => self.lcs2,
                    _ => 0,
                })
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS_2 => {
                        self.lcs2 = value & !0x8020_0000;
                    }
                    NV_XVE_LINK_CONTROL_STATUS if (value & LINK_CTRL_RETRAIN_BIT) != 0 => {
                        self.retrains += 1;
                        // Hardware retrains to whatever endpoint LCS2.TLS is currently set to.
                        let target = self.lcs2 & 0xf;
                        self.lcs = (self.lcs & !(0xf << 16)) | (target << 16);
                    }
                    _ => {}
                }
                Ok(())
            }
        }

        // Link drifted to Gen2 while saved baseline endpoint LCS2 had TLS=Gen3 and before=Gen1.
        let mut mock = HigherLcs2Mock {
            lcs: 2u32 << 16,
            lcs2: 3,
            retrains: 0,
        };
        let mut pending = PendingLegacyPcieRestore {
            generic_retrain_to: Some(PcieSpeed::Gen1),
            ..Default::default()
        };
        assert_eq!(pending.try_restore(&mut mock, |_| {}), Ok(()));
        assert!(pending.is_empty());
        assert_eq!((mock.lcs >> 16) & 0xf, 1);
        assert_eq!(mock.lcs2 & 0xf, 3);
        assert_eq!(mock.retrains, 1);
    }

    #[test]
    fn inline_generic_rollback_targets_before_when_saved_lcs2_is_higher() {
        struct ShortfallHigherLcs2Mock {
            lcs: u32,
            lcs2: u32,
            retrains: u32,
        }
        impl RegisterIo for ShortfallHigherLcs2Mock {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                Ok(match offset {
                    NV_XVE_LINK_CONTROL_STATUS => self.lcs,
                    NV_XVE_LINK_CONTROL_STATUS_2 => self.lcs2,
                    _ => 0,
                })
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS_2 => {
                        self.lcs2 = value & !0x8020_0000;
                    }
                    NV_XVE_LINK_CONTROL_STATUS if (value & LINK_CTRL_RETRAIN_BIT) != 0 => {
                        self.retrains += 1;
                        // Forward Gen3 target falls short at Gen2; recovery Gen1 target reaches Gen1.
                        let target = self.lcs2 & 0xf;
                        let settled = if target >= 3 { 2 } else { target };
                        self.lcs = (self.lcs & !(0xf << 16)) | (settled << 16);
                    }
                    _ => {}
                }
                Ok(())
            }
        }

        // Link starts negotiated at Gen1 while saved endpoint LCS2 already has TLS=Gen3
        // and upstream bridge TLS is already Gen3 (`prev_tls == None`).
        let mut mock = ShortfallHigherLcs2Mock {
            lcs: 1u32 << 16,
            lcs2: 3,
            retrains: 0,
        };
        let mut pending = PendingLegacyPcieRestore::default();
        let err = apply_pcie_gen_override_with_upstream_and_pending(
            3,
            PcieSpeed::Gen3,
            3,
            None,
            || 3,
            |_| 0,
            Some(&mut pending),
            &mut mock,
            |_| {},
        )
        .unwrap_err();
        assert_eq!(err.status, NvStatus(0x65));
        assert_eq!(err.cleanup_status, None);
        assert!(pending.is_empty());
        assert_eq!((mock.lcs >> 16) & 0xf, 1);
        assert_eq!(mock.lcs2 & 0xf, 3);
        assert_eq!(mock.retrains, 2);
    }

    #[test]
    fn set_target_speed_and_configure_aspm_reject_bar0_sentinels_without_writes() {
        struct SentinelMock {
            lcs: u32,
            lcs2: u32,
            writes: u32,
        }
        impl RegisterIo for SentinelMock {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                Ok(match offset {
                    NV_XVE_LINK_CONTROL_STATUS => self.lcs,
                    NV_XVE_LINK_CONTROL_STATUS_2 => self.lcs2,
                    _ => 0,
                })
            }
            fn write32(&mut self, _offset: u32, _value: u32) -> Result<(), NvStatus> {
                self.writes += 1;
                Ok(())
            }
        }

        let bif = PcieBifState::new(PcieSpeed::Gen3);
        for &(lcs, lcs2) in &[
            (u32::MAX, 1),
            (1u32 << 16, u32::MAX),
            (0xbadf_1234, 1),
            (1u32 << 16, 0xbadf_5678),
        ] {
            let mut mock = SentinelMock {
                lcs,
                lcs2,
                writes: 0,
            };
            assert_eq!(
                bif.set_target_speed(&mut mock, PcieSpeed::Gen3),
                Err(NvStatus(0x56))
            );
            assert_eq!(mock.writes, 0);
        }
        for &lcs in &[u32::MAX, 0xbadf_1234] {
            let mut mock = SentinelMock {
                lcs,
                lcs2: 1,
                writes: 0,
            };
            assert_eq!(
                bif.configure_aspm(&mut mock, AspmMode::L0sL1),
                Err(NvStatus(0x56))
            );
            assert_eq!(mock.writes, 0);
        }
    }

    #[test]
    fn upstream_getter_absent_bridge_aborts_while_zero_tls_retrains_endpoint() {
        struct CountingMock {
            lcs: u32,
            lcs2: u32,
            cfg0: u32,
            writes: u32,
        }
        impl CountingMock {
            fn gen1() -> Self {
                Self {
                    lcs: 1u32 << 16,
                    lcs2: 1,
                    cfg0: 0x0038_0000,
                    writes: 0,
                }
            }
        }
        impl RegisterIo for CountingMock {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                Ok(match offset {
                    NV_XVE_PRIV_XV_BLKCG2_PCIE => 0x1001,
                    NV_XVE_LINK_CONTROL_STATUS => self.lcs,
                    NV_XVE_LINK_CONTROL_STATUS_2 => self.lcs2,
                    NV_XP_PL_LINK_CONFIG_0 => self.cfg0,
                    _ => 0,
                })
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                self.writes += 1;
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS_2 => self.lcs2 = value & !0x8020_0000,
                    NV_XVE_LINK_CONTROL_STATUS if (value & LINK_CTRL_RETRAIN_BIT) != 0 => {
                        let target = self.lcs2 & 0xf;
                        self.lcs = (self.lcs & !(0xf << 16)) | (target << 16);
                    }
                    NV_XP_PL_LINK_CONFIG_0 => {
                        self.cfg0 = value & !0x1f;
                        if (value & 0x1) != 0 {
                            let target = match (value >> 18) & 0x3 {
                                0 => 3u32,
                                1 => 2,
                                _ => 1,
                            };
                            self.lcs = (self.lcs & !(0xf << 16)) | (target << 16);
                        }
                    }
                    _ => {}
                }
                Ok(())
            }
        }

        // Vanished bridge (-ENODEV when upstream_raw != 0) and missing device (-EINVAL = -22)
        // must abort before calling set_upstream_tls or writing any endpoint register.
        for &err_rc in &[ERRNO_ENODEV, -22i32] {
            let mut mock = CountingMock::gen1();
            let mut set_calls = 0u32;
            let err = apply_pcie_gen_override_checked(
                3,
                PcieSpeed::Gen3,
                3,
                || err_rc,
                |_| {
                    set_calls += 1;
                    0
                },
                &mut mock,
                |_| {},
            )
            .unwrap_err();
            assert_eq!(err.status, NvStatus(0x56));
            assert_eq!(set_calls, 0);
            assert_eq!(mock.writes, 0);
        }

        // Vanished bridge (-ENODEV when upstream_port is Some even if upstream_raw == 0)
        // must also abort fail-closed.
        let mut vanished_mock = CountingMock::gen1();
        let mut vanished_set_calls = 0u32;
        let vanished_err = apply_pcie_gen_override_with_upstream_and_pending(
            3,
            PcieSpeed::Gen3,
            0,
            Some(UpstreamPortId {
                bdf_key: 1,
                vid_did: 0x8086_1234,
                dsn: 0,
            }),
            || ERRNO_ENODEV,
            |_| {
                vanished_set_calls += 1;
                0
            },
            None,
            &mut vanished_mock,
            |_| {},
        )
        .unwrap_err();
        assert_eq!(vanished_err.status, NvStatus(0x56));
        assert_eq!(vanished_set_calls, 0);
        assert_eq!(vanished_mock.writes, 0);

        // Root-bus / VFIO topology (upstream_raw == 0, upstream_port == None, -ENODEV)
        // preserves endpoint-only retraining on both generic and legacy XP BIF paths
        // (including pending-aware callers), while -EINVAL still aborts.
        let mut non_pending_mock = CountingMock::gen1();
        let mut non_pending_set_calls = 0u32;
        let non_pending_ok = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            0,
            || ERRNO_ENODEV,
            |_| {
                non_pending_set_calls += 1;
                0
            },
            &mut non_pending_mock,
            |_| {},
        );
        assert_eq!(
            non_pending_ok,
            Some((PcieSpeed::Gen1, PcieSpeed::Gen3, PcieSpeed::Gen3))
        );
        assert_eq!(non_pending_set_calls, 0);
        assert!(non_pending_mock.writes >= 2);

        let mut pending_mock = CountingMock::gen1();
        let mut pending_set_calls = 0u32;
        let mut pending = PendingLegacyPcieRestore::default();
        let pending_ok = apply_pcie_gen_override_with_upstream_and_pending(
            3,
            PcieSpeed::Gen3,
            0,
            None,
            || ERRNO_ENODEV,
            |_| {
                pending_set_calls += 1;
                0
            },
            Some(&mut pending),
            &mut pending_mock,
            |_| {},
        )
        .unwrap();
        assert_eq!(
            pending_ok,
            Some((PcieSpeed::Gen1, PcieSpeed::Gen3, PcieSpeed::Gen3))
        );
        assert_eq!(pending_set_calls, 0);
        assert!(pending.is_empty());

        let mut legacy_xp_mock = CountingMock::gen1();
        let mut legacy_xp_set_calls = 0u32;
        let legacy_xp_ok = apply_legacy_bif_pcie_gen_override_with_upstream_and_pending(
            LegacyBifChip::Gp102ToGp104,
            3,
            0,
            None,
            || ERRNO_ENODEV,
            |_| {
                legacy_xp_set_calls += 1;
                0
            },
            Some(&mut pending),
            &mut legacy_xp_mock,
            |_| {},
        )
        .unwrap();
        assert_eq!(
            legacy_xp_ok,
            Some((PcieSpeed::Gen1, PcieSpeed::Gen3, PcieSpeed::Gen3))
        );
        assert_eq!(legacy_xp_set_calls, 0);
        assert!(pending.is_empty());

        let mut einval_mock = CountingMock::gen1();
        let mut einval_set_calls = 0u32;
        let non_pending_einval = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            0,
            || -22,
            |_| {
                einval_set_calls += 1;
                0
            },
            &mut einval_mock,
            |_| {},
        );
        assert_eq!(non_pending_einval, None);
        assert_eq!(einval_set_calls, 0);
        assert_eq!(einval_mock.writes, 0);

        // Both legacy XP BIF entrypoints must also reject negative upstream getter results
        // (-EINVAL, -EIO, and -ENODEV with a reported bridge) before writing any endpoint register.
        let reported_port = Some(UpstreamPortId {
            bdf_key: 1,
            vid_did: 0x8086_1234,
            dsn: 0,
        });
        for &(upstream_raw, upstream_port, err_rc) in &[
            (0u32, None, -22i32),
            (0u32, None, -5i32),
            (3u32, None, ERRNO_ENODEV),
            (0u32, reported_port, ERRNO_ENODEV),
        ] {
            if upstream_port.is_none() {
                let mut auto_mock = CountingMock::gen1();
                let mut auto_set_calls = 0u32;
                let auto_err = apply_legacy_bif_link_speed_with_upstream(
                    LegacyBifChip::Gp102ToGp104,
                    upstream_raw,
                    || err_rc,
                    |_| {
                        auto_set_calls += 1;
                        0
                    },
                    &mut auto_mock,
                    |_| {},
                )
                .unwrap_err();
                assert_eq!(auto_err, LegacyBifError::primary(NvStatus(0x56)));
                assert_eq!(auto_set_calls, 0);
                assert_eq!(auto_mock.writes, 0);
            }
            let mut ovr_mock = CountingMock::gen1();
            let mut ovr_set_calls = 0u32;
            let mut ovr_pending = PendingLegacyPcieRestore::default();
            let ovr_err = apply_legacy_bif_pcie_gen_override_with_upstream_and_pending(
                LegacyBifChip::Gp102ToGp104,
                3,
                upstream_raw,
                upstream_port,
                || err_rc,
                |_| {
                    ovr_set_calls += 1;
                    0
                },
                Some(&mut ovr_pending),
                &mut ovr_mock,
                |_| {},
            )
            .unwrap_err();
            assert_eq!(ovr_err, LegacyBifError::primary(NvStatus(0x56)));
            assert_eq!(ovr_set_calls, 0);
            assert_eq!(ovr_mock.writes, 0);
            assert!(ovr_pending.is_empty());
        }

        // Automatic legacy setup must also reject getter errors before endpoint writes
        // even when the initial settled sample already meets target (a refreshed sample
        // after prerequisites could still fall below target).
        let mut auto_gen3_mock = CountingMock::gen1();
        auto_gen3_mock.lcs = (16 << 20) | (3 << 16);
        let mut auto_gen3_set_calls = 0u32;
        let auto_gen3_err = apply_legacy_bif_link_speed_with_upstream(
            LegacyBifChip::Gp102ToGp104,
            3,
            || -5,
            |_| {
                auto_gen3_set_calls += 1;
                0
            },
            &mut auto_gen3_mock,
            |_| {},
        )
        .unwrap_err();
        assert_eq!(auto_gen3_err, LegacyBifError::primary(NvStatus(0x56)));
        assert_eq!(auto_gen3_set_calls, 0);
        assert_eq!(auto_gen3_mock.writes, 0);

        // Legitimate unprogrammed 0 TLS baseline skips set_upstream_tls and still retrains endpoint.
        let mut mock = CountingMock::gen1();
        let mut set_calls = 0u32;
        let ok = apply_pcie_gen_override_checked(
            3,
            PcieSpeed::Gen3,
            3,
            || 0,
            |_| {
                set_calls += 1;
                0
            },
            &mut mock,
            |_| {},
        )
        .unwrap();
        assert_eq!(
            ok,
            Some((PcieSpeed::Gen1, PcieSpeed::Gen3, PcieSpeed::Gen3))
        );
        assert_eq!(set_calls, 0);
        assert!(mock.writes >= 2);
    }

    #[test]
    fn deferred_xve_restore_preserves_unrelated_bits_and_anonymous_upstream_pair() {
        // 1. `record_pending` must not attach a newer port identity to an existing anonymous
        // `upstream_tls` baseline (matching `merge_from`).
        let mut pending = PendingLegacyPcieRestore {
            upstream_tls: Some(1),
            upstream_port: None,
            ..PendingLegacyPcieRestore::default()
        };
        let state = UpstreamTlsState {
            prev_tls: Some(2),
            port: Some(UpstreamPortId {
                bdf_key: 0x0000_0008,
                vid_did: 0x8086_1901,
                dsn: 1,
            }),
        };
        state.record_pending(Some(&mut pending));
        assert_eq!(pending.upstream_tls, Some(1));
        assert_eq!(pending.upstream_port, None);

        // 2. Deferred `xve_lcs2` and `xve_dev_ctrl` restoration must RMW only TLS[3:0] and
        // Extended Tag bit 8 while preserving intervening unrelated control bits and masking RW1C.
        struct XveRmwMock {
            lcs2: u32,
            dev_ctrl: u32,
            wrote_lcs2: Option<u32>,
            wrote_dev_ctrl: Option<u32>,
        }
        impl RegisterIo for XveRmwMock {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS_2 => Ok(self.lcs2),
                    NV_XVE_DEVICE_CONTROL_STATUS => Ok(self.dev_ctrl),
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS_2 => {
                        self.wrote_lcs2 = Some(value);
                        self.lcs2 = value;
                        Ok(())
                    }
                    NV_XVE_DEVICE_CONTROL_STATUS => {
                        self.wrote_dev_ctrl = Some(value);
                        self.dev_ctrl = value;
                        Ok(())
                    }
                    _ => Ok(()),
                }
            }
        }

        // Saved snapshots had TLS=1 (bit 4=0) and ExtTag=0 (MRRS/MPS bits=0x2000), while hardware
        // later gained unrelated control bits (bit 4=0x10 in LCS2, bit 12=0x1000 + RW1C in DEV_CTRL).
        let mut mock = XveRmwMock {
            lcs2: LINK_STATUS2_RW1C_MASK | 0x0010 | 3,
            dev_ctrl: DEV_STATUS_RW1C_MASK | 0x1000 | 0x100,
            wrote_lcs2: None,
            wrote_dev_ctrl: None,
        };
        let mut restore = PendingLegacyPcieRestore {
            xve_lcs2: Some(1),
            xve_dev_ctrl: Some(0x2000),
            ..PendingLegacyPcieRestore::default()
        };
        restore
            .try_restore_with_upstream(&mut mock, None, |_| 0, |_| {})
            .unwrap();
        assert!(restore.is_empty());
        assert_eq!(mock.wrote_lcs2, Some(0x0010 | 1));
        assert_eq!(mock.wrote_dev_ctrl, Some(0x1000));
    }

    #[test]
    fn force_link_speed_waits_for_entry_training_before_accepting_speed() {
        struct EntryTrainingMock {
            training_polls: u32,
            settled_seen: bool,
            lcs: u32,
            lcs2: u32,
            retrains: u32,
        }
        impl RegisterIo for EntryTrainingMock {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS => {
                        if self.training_polls > 0 {
                            self.training_polls -= 1;
                            // Transiently reports Gen3 while training is still active, then settles Gen1.
                            Ok((16 << 20) | LINK_STATUS_TRAINING_BIT | (3 << 16))
                        } else if !self.settled_seen {
                            self.settled_seen = true;
                            Ok(self.lcs)
                        } else if (self.lcs2 & 0xf) == 1 {
                            // Any redundant second status read before `set_target_speed` writes LCS2
                            // would observe restarted training transiently reporting Gen3.
                            Ok((16 << 20) | LINK_STATUS_TRAINING_BIT | (3 << 16))
                        } else {
                            Ok(self.lcs)
                        }
                    }
                    NV_XVE_LINK_CONTROL_STATUS_2 => Ok(self.lcs2),
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS_2 => self.lcs2 = value & !LINK_STATUS2_RW1C_MASK,
                    NV_XVE_LINK_CONTROL_STATUS if (value & LINK_CTRL_RETRAIN_BIT) != 0 => {
                        self.retrains += 1;
                        let target = self.lcs2 & 0xf;
                        self.lcs = (16 << 20) | (target << 16);
                    }
                    _ => {}
                }
                Ok(())
            }
        }

        let bif = PcieBifState::new(PcieSpeed::Gen3);
        let mut regs = EntryTrainingMock {
            training_polls: 2,
            settled_seen: false,
            lcs: (16 << 20) | (1 << 16),
            lcs2: 1,
            retrains: 0,
        };
        let res =
            bif.force_link_speed_with_retrain(&mut regs, PcieSpeed::Gen3, PcieSpeed::Gen3, |_| {});
        assert_eq!(res, Ok((PcieSpeed::Gen1, PcieSpeed::Gen3)));
        assert_eq!(regs.retrains, 1);
    }
}

#[cfg(test)]
mod pex_tests {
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
        // Settled entry read, target write, pre-strobe wait, strobe, post-poll.
        for fail_at in 4..=6 {
            let mut regs = FaultBifRegs::new(fail_at);
            assert_eq!(
                bif.force_link_speed_with_retrain_pex(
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
            bif.force_link_speed_with_retrain_pex(
                &mut regs,
                PcieSpeed::Gen3,
                PcieSpeed::Gen3,
                |_| {},
            ),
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
                bif.force_link_speed_with_retrain_pex(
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
    fn read_link_status_rejects_pri_fault_readback() {
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        for fault in [u32::MAX, 0xbad0_0000, 0xbadf_1100] {
            let mut regs = MockBifRegs {
                lcs: fault,
                lcs2: 3,
            };
            assert_eq!(
                bif.read_link_status_pex(&mut regs),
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
            bif.read_link_status_pex(&mut gen1).unwrap().speed,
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
                    true,
                    |_| {},
                ),
                Err((crate::gpu::stage::GPU_IS_LOST, None)),
                "{fault:#x}"
            );
        }
    }

    #[test]
    fn tracked_transition_keeps_settled_entry_speed_when_next_read_fails() {
        struct EntrySettledThenFault {
            reads: u32,
        }
        impl RegisterIo for EntrySettledThenFault {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS => {
                        self.reads += 1;
                        match self.reads {
                            1 => Ok((16 << 20) | LINK_STATUS_TRAINING_BIT | (3 << 16)),
                            2 => Ok((16 << 20) | (2 << 16)),
                            _ => Err(NvStatus(0x20)),
                        }
                    }
                    NV_XVE_LINK_CONTROL_STATUS_2 => Ok(1),
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, _offset: u32, _value: u32) -> Result<(), NvStatus> {
                Ok(())
            }
        }
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        let mut regs = EntrySettledThenFault { reads: 0 };
        // Entry reports Gen3 mid-training; the training-clear poll settles at Gen2;
        // the following status read fails. The retained baseline must be the settled
        // Gen2 sample, not the transient training-time Gen3 entry speed.
        let res = bif.transition_link_speed_with_retrain_tracked(
            &mut regs,
            PcieSpeed::Gen1,
            PcieSpeed::Gen3,
            false,
            |_| {},
        );
        assert_eq!(res, Err((NvStatus(0x20), Some(PcieSpeed::Gen2))));
    }

    #[test]
    fn tracked_transition_rejects_invalid_entry_speed_without_pex_fallback() {
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        // Speed encoding 0 in the entry word is not Gen1: it has no baseline.
        let mut regs = MockBifRegs {
            lcs: 16 << 20,
            lcs2: 1,
        };
        assert_eq!(
            bif.transition_link_speed_with_retrain_tracked(
                &mut regs,
                PcieSpeed::Gen3,
                PcieSpeed::Gen3,
                false,
                |_| {},
            ),
            Err((NvStatus(0x56), None))
        );
        assert_eq!(
            regs.lcs2, 1,
            "no endpoint target written without a baseline"
        );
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
        let st = bif.read_link_status_pex(&mut regs).unwrap();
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
            .force_link_speed_with_retrain_pex(&mut regs, PcieSpeed::Gen2, PcieSpeed::Gen2, |_| {})
            .unwrap();
        assert_eq!(before, PcieSpeed::Gen1);
        assert_eq!(regs.lcs2 & 0xf, 2);

        // Stuck LINK_STATUS_TRAINING_BIT must time out and roll back lcs2.
        let mut stuck = MockBifRegs {
            lcs: LINK_STATUS_TRAINING_BIT | (1 << 16),
            lcs2: 1,
        };
        assert_eq!(
            bif.force_link_speed_with_retrain_pex(
                &mut stuck,
                PcieSpeed::Gen3,
                PcieSpeed::Gen3,
                |_| {}
            ),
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
            .force_link_speed_with_retrain_pex(&mut regs, PcieSpeed::Gen4, upstream, |_| {})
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
                true,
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
                true,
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
                true,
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
                true,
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
                true,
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
                true,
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
                true,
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
                true,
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
            true,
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
            true,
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
        assert_eq!(regs.inner.link_control, 0x0064_0003 | 4);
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
                true,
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
        command_read_failed: bool,
    }

    impl RegisterIo for FailingSpeedControl {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            if offset == NV_XVE_PEX_LINK_CONTROL
                && self.inner.link_control & 4 != 0
                && !self.command_read_failed
            {
                self.command_read_failed = true;
                return Err(PEX_LINK_TRAIN_TIMEOUT);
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
        assert_eq!(regs.link_control, 0x0064_0003 | 4);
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
            command_read_failed: false,
        };
        assert_eq!(
            bif.force_link_speed_with_pex(&mut regs, PcieSpeed::Gen1, |_| {}),
            Err(NvStatus(0x20))
        );
        assert!(regs.command_read_failed, "command readback failed");
        assert_eq!(
            regs.speed_writes, 2,
            "restore attempted after idle confirmation"
        );
        assert_eq!(regs.inner.link_control & 4, 4, "hold bit pending");

        // The next call clears the pending hold, runs normally, and restores the
        // original word (bit 2 clear).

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
                true,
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
                true,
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
                true,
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
                true,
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
                true,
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
                true,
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

    #[test]
    fn mirror_writes_mask_rw1c_status_bits() {
        struct Rw1cRegs {
            lcs: u32,
            lcs2: u32,
            lcs_writes: u32,
            lcs2_writes: u32,
            rw1c_written: bool,
            fail_next_lcs_read: bool,
        }
        impl RegisterIo for Rw1cRegs {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS => {
                        if self.fail_next_lcs_read {
                            self.fail_next_lcs_read = false;
                            return Err(NvStatus(0x56));
                        }
                        Ok(self.lcs)
                    }
                    NV_XVE_LINK_CONTROL_STATUS_2 => Ok(self.lcs2),
                    NV_XVE_LINK_SPEED_CONTROL => Ok(0x0064_0003),
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS_2 => {
                        self.lcs2_writes += 1;
                        if value & LINK_STATUS2_RW1C_MASK != 0 {
                            self.rw1c_written = true;
                        }
                        self.lcs2 = value & !LINK_STATUS2_RW1C_MASK;
                    }
                    NV_XVE_LINK_CONTROL_STATUS => {
                        self.lcs_writes += 1;
                        if value & LINK_STATUS_RW1C_MASK != 0 {
                            self.rw1c_written = true;
                        }
                        if value & LINK_CTRL_RETRAIN_BIT != 0 {
                            if self.lcs_writes == 1 {
                                self.fail_next_lcs_read = true;
                            }
                            let generation = self.lcs2 & 0xf;
                            self.lcs = (16 << 20) | (generation << 16) | LINK_STATUS_RW1C_MASK;
                        } else {
                            self.lcs = (value & !LINK_STATUS_RW1C_MASK) | LINK_STATUS_RW1C_MASK;
                        }
                    }
                    _ => {}
                }
                Ok(())
            }
        }
        let mut regs = Rw1cRegs {
            lcs: (16 << 20) | (1 << 16) | LINK_STATUS_RW1C_MASK,
            lcs2: 1 | LINK_STATUS2_RW1C_MASK,
            lcs_writes: 0,
            lcs2_writes: 0,
            rw1c_written: false,
            fail_next_lcs_read: false,
        };
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        assert_eq!(
            bif.force_link_speed_with_retrain_pex(
                &mut regs,
                PcieSpeed::Gen3,
                PcieSpeed::Gen3,
                |_| {},
            ),
            Err(NvStatus(0x56))
        );
        assert!(!regs.rw1c_written, "mirror writes must mask RW1C bits");
        assert_eq!(regs.lcs_writes, 2, "forward and rollback strobes");
        assert_eq!(regs.lcs2_writes, 2, "target and rollback target writes");
        assert_eq!(regs.lcs2 & 0xf, 1);
    }

    #[test]
    fn retrain_waits_before_strobes_and_delays_after_strobe() {
        struct DelayedRegs<'a> {
            lcs: u32,
            lcs2: u32,
            target_written: bool,
            pre_busy_served: bool,
            strobe_seen: bool,
            strobe_writes: u32,
            strobe_before_clear: bool,
            delays: &'a core::cell::Cell<u32>,
            delays_at_post_strobe_read: Option<u32>,
        }
        impl RegisterIo for DelayedRegs<'_> {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS => {
                        if self.target_written && !self.strobe_seen && !self.pre_busy_served {
                            self.pre_busy_served = true;
                            return Ok((16 << 16) | (16 << 20) | LINK_STATUS_TRAINING_BIT);
                        }
                        if self.strobe_seen && self.delays_at_post_strobe_read.is_none() {
                            self.delays_at_post_strobe_read = Some(self.delays.get());
                        }
                        Ok(self.lcs)
                    }
                    NV_XVE_LINK_CONTROL_STATUS_2 => Ok(self.lcs2),
                    NV_XVE_LINK_SPEED_CONTROL => Ok(0x0064_0003),
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS_2 => {
                        self.lcs2 = value;
                        if value & 0xf == 3 {
                            self.target_written = true;
                        }
                    }
                    NV_XVE_LINK_CONTROL_STATUS if value & LINK_CTRL_RETRAIN_BIT != 0 => {
                        self.strobe_writes += 1;
                        if !self.pre_busy_served {
                            self.strobe_before_clear = true;
                        }
                        self.strobe_seen = true;
                        let generation = self.lcs2 & 0xf;
                        self.lcs = (16 << 20) | (generation << 16);
                    }
                    _ => {}
                }
                Ok(())
            }
        }
        let delays = core::cell::Cell::new(0u32);
        let mut regs = DelayedRegs {
            lcs: (16 << 20) | (1 << 16),
            lcs2: 1,
            target_written: false,
            pre_busy_served: false,
            strobe_seen: false,
            strobe_writes: 0,
            strobe_before_clear: false,
            delays: &delays,
            delays_at_post_strobe_read: None,
        };
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        assert_eq!(
            bif.force_link_speed_with_retrain_pex(
                &mut regs,
                PcieSpeed::Gen3,
                PcieSpeed::Gen3,
                |us| {
                    if us == 500 {
                        delays.set(delays.get() + 1);
                    }
                },
            ),
            Ok((PcieSpeed::Gen1, PcieSpeed::Gen3))
        );
        assert!(
            regs.pre_busy_served,
            "forward path waited for busy training"
        );
        assert!(
            !regs.strobe_before_clear,
            "no strobe may be issued while prior training is active"
        );
        assert_eq!(regs.strobe_writes, 1);
        assert!(
            regs.delays_at_post_strobe_read.unwrap_or(0) >= 2,
            "pre-wait and post-strobe delays ran before polling settled"
        );
    }

    #[test]
    fn mirror_only_transition_skips_unreadable_pex_registers() {
        struct MirrorOnlyRegs {
            lcs: u32,
            control_reads: u32,
            pex_reads: u32,
        }
        impl RegisterIo for MirrorOnlyRegs {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS => Ok(self.lcs),
                    NV_XVE_LINK_CONTROL_STATUS_2 => Ok(1),
                    NV_XVE_LINK_SPEED_CONTROL => {
                        self.control_reads += 1;
                        Err(NvStatus(0x21))
                    }
                    NV_XVE_PEX_LINK_CONTROL => {
                        self.pex_reads += 1;
                        Err(PEX_LINK_TRAIN_TIMEOUT)
                    }
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, _offset: u32, _value: u32) -> Result<(), NvStatus> {
                Ok(())
            }
        }
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        let mut regs = MirrorOnlyRegs {
            lcs: (16 << 20) | (1 << 16),
            control_reads: 0,
            pex_reads: 0,
        };
        assert_eq!(
            bif.transition_link_speed_with_retrain_tracked(
                &mut regs,
                PcieSpeed::Gen1,
                PcieSpeed::Gen3,
                false,
                |_| {},
            ),
            Ok((PcieSpeed::Gen1, PcieSpeed::Gen1))
        );
        assert_eq!(regs.control_reads, 0);
        assert_eq!(regs.pex_reads, 0);
        assert_eq!(
            bif.transition_link_speed_with_retrain_tracked(
                &mut regs,
                PcieSpeed::Gen1,
                PcieSpeed::Gen3,
                true,
                |_| {},
            ),
            Err((PEX_LINK_TRAIN_TIMEOUT, Some(PcieSpeed::Gen1))),
            "an unconfirmed PEX command must fail before any hold access"
        );
        assert_eq!(regs.pex_reads, 1);
        assert_eq!(
            regs.control_reads, 0,
            "PEX idle is confirmed before touching the hold register"
        );
    }

    #[test]
    fn force_pex_tracks_hold_obligation_after_entry_clear_write_failure() {
        struct HoldClearFailRegs {
            control_writes: u32,
            pex_reads: u32,
        }
        impl RegisterIo for HoldClearFailRegs {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    NV_XVE_LINK_SPEED_CONTROL => Ok(0x0064_0003 | 4),
                    NV_XVE_PEX_LINK_CONTROL => {
                        self.pex_reads += 1;
                        Ok(0)
                    }
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, _value: u32) -> Result<(), NvStatus> {
                if offset == NV_XVE_LINK_SPEED_CONTROL {
                    self.control_writes += 1;
                    return Err(NvStatus(0x20));
                }
                Ok(())
            }
        }
        let mut regs = HoldClearFailRegs {
            control_writes: 0,
            pex_reads: 0,
        };
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        let (result, hold_pending) =
            bif.force_link_speed_with_pex_tracked(&mut regs, PcieSpeed::Gen3, |_| {});
        assert_eq!(result, Err(NvStatus(0x20)));
        assert!(
            hold_pending,
            "observed set hold with failed clear must remain a known obligation"
        );
        assert_eq!(regs.control_writes, 1);
        assert_eq!(
            regs.pex_reads, 1,
            "PEX idle is confirmed before the inherited hold is cleared"
        );
    }

    #[test]
    fn force_pex_leaves_an_inherited_hold_untouched_while_pex_is_busy() {
        struct BusyInheritedHoldRegs {
            link_control: u32,
            pex_reads: u32,
            control_writes: u32,
        }
        impl RegisterIo for BusyInheritedHoldRegs {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    NV_XVE_LINK_SPEED_CONTROL => Ok(self.link_control),
                    NV_XVE_PEX_LINK_CONTROL => {
                        self.pex_reads += 1;
                        Ok(1)
                    }
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == NV_XVE_LINK_SPEED_CONTROL {
                    self.control_writes += 1;
                    self.link_control = value;
                }
                Ok(())
            }
        }
        let mut regs = BusyInheritedHoldRegs {
            // Inherited hold bit set plus the low control bits.
            link_control: 0x0064_0003 | 4,
            pex_reads: 0,
            control_writes: 0,
        };
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        let mut delays = 0u32;
        let (result, hold_pending) =
            bif.force_link_speed_with_pex_tracked(&mut regs, PcieSpeed::Gen3, |_| delays += 1);
        assert_eq!(result, Err(PEX_LINK_TRAIN_TIMEOUT));
        assert!(
            hold_pending,
            "the observed inherited hold stays a pending obligation"
        );
        assert_eq!(delays, 200, "bounded idle polling before giving up");
        assert_eq!(regs.pex_reads, 201, "initial sample plus bounded polls");
        assert_eq!(
            regs.control_writes, 0,
            "busy PEX leaves the inherited hold untouched"
        );
        assert_eq!(regs.link_control, 0x0064_0003 | 4);
    }

    #[test]
    fn pex_completion_rejects_invalid_settled_speed_and_accepts_gen1() {
        struct CompletedSpeedRegs {
            lcs: u32,
            link_control: u32,
            pex_command: u32,
            triggered: bool,
            completion_word: u32,
        }
        impl RegisterIo for CompletedSpeedRegs {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS => {
                        if self.triggered {
                            Ok(self.completion_word)
                        } else {
                            Ok(self.lcs)
                        }
                    }
                    NV_XVE_LINK_SPEED_CONTROL => Ok(self.link_control),
                    NV_XVE_PEX_LINK_CONTROL => Ok(self.pex_command),
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    NV_XVE_LINK_SPEED_CONTROL => self.link_control = value,
                    NV_XVE_PEX_LINK_CONTROL => {
                        if value & 15 == 1 {
                            self.triggered = true;
                            self.pex_command = value & !PEX_COMMAND_MASK;
                        } else {
                            self.pex_command = value;
                        }
                    }
                    _ => {}
                }
                Ok(())
            }
        }

        let bif = PcieBifState::new(PcieSpeed::Gen3);
        let mut regs = CompletedSpeedRegs {
            lcs: (16 << 20) | (1 << 16),
            link_control: 0x0064_0003,
            pex_command: 0,
            triggered: false,
            completion_word: 16 << 20,
        };
        assert_eq!(
            bif.force_link_speed_with_pex(&mut regs, PcieSpeed::Gen3, |_| {}),
            Err(NvStatus(0x56)),
            "invalid completed speed encoding 0 is rejected"
        );
        assert_eq!(
            regs.link_control, 0x0064_0003,
            "link-speed control restored after invalid completion"
        );

        let mut gen1 = CompletedSpeedRegs {
            lcs: (16 << 20) | (1 << 16),
            link_control: 0x0064_0003,
            pex_command: 0,
            triggered: false,
            completion_word: (16 << 20) | (1 << 16),
        };
        assert_eq!(
            bif.force_link_speed_with_pex(&mut gen1, PcieSpeed::Gen3, |_| {}),
            Ok(PcieSpeed::Gen1),
            "valid Gen1 completion remains an accepted shortfall"
        );
        assert_eq!(gen1.link_control, 0x0064_0003);
    }

    #[test]
    fn pex_completion_budget_expiry_reports_timeout_with_zero_speed() {
        struct BusyZeroCompletionRegs {
            lcs: u32,
            link_control: u32,
            pex_command: u32,
            triggered: bool,
            completion_word: u32,
        }
        impl RegisterIo for BusyZeroCompletionRegs {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS => {
                        if self.triggered {
                            Ok(self.completion_word)
                        } else {
                            Ok(self.lcs)
                        }
                    }
                    NV_XVE_LINK_SPEED_CONTROL => Ok(self.link_control),
                    NV_XVE_PEX_LINK_CONTROL => {
                        if self.triggered {
                            Ok(1)
                        } else {
                            Ok(self.pex_command)
                        }
                    }
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    NV_XVE_LINK_SPEED_CONTROL => self.link_control = value,
                    NV_XVE_PEX_LINK_CONTROL => {
                        if value & 15 == 1 {
                            self.triggered = true;
                        } else {
                            self.pex_command = value;
                        }
                    }
                    _ => {}
                }
                Ok(())
            }
        }
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        let mut regs = BusyZeroCompletionRegs {
            lcs: (16 << 20) | (1 << 16),
            link_control: 0x0064_0003,
            pex_command: 0,
            triggered: false,
            completion_word: 16 << 20,
        };
        let (result, hold_pending) =
            bif.force_link_speed_with_pex_tracked(&mut regs, PcieSpeed::Gen3, |_| {});
        assert_eq!(result, Err(PEX_LINK_TRAIN_TIMEOUT));
        assert!(hold_pending);
        assert_eq!(regs.link_control, 0x0064_0003 | 4, "hold stays set while busy");
    }

    #[test]
    fn transition_clears_a_held_control_word_only_after_pex_idle() {
        struct HoldOrderRegs {
            lcs: u32,
            lcs2: u32,
            link_control: u32,
            pex_busy: bool,
            pex_reads: u32,
            control_writes: u32,
            clear_after_pex_read: bool,
        }
        impl RegisterIo for HoldOrderRegs {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS => Ok(self.lcs),
                    NV_XVE_LINK_CONTROL_STATUS_2 => Ok(self.lcs2),
                    NV_XVE_LINK_SPEED_CONTROL => Ok(self.link_control),
                    NV_XVE_PEX_LINK_CONTROL => {
                        self.pex_reads += 1;
                        Ok(if self.pex_busy { 1 } else { 0 })
                    }
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    NV_XVE_LINK_SPEED_CONTROL => {
                        self.control_writes += 1;
                        self.clear_after_pex_read |= self.pex_reads > 0;
                        self.link_control = value;
                    }
                    NV_XVE_LINK_CONTROL_STATUS_2 => self.lcs2 = value,
                    NV_XVE_LINK_CONTROL_STATUS => {
                        if value & LINK_CTRL_RETRAIN_BIT != 0 {
                            self.lcs = (16 << 20) | ((self.lcs2 & 0xf) << 16);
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

        let mut busy = HoldOrderRegs {
            lcs: (16 << 20) | (3 << 16),
            lcs2: 3,
            link_control: 0x0064_0003 | 4,
            pex_busy: true,
            pex_reads: 0,
            control_writes: 0,
            clear_after_pex_read: false,
        };
        assert_eq!(
            bif.transition_link_speed_with_retrain_tracked(
                &mut busy,
                PcieSpeed::Gen3,
                PcieSpeed::Gen3,
                true,
                |_| {},
            ),
            Err((PEX_LINK_TRAIN_TIMEOUT, Some(PcieSpeed::Gen3)))
        );
        assert_eq!(busy.pex_reads, 1);
        assert_eq!(
            busy.control_writes, 0,
            "busy PEX leaves the inherited hold untouched"
        );
        assert_eq!(busy.link_control & 4, 4, "hold bit still pending");

        let mut idle = HoldOrderRegs {
            lcs: (16 << 20) | (3 << 16),
            lcs2: 3,
            link_control: 0x0064_0003 | 4,
            pex_busy: false,
            pex_reads: 0,
            control_writes: 0,
            clear_after_pex_read: false,
        };
        assert_eq!(
            bif.transition_link_speed_with_retrain_tracked(
                &mut idle,
                PcieSpeed::Gen3,
                PcieSpeed::Gen3,
                true,
                |_| {},
            ),
            Ok((PcieSpeed::Gen3, PcieSpeed::Gen3))
        );
        assert_eq!(idle.control_writes, 1, "hold restored once PEX is idle");
        assert!(
            idle.clear_after_pex_read,
            "PEX idle confirmed before the hold restore write"
        );
        assert_eq!(idle.link_control, 0x0064_0003);
    }
}

#[cfg(test)]
mod legacy_pex_tests {
    use super::*;

    /// Register mock covering both the legacy XP mirror-retrain path and the
    /// PEX link-training path on the shared `NV_XP_PL_LINK_CONFIG_0` /
    /// `NV_XVE_PEX_LINK_CONTROL` (`0x8c040`) register. A first write to
    /// `NV_XVE_LINK_SPEED_CONTROL` (`0x8b8c0`) with the bit-2 hold clear arms PEX
    /// mode; every trigger stays classified as PEX until a later clear-hold write
    /// restores the hold after at least one PEX trigger (the PEX helper clears the
    /// inherited hold before programming its trigger; the XP mirror path does not).
    struct LegacyPexMock {
        regs: [u32; 16],
        pex_generation: u32,
        mirror_generation: u32,
        pex_triggers: u32,
        xp_triggers: u32,
        armed: bool,
        pex_trigger_seen: bool,
        fail_hold_restore_after_trigger: bool,
        fail_hold_restore_once_after_trigger: bool,
        keep_pex_busy: bool,
        mangle_pex_command_readback: bool,
        triggers_with_hold: u32,
        triggers_without_hold: u32,
        lcs2_writes: u32,
        priv_xv_0_writes_while_pex_busy: u32,
    }

    impl LegacyPexMock {
        fn idx(offset: u32) -> Option<usize> {
            Some(match offset {
                NV_XVE_LINK_CONTROL_STATUS => 0,
                NV_XVE_LINK_CONTROL_STATUS_2 => 1,
                NV_XVE_DEVICE_CONTROL_STATUS => 2,
                NV_XVE_PRIV_XV_0 => 3,
                NV_XVE_PRIV_MISC_1 => 4,
                NV_XVE_PRIV_MISC_2 => 5,
                NV_XVE_PRIV_XV_708 => 6,
                NV_XP_DL_MGR_0 => 7,
                NV_XP_CYA_8B940 => 8,
                NV_XP_PL_LINK_CONFIG_0 => 9,
                NV_XP_PL_CYA_0 => 10,
                NV_XP_PL_CYA_1 => 11,
                NV_XP_CYA_8C300 => 12,
                NV_XP_CYA_8C384 => 13,
                NV_THERM_PCIE_GEN_CTRL => 14,
                NV_XVE_PRIV_XV_BLKCG2_PCIE => 15,
                _ => return None,
            })
        }

        fn new(pex_generation: u32, mirror_generation: u32) -> Self {
            let mut regs = [0u32; 16];
            regs[0] = (16 << 20) | (1 << 16); // LCS: Gen1 x16, training clear
            regs[1] = 1; // LCS2: target Gen1
            regs[7] = 0x0064_0003; // NV_XVE_LINK_SPEED_CONTROL / NV_XP_DL_MGR_0
            regs[9] = 0x0040_0000; // CFG0: Gen1 x16 idle
            regs[10] = 0x0000_0000; // CYA_0 straps: Gen3 capable
            regs[15] = (1 << 12) | 1; // BLKCG2: Gen2 + Gen3 capable
            Self {
                regs,
                pex_generation,
                mirror_generation,
                pex_triggers: 0,
                xp_triggers: 0,
                armed: false,
                pex_trigger_seen: false,
                fail_hold_restore_after_trigger: false,
                fail_hold_restore_once_after_trigger: false,
                keep_pex_busy: false,
                mangle_pex_command_readback: false,
                triggers_with_hold: 0,
                triggers_without_hold: 0,
                lcs2_writes: 0,
                priv_xv_0_writes_while_pex_busy: 0,
            }
        }

        fn speed(&self) -> PcieSpeed {
            PcieSpeed::from_raw(((self.regs[0] >> 16) & 0xf) as u8).unwrap()
        }

        fn set_speed(&mut self, generation: u32) {
            self.regs[0] = (self.regs[0] & !(0xf << 16)) | (generation << 16);
        }

        fn set_pex_busy(&mut self) {
            self.regs[9] |= 1; // command field busy on the shared CFG0/PEX register
        }
    }

    fn test_port() -> Option<UpstreamPortId> {
        Some(UpstreamPortId {
            bdf_key: 1,
            vid_did: 0x8086_1234,
            dsn: 0,
        })
    }

    impl RegisterIo for LegacyPexMock {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            Ok(Self::idx(offset).map_or(0, |i| self.regs[i]))
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            if offset == NV_XVE_LINK_CONTROL_STATUS_2 {
                self.lcs2_writes += 1;
            }
            if offset == NV_XVE_PRIV_XV_0 && (self.regs[9] & 0x1f) != 0 {
                self.priv_xv_0_writes_while_pex_busy += 1;
            }
            if offset == NV_XVE_LINK_SPEED_CONTROL && (value & 4) == 0 {
                if self.pex_trigger_seen {
                    if self.fail_hold_restore_after_trigger {
                        return Err(NvStatus(0x20));
                    }
                    if self.fail_hold_restore_once_after_trigger {
                        self.fail_hold_restore_once_after_trigger = false;
                        return Err(NvStatus(0x20));
                    }
                }
                if !self.armed {
                    self.armed = true;
                    self.pex_trigger_seen = false;
                } else if self.pex_trigger_seen {
                    self.armed = false;
                    self.pex_trigger_seen = false;
                }
                if let Some(i) = Self::idx(offset) {
                    self.regs[i] = value;
                }
                return Ok(());
            }
            let Some(i) = Self::idx(offset) else {
                return Ok(());
            };
            if offset == NV_XP_PL_LINK_CONFIG_0 && (value & 0x1) != 0 {
                if (self.regs[7] & 4) != 0 {
                    self.triggers_with_hold += 1;
                } else {
                    self.triggers_without_hold += 1;
                }
                let requested = 3 - ((value >> 18) & 0x3);
                if self.armed {
                    self.pex_trigger_seen = true;
                    self.pex_triggers += 1;
                    if self.keep_pex_busy {
                        self.regs[i] = value | 1;
                    } else {
                        let reached = if requested >= 3 {
                            self.pex_generation
                        } else {
                            requested
                        };
                        self.set_speed(reached);
                        self.regs[i] = value & !0x1f;
                    }
                } else {
                    self.xp_triggers += 1;
                    let reached = if self.mirror_generation == 0 {
                        (self.regs[0] >> 16) & 0xf
                    } else if requested >= 3 {
                        self.mirror_generation
                    } else {
                        requested
                    };
                    self.set_speed(reached);
                    self.regs[i] = value & !0x1f;
                }
            } else if offset == NV_XP_PL_LINK_CONFIG_0
                && self.armed
                && !self.pex_trigger_seen
                && self.mangle_pex_command_readback
                && value == 0
            {
                // Programmed PEX command never reads back equal, while the
                // command field stays idle (timeout before any trigger).
                self.regs[i] = 0x0004_0000;
            } else {
                self.regs[i] = value;
            }
            Ok(())
        }
    }

    fn run_legacy_override(
        pex_fallback: bool,
        pex_generation: u32,
        mirror_generation: u32,
    ) -> (
        LegacyPexMock,
        PendingLegacyPcieRestore,
        u32,
        Result<Option<(PcieSpeed, PcieSpeed, PcieSpeed)>, LegacyBifError>,
    ) {
        let mut io = LegacyPexMock::new(pex_generation, mirror_generation);
        let mut pending = PendingLegacyPcieRestore::default();
        let upstream_tls = core::cell::Cell::new(1u32);
        let res = apply_legacy_bif_pcie_gen_override_with_upstream_and_pending_pex(
            LegacyBifChip::Gp102ToGp104,
            3,
            3,
            test_port(),
            || upstream_tls.get() as i32,
            |v| {
                upstream_tls.set(v);
                0
            },
            Some(&mut pending),
            pex_fallback,
            &mut io,
            |_| {},
        );
        (io, pending, upstream_tls.get(), res)
    }

    #[test]
    fn legacy_pex_fallback_trains_the_link_when_the_mirror_stops_below_target() {
        let (io, pending, upstream_tls, res) = run_legacy_override(true, 3, 2);
        assert_eq!(
            res,
            Ok(Some((PcieSpeed::Gen1, PcieSpeed::Gen3, PcieSpeed::Gen3)))
        );
        assert_eq!(io.pex_triggers, 1);
        assert_eq!(io.speed(), PcieSpeed::Gen3);
        assert_eq!(io.regs[7] & 4, 0, "link-speed control hold restored");
        assert_eq!(upstream_tls, 3, "upstream bridge target stays raised");
        assert!(pending.is_empty(), "successful PEX leaves no pending state");
        assert!(!pending.pex_fallback && !pending.pex_hold_written);
    }

    #[test]
    fn legacy_mirror_shortfall_without_pex_is_rolled_back() {
        let (io, _pending, upstream_tls, res) = run_legacy_override(false, 3, 2);
        assert!(
            matches!(res, Err(LegacyBifError { status, .. }) if status == NvStatus(0xffff)),
            "a mirror shortfall without the PEX fallback remains an error: {res:?}"
        );
        assert_eq!(io.pex_triggers, 0);
        assert_eq!(io.speed(), PcieSpeed::Gen1);
        assert_eq!(upstream_tls, 1);
    }

    #[test]
    fn legacy_pex_shortfall_returns_the_observed_generation() {
        // Distinct generations prove the observation came from PEX, not the
        // mirror retrain: the mirror settles at Gen1 while every PEX retry
        // (all 11 attempts) stays classified as PEX and settles at Gen2.
        let (io, pending, upstream_tls, res) = run_legacy_override(true, 2, 1);
        assert_eq!(
            res,
            Ok(Some((PcieSpeed::Gen1, PcieSpeed::Gen3, PcieSpeed::Gen2))),
            "PEX completing below target keeps the achieved speed"
        );
        assert_eq!(io.pex_triggers, 11, "all PEX retries stay in PEX mode");
        assert_eq!(
            io.xp_triggers, 11,
            "the mirror retrain owns only its own attempts"
        );
        assert_eq!(io.speed(), PcieSpeed::Gen2);
        assert_eq!(io.regs[7] & 4, 0);
        assert_eq!(upstream_tls, 3);
        assert!(pending.is_empty());
    }

    #[test]
    fn legacy_pex_result_below_the_starting_speed_is_rolled_back() {
        // The link starts at Gen2, the mirror leaves it there and every PEX
        // retry toward Gen3 settles at Gen1.
        let mut io = LegacyPexMock::new(1, 2);
        io.set_speed(2);
        io.regs[1] = 2; // LCS2: target Gen2
        let mut pending = PendingLegacyPcieRestore::default();
        let upstream_tls = core::cell::Cell::new(2u32);
        let res = apply_legacy_bif_pcie_gen_override_with_upstream_and_pending_pex(
            LegacyBifChip::Gp102ToGp104,
            3,
            3,
            test_port(),
            || upstream_tls.get() as i32,
            |v| {
                upstream_tls.set(v);
                0
            },
            Some(&mut pending),
            true,
            &mut io,
            |_| {},
        );
        assert_eq!(
            res,
            Err(LegacyBifError {
                status: NvStatus(0xffff),
                cleanup_status: None,
            }),
            "a slower link than before is a failed attempt with a clean rollback"
        );
        assert_eq!(io.pex_triggers, 11, "PEX completed every retry at Gen1");
        assert_eq!(
            io.xp_triggers, 12,
            "11 forward mirror triggers plus the recovery retrain"
        );
        assert_eq!(io.speed(), PcieSpeed::Gen2, "starting speed restored");
        assert_eq!(io.regs[1] & 0xf, 2, "endpoint target restored");
        assert_eq!(
            io.regs[9] & 0x000c_0000,
            pascal_link_rate_bits(PcieSpeed::Gen2)
        );
        assert_eq!(io.regs[7] & 4, 0, "link-speed control hold restored");
        assert_eq!(upstream_tls.get(), 2);
        assert!(pending.is_empty(), "clean rollback leaves nothing pending");
    }

    #[test]
    fn legacy_pex_hold_restore_failure_retains_pending_and_is_cleanup_fatal() {
        let mut io = LegacyPexMock::new(3, 2);
        io.fail_hold_restore_after_trigger = true;
        let mut pending = PendingLegacyPcieRestore::default();
        let upstream_tls = core::cell::Cell::new(1u32);
        let res = apply_legacy_bif_pcie_gen_override_with_upstream_and_pending_pex(
            LegacyBifChip::Gp102ToGp104,
            3,
            3,
            test_port(),
            || upstream_tls.get() as i32,
            |v| {
                upstream_tls.set(v);
                0
            },
            Some(&mut pending),
            true,
            &mut io,
            |_| {},
        );
        assert!(
            matches!(
                res,
                Err(LegacyBifError {
                    cleanup_status: Some(_),
                    ..
                })
            ),
            "a retained PEX hold restore failure must be cleanup-fatal: {res:?}"
        );
        assert!(
            io.pex_triggers >= 1,
            "the PEX trigger ran before the restore failure was injected"
        );
        assert!(pending.pex_fallback);
        assert!(pending.pex_hold_written);
        assert!(!pending.is_empty());
    }

    #[test]
    fn pending_pex_cleanup_confirms_idle_before_any_restore_write() {
        let mut pending = PendingLegacyPcieRestore {
            xve_lcs2: Some(3),
            pex_fallback: true,
            pex_hold_written: true,
            ..Default::default()
        };
        let mut io = LegacyPexMock::new(3, 2);
        io.set_pex_busy();

        let idle_err = pending.try_restore_with_upstream(&mut io, None, |_| 0, |_| {});
        assert_eq!(idle_err, Err(PEX_LINK_TRAIN_TIMEOUT));
        assert_eq!(io.lcs2_writes, 0, "busy PEX blocks target writes");
        assert_eq!(pending.xve_lcs2, Some(3));
        assert!(pending.pex_hold_written);
        assert!(pending.pex_fallback);

        io.regs[9] = 0; // PEX command idle
        io.regs[7] |= 4; // hold bit pending in the control word
        let retried = pending.try_restore_with_upstream(&mut io, None, |_| 0, |_| {});
        assert_eq!(retried, Ok(()));
        assert_eq!(io.lcs2_writes, 1);
        assert_eq!(io.regs[7] & 4, 0, "hold cleared after idle confirmation");
        assert!(pending.is_empty());
        assert!(!pending.pex_fallback);
        assert!(!pending.pex_hold_written);
    }

    #[test]
    fn pending_pex_recovery_uses_pex_after_a_clean_mirror_shortfall() {
        let mut pending = PendingLegacyPcieRestore {
            recovery_retrain_to: Some(PcieSpeed::Gen3),
            pex_fallback: true,
            ..Default::default()
        };
        let mut io = LegacyPexMock::new(3, 2); // mirror stops at Gen2, PEX reaches Gen3

        let res = pending.try_restore_with_upstream(&mut io, None, |_| 0, |_| {});
        assert_eq!(res, Ok(()));
        assert_eq!(io.speed(), PcieSpeed::Gen3);
        assert_eq!(io.xp_triggers, 1, "recovery ran one mirror retrain");
        assert!(io.pex_triggers >= 1, "clean shortfall retried through PEX");
        assert!(pending.is_empty());
        assert!(pending.recovery_retrain_to.is_none());
        assert!(!pending.pex_fallback);
    }

    #[test]
    fn pending_pex_recovery_uses_pex_after_ineffective_downward_mirror() {
        // A Gen1-to-Gen3 attempt timed out with PEX busy and a later PEX
        // completion left the link at Gen3. The mirror recovery attempt toward
        // the Gen1 baseline leaves the link unchanged; PEX must still restore
        // the retained baseline once idle.
        let mut pending = PendingLegacyPcieRestore {
            recovery_retrain_to: Some(PcieSpeed::Gen1),
            pex_fallback: true,
            ..Default::default()
        };
        let mut io = LegacyPexMock::new(1, 0); // PEX reaches Gen1; mirror inert at current speed
        io.regs[0] = (16 << 20) | (3 << 16); // late completion left Gen3 above the Gen1 baseline

        let res = pending.try_restore_with_upstream(&mut io, None, |_| 0, |_| {});
        assert_eq!(res, Ok(()));
        assert_eq!(io.speed(), PcieSpeed::Gen1);
        assert_eq!(
            io.xp_triggers, 1,
            "mirror recovery ran once and left the link unchanged"
        );
        assert_eq!(
            io.pex_triggers, 1,
            "ineffective downward mirror retried through PEX"
        );
        assert!(pending.is_empty());
        assert!(pending.recovery_retrain_to.is_none());
        assert!(!pending.pex_fallback);
    }

    #[test]
    fn pending_recovery_does_not_retry_pex_on_overshoot() {
        let mut pending = PendingLegacyPcieRestore {
            recovery_retrain_to: Some(PcieSpeed::Gen3),
            pex_fallback: true,
            ..Default::default()
        };
        let mut io = LegacyPexMock::new(1, 4); // mirror moves Gen1 -> Gen4, past the Gen3 baseline

        let res = pending.try_restore_with_upstream(&mut io, None, |_| 0, |_| {});
        assert_eq!(res, Err(NvStatus(0x65)));
        assert_eq!(
            io.pex_triggers, 0,
            "genuine overshoot must not start PEX retraining"
        );
        assert_eq!(io.speed(), PcieSpeed::Gen4);
        assert_eq!(pending.recovery_retrain_to, Some(PcieSpeed::Gen3));
        assert!(pending.pex_fallback);
    }

    #[test]
    fn pending_pex_flags_merge_and_keep_the_slot_non_empty() {
        let mut older = PendingLegacyPcieRestore::default();
        let newer = PendingLegacyPcieRestore {
            pex_fallback: true,
            pex_hold_written: true,
            ..Default::default()
        };
        assert!(!newer.all_but_pex_clear());
        older.merge_from(&newer);
        assert!(older.pex_fallback);
        assert!(older.pex_hold_written);
        assert!(!older.is_empty());
        let upstream_only = older.upstream_only();
        assert!(!upstream_only.pex_fallback);
        assert!(!upstream_only.pex_hold_written);
        assert!(upstream_only.is_empty());
    }

    #[test]
    fn hold_only_follows_the_recovery_baseline_it_qualifies() {
        let hold_only = PendingLegacyPcieRestore {
            recovery_retrain_to: Some(PcieSpeed::Gen1),
            hold_only: true,
            ..Default::default()
        };
        let mut empty = PendingLegacyPcieRestore::default();
        empty.merge_from(&hold_only);
        assert!(empty.hold_only);
        assert!(!empty.upstream_only().hold_only);

        // An earlier baseline that owes an endpoint target stays strict.
        let mut strict = PendingLegacyPcieRestore {
            recovery_retrain_to: Some(PcieSpeed::Gen2),
            ..Default::default()
        };
        strict.merge_from(&hold_only);
        assert_eq!(strict.recovery_retrain_to, Some(PcieSpeed::Gen2));
        assert!(!strict.hold_only);
    }

    #[test]
    fn hold_only_recovery_completes_at_the_settled_speed() {
        // Both the mirror and PEX settle at Gen2, below the Gen3 baseline.
        for hold_only in [true, false] {
            let mut pending = PendingLegacyPcieRestore {
                recovery_retrain_to: Some(PcieSpeed::Gen3),
                pex_fallback: true,
                pex_hold_written: true,
                hold_only,
                ..Default::default()
            };
            let mut io = LegacyPexMock::new(2, 2);
            io.regs[7] |= 4; // hold bit pending in the control word

            let res = pending.try_restore_with_upstream(&mut io, None, |_| 0, |_| {});
            assert_eq!(
                io.xp_triggers + io.pex_triggers,
                12,
                "one mirror attempt and 11 PEX retries try the baseline first"
            );
            assert_eq!(io.speed(), PcieSpeed::Gen2);
            assert_eq!(io.regs[7] & 4, 0, "hold cleared");
            if hold_only {
                assert_eq!(res, Ok(()));
                assert_eq!(pending, PendingLegacyPcieRestore::default());
                assert_eq!(
                    io.regs[9] & 0x000c_0000,
                    pascal_link_rate_bits(PcieSpeed::Gen2),
                    "CFG0 rate follows the accepted speed"
                );
            } else {
                assert_eq!(res, Err(NvStatus(0x65)));
                assert_eq!(pending.recovery_retrain_to, Some(PcieSpeed::Gen3));
            }
        }
    }

    /// Reports the shared CFG0/PEX command field busy after the first mirror trigger.
    struct StuckMirrorMock {
        inner: LegacyPexMock,
        stuck: bool,
    }

    impl RegisterIo for StuckMirrorMock {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            let value = self.inner.read32(offset)?;
            if offset == NV_XP_PL_LINK_CONFIG_0 && self.stuck && self.inner.xp_triggers > 0 {
                return Ok(value | 1);
            }
            Ok(value)
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.inner.write32(offset, value)
        }
    }

    #[test]
    fn mirror_failure_without_endpoint_write_completes_on_a_disabled_retry() {
        let mut io = StuckMirrorMock {
            inner: LegacyPexMock::new(3, 2),
            stuck: true,
        };
        io.inner.regs[1] = 3; // LCS2 already at the Gen3 target: no endpoint write
        let mut pending = PendingLegacyPcieRestore::default();
        let run = |req_gen, io: &mut StuckMirrorMock, pending: &mut PendingLegacyPcieRestore| {
            apply_legacy_bif_pcie_gen_override_with_upstream_and_pending_pex(
                LegacyBifChip::Gp102ToGp104,
                req_gen,
                3,
                test_port(),
                || 1,
                |_| 0,
                Some(pending),
                true,
                io,
                |_| {},
            )
        };
        let res = run(3, &mut io, &mut pending);
        assert!(
            matches!(
                res,
                Err(LegacyBifError {
                    cleanup_status: Some(_),
                    ..
                })
            ),
            "an unfinished recovery is cleanup-fatal: {res:?}"
        );
        assert_eq!(io.inner.pex_triggers, 0, "PEX was never attempted");
        assert_eq!(io.inner.lcs2_writes, 0, "no endpoint target was written");
        assert_eq!(pending.recovery_retrain_to, Some(PcieSpeed::Gen1));
        assert!(pending.pex_fallback, "the retry keeps the PEX fallback");
        assert!(pending.hold_only);

        // The mirror no longer moves the link; the disabled retry needs PEX.
        io.stuck = false;
        io.inner.mirror_generation = 0;
        io.inner.armed = false;
        assert_eq!(run(1, &mut io, &mut pending), Ok(None));
        assert_eq!(io.inner.pex_triggers, 1);
        assert_eq!(io.inner.speed(), PcieSpeed::Gen1);
        assert_eq!(pending, PendingLegacyPcieRestore::default());
    }

    #[test]
    fn hold_only_is_recorded_and_completes_without_the_pex_fallback() {
        let mut io = StuckMirrorMock {
            inner: LegacyPexMock::new(3, 2),
            stuck: true,
        };
        io.inner.regs[1] = 3; // LCS2 already at the Gen3 target: no endpoint write
        let mut pending = PendingLegacyPcieRestore::default();
        let run = |req_gen, io: &mut StuckMirrorMock, pending: &mut PendingLegacyPcieRestore| {
            apply_legacy_bif_pcie_gen_override_with_upstream_and_pending(
                LegacyBifChip::Gp102ToGp104,
                req_gen,
                3,
                test_port(),
                || 1,
                |_| 0,
                Some(pending),
                io,
                |_| {},
            )
        };
        let res = run(3, &mut io, &mut pending);
        assert!(
            matches!(
                res,
                Err(LegacyBifError {
                    cleanup_status: Some(_),
                    ..
                })
            ),
            "an unfinished recovery is cleanup-fatal: {res:?}"
        );
        assert_eq!(io.inner.lcs2_writes, 0, "no endpoint target was written");
        assert_eq!(pending.recovery_retrain_to, Some(PcieSpeed::Gen1));
        assert!(!pending.pex_fallback);
        assert!(pending.hold_only);

        // The mirror no longer moves the link, so the disabled retry cannot
        // reach the Gen1 baseline and completes at the settled Gen2.
        io.stuck = false;
        io.inner.mirror_generation = 0;
        io.inner.armed = false;
        let forward_triggers = io.inner.xp_triggers;
        assert_eq!(run(1, &mut io, &mut pending), Ok(None));
        assert_eq!(
            io.inner.xp_triggers,
            forward_triggers + 1,
            "the retry still tried the baseline once"
        );
        assert_eq!(io.inner.pex_triggers, 0);
        assert_eq!(io.inner.speed(), PcieSpeed::Gen2);
        assert_eq!(pending, PendingLegacyPcieRestore::default());
    }

    #[test]
    fn pex_busy_failure_defers_all_target_restores_to_pending() {
        let mut io = LegacyPexMock::new(3, 2);
        io.keep_pex_busy = true;
        let mut pending = PendingLegacyPcieRestore::default();
        let upstream_tls = core::cell::Cell::new(1u32);
        let set_calls = core::cell::Cell::new(0u32);
        let res = apply_legacy_bif_pcie_gen_override_with_upstream_and_pending_pex(
            LegacyBifChip::Gp102ToGp104,
            3,
            3,
            test_port(),
            || upstream_tls.get() as i32,
            |v| {
                upstream_tls.set(v);
                set_calls.set(set_calls.get() + 1);
                0
            },
            Some(&mut pending),
            true,
            &mut io,
            |_| {},
        );
        assert!(
            matches!(
                res,
                Err(LegacyBifError {
                    status: NvStatus(0x65),
                    cleanup_status: Some(_)
                })
            ),
            "busy PEX completion is cleanup-fatal: {res:?}"
        );
        // Only the initial bridge raise wrote the upstream target; the rollback
        // layers must not restore it while PEX is still busy.
        assert_eq!(set_calls.get(), 1, "upstream TLS restored while PEX busy");
        assert_eq!(io.lcs2_writes, 1, "endpoint target restored while PEX busy");
        assert_eq!(io.xp_triggers, 11, "recovery XP retrain ran while PEX busy");
        assert_eq!(
            io.priv_xv_0_writes_while_pex_busy, 0,
            "temporary XP controls restored while PEX busy"
        );
        assert!(io.regs[9] & 0x1f != 0, "mock PEX command is still busy");
        assert!(pending.pex_fallback, "PEX obligation retained");
        assert!(pending.pex_hold_written);
        assert_eq!(io.regs[7] & 4, 4);
        assert_eq!(pending.recovery_retrain_to, Some(PcieSpeed::Gen1));
        assert!(pending.upstream_tls.is_some(), "upstream target retained");
        assert!(pending.xve_lcs2.is_some(), "endpoint target retained");
        assert!(
            pending.xp_dl_mgr_0.is_some() && pending.xve_priv_xv_0.is_some(),
            "temporary XP control obligations retained while PEX busy"
        );
        assert_eq!(
            pending.prereq_cfg0_rate, None,
            "recovery_retrain_to owns CFG0 rate restoration; no stale rate recorded"
        );
        assert!(!pending.is_empty());

        // First open recovers the baseline and normalizes CFG0 to the recovered
        // Gen1 rate; deferred prerequisite recording must not replay the stale
        // Gen3 rate bits afterwards.
        io.keep_pex_busy = false;
        io.regs[9] = 0x0040_0000; // CFG0 idle, width x16, rate bits Gen3
        let restored = pending.try_restore_with_upstream(&mut io, test_port(), |_| 0, |_| {});
        assert_eq!(restored, Ok(()));
        assert_eq!(io.speed(), PcieSpeed::Gen1);
        assert_eq!(
            io.regs[9] & 0x000c_0000,
            pascal_link_rate_bits(PcieSpeed::Gen1),
            "CFG0 rate follows the recovered Gen1 baseline"
        );
        assert!(pending.is_empty());
    }

    #[test]
    fn pending_pex_recovery_defers_temp_controls_while_pex_busy() {
        let mut pending = PendingLegacyPcieRestore {
            recovery_retrain_to: Some(PcieSpeed::Gen3),
            pex_fallback: true,
            ..Default::default()
        };
        let mut io = LegacyPexMock::new(3, 2);
        io.keep_pex_busy = true;

        let res = pending.try_restore_with_upstream(&mut io, None, |_| 0, |_| {});
        assert_eq!(res, Err(NvStatus(0x65)));
        assert!(io.pex_triggers >= 1, "clean shortfall retried through PEX");
        assert_eq!(
            io.priv_xv_0_writes_while_pex_busy, 0,
            "temporary XP controls restored while PEX busy"
        );
        assert_eq!(pending.recovery_retrain_to, Some(PcieSpeed::Gen3));
        assert!(pending.pex_fallback);
        assert!(pending.xp_dl_mgr_0.is_some());
        assert!(pending.xve_priv_xv_0.is_some());
    }

    /// Saved-word restoration mock: the first two control-word writes (the
    /// tolerant hold-clear retries) fail with `0x20`; the third write, the
    /// saved `xp_dl_mgr_0` word with bit 2 clear, succeeds.
    struct SavedWordRestoreMock {
        control_writes: u32,
        last_control: u32,
    }

    impl RegisterIo for SavedWordRestoreMock {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            Ok(match offset {
                NV_XVE_LINK_SPEED_CONTROL => 0x7,
                NV_XVE_PEX_LINK_CONTROL => 0,
                _ => 0,
            })
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            if offset == NV_XVE_LINK_SPEED_CONTROL || offset == NV_XP_DL_MGR_0 {
                self.control_writes += 1;
                if self.control_writes <= 2 {
                    return Err(NvStatus(0x20));
                }
                self.last_control = value;
            }
            Ok(())
        }
    }

    #[test]
    fn saved_word_restore_clears_pex_hold_obligation_when_bit_two_is_clear() {
        let mut io = SavedWordRestoreMock {
            control_writes: 0,
            last_control: 0,
        };
        let mut pending = PendingLegacyPcieRestore {
            xp_dl_mgr_0: Some(3),
            pex_fallback: true,
            pex_hold_written: false,
            ..Default::default()
        };
        let res = pending.try_restore_with_upstream(&mut io, None, |_| 0, |_| {});
        assert_eq!(res, Ok(()));
        assert_eq!(io.control_writes, 3);
        assert_eq!(io.last_control, 3);
        assert!(!pending.pex_hold_written);
        assert!(pending.is_empty());
    }

    #[test]
    fn temp_control_cleanup_clearing_hold_removes_pex_hold_obligation() {
        let mut io = LegacyPexMock::new(3, 2);
        io.fail_hold_restore_once_after_trigger = true;
        let mut pending = PendingLegacyPcieRestore::default();
        let upstream_tls = core::cell::Cell::new(1u32);
        let res = apply_legacy_bif_pcie_gen_override_with_upstream_and_pending_pex(
            LegacyBifChip::Gp102ToGp104,
            3,
            3,
            test_port(),
            || upstream_tls.get() as i32,
            |v| {
                upstream_tls.set(v);
                0
            },
            Some(&mut pending),
            true,
            &mut io,
            |_| {},
        );
        assert!(
            matches!(
                res,
                Err(LegacyBifError {
                    status: NvStatus(0x20),
                    cleanup_status: None
                })
            ),
            "a clean rollback after temp-control hold restore is note-only: {res:?}"
        );
        assert!(io.pex_triggers >= 1);
        assert_eq!(io.regs[7] & 4, 0, "temp-control cleanup cleared the hold");
        assert!(
            !pending.pex_hold_written,
            "hold obligation dropped after cleanup cleared the register"
        );
        assert!(pending.is_empty(), "clean rollback leaves nothing pending");
    }

    #[test]
    fn automatic_legacy_pex_trains_through_pex_when_mirror_stops_below_target() {
        let mut io = LegacyPexMock::new(3, 2);
        let mut pending = PendingLegacyPcieRestore::default();
        let upstream_tls = core::cell::Cell::new(1u32);
        let res = apply_legacy_bif_link_speed_with_upstream_and_pending_pex(
            LegacyBifChip::Gp102ToGp104,
            3,
            test_port(),
            || upstream_tls.get() as i32,
            |v| {
                upstream_tls.set(v);
                0
            },
            Some(&mut pending),
            true,
            &mut io,
            |_| {},
        );
        assert_eq!(
            res,
            Ok(Some((PcieSpeed::Gen1, PcieSpeed::Gen3, PcieSpeed::Gen3)))
        );
        assert_eq!(io.pex_triggers, 1, "automatic path used the PEX fallback");
        assert_eq!(io.speed(), PcieSpeed::Gen3);
        assert!(pending.is_empty());
    }

    #[test]
    fn inline_recovery_retrain_keeps_xp_hold_active_after_pex_error() {
        let mut io = LegacyPexMock::new(3, 2);
        io.mangle_pex_command_readback = true;
        let mut pending = PendingLegacyPcieRestore::default();
        let upstream_tls = core::cell::Cell::new(1u32);
        let res = apply_legacy_bif_pcie_gen_override_with_upstream_and_pending_pex(
            LegacyBifChip::Gp102ToGp104,
            3,
            3,
            test_port(),
            || upstream_tls.get() as i32,
            |v| {
                upstream_tls.set(v);
                0
            },
            Some(&mut pending),
            true,
            &mut io,
            |_| {},
        );
        assert_eq!(
            res,
            Err(LegacyBifError {
                status: NvStatus(0x65),
                cleanup_status: None,
            }),
            "PEX command-readback timeout rolled back cleanly: {res:?}"
        );
        assert_eq!(
            io.triggers_with_hold, 12,
            "11 forward mirror triggers plus the recovery retrain ran with the XP hold active"
        );
        assert_eq!(
            io.triggers_without_hold, 0,
            "inline recovery retrain ran with the XP hold bit clear"
        );
        assert_eq!(
            io.xp_triggers, 11,
            "the forward mirror retrain owns the first 11 triggers"
        );
        assert_eq!(
            io.pex_triggers, 1,
            "the recovery retrain is the only post-PEX trigger"
        );
        assert_eq!(
            io.speed(),
            PcieSpeed::Gen1,
            "inline recovery retrained the link back to the Gen1 baseline"
        );
        assert!(pending.is_empty(), "clean rollback leaves nothing pending");
    }
}
