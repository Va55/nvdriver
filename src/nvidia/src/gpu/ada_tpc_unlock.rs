//! Ada Lovelace (`AD102`–`AD107`) read-only `RECONF`-cut TPC diagnostic probe and
//! opt-in, PLM-guarded `GPC_OVR` 3-phase GSP-RM boot handoff.
//!
//! On Ada Lovelace GPUs, each GPC's effective TPC floorsweep mask is:
//!
//! `STATUS_OPT_TPC_GPC = OPT_TPC_GPC_DISABLE | (OPT_TPC_GPC_RECONFIG & ~GPC_OVR) | CTRL_OPT_TPC_GPC`
//!
//! where `GPC_OVR` (`0x0082_0a40 + 4 * g`) is gated by `RECONFIG_PLM` (`0x0082_00d8`).
//!
//! Clean-room boundary (identical to [`crate::gpu::ada_tensor_unlock`]):
//! 1. This module never ships or executes HS-Falcon / UEFI firmware exploits. It cannot
//!    open a locked `RECONFIG_PLM` on its own.
//! 2. [`probe_ada_tpc_reconfig`] is strictly read-only (zero MMIO writes) and safe on
//!    every Ada card, reporting active TPCs, non-defective `RECONF`-cut candidates,
//!    protected `DEF`/`CP` defects, and whether `RECONFIG_PLM` allows Level-0 writes.
//! 3. When explicitly opted in (`unlock_ada_tpc=1`, default `0`) and `RECONFIG_PLM`
//!    already grants CPU Level-0 writes (`PLM_WRITE_LEVEL0_ENABLE`, bit 4),
//!    [`AdaTpcOvrHandoff`] drives the 3-phase `GPC_OVR` sequence across GSP-RM boot:
//!    - **Phase 1 (pre-booter arm):** write `GPC_OVR = orig_ovr | candidate_mask` on
//!      eligible active GPCs (strictly excluding `DEFECTIVE`, `DISABLE_CP`,
//!      `OPT_DISABLE`, `CTRL`, whole-disabled GPCs, and out-of-width/unreadable slots)
//!      and verify readback so `OBJGRMGR`/`OBJGR` probes the expanded topology.
//!    - **Phase 2 (`AHESASC` window):** wait for the real GSP-RM `T_gsp` anchor on
//!      `WPR_ALLOW_READ`/`WPR_ALLOW_WRITE` (`0x001f_a814`/`0x001f_a818`, rejecting
//!      Ada's early `0x0800_0e00` booter transient), then after `drop_delay_ms`
//!      temporarily drop `GPC_OVR` back to `orig_ovr` so signed SEC2 `AHESASC` sees
//!      stock fuses instead of returning `SEC2_MBOX0 = 0x9F`.
//!    - **Phase 3 (post-WPR1-lock restore):** once `WPR_ALLOW_WRITE` asserts lock bit
//!      `0x80` (+ `restore_delay_ms`), restore `GPC_OVR` and verify readback before
//!      `OBJGR` loads `FECS`/`GPCCS`.
//!    - Any mismatch, bus fault, or timeout rolls `GPC_OVR` back to `orig_ovr`, and
//!      clean GSP unload restores `orig_ovr` after both GSP and SEC2 falcons halt.

use crate::gpu::ada_tensor_unlock::{PLM_WRITE_LEVEL0_ENABLE, PMC_BOOT_42};
use crate::gpu::registers::RegisterIo;

/// Maximum number of physical GPC slots on Ada (`AD102` has 12 GPCs).
pub const ADA_MAX_GPCS: usize = 12;

/// Ada Lovelace `NV_PMC_BOOT_42` die identifiers (`(boot42 >> 20) & 0xfff`).
pub const DIE_AD102: u16 = 0x192;
pub const DIE_AD103: u16 = 0x193;
pub const DIE_AD104: u16 = 0x194;
pub const DIE_AD106: u16 = 0x196;
pub const DIE_AD107: u16 = 0x197;

/// Privilege Level Mask gating CPU Level-0 writes to Ada `GPC_OVR` (`0x0082_0a40 + 4*g`).
pub const ADA_RECONFIG_PLM: u32 = 0x0082_00d8;

/// Effective whole-GPC disable mask (bit `g` = 1 means GPC `g` is fused off).
pub const ADA_STATUS_OPT_GPC: u32 = 0x0082_0c1c;

/// Per-GPC effective TPC disable mask (`STATUS_OPT_TPC_GPC(g) = 0x0082_0c38 + 4*g`).
pub const ADA_STATUS_OPT_TPC_GPC_BASE: u32 = 0x0082_0c38;

/// Per-GPC software TPC disable override (`CTRL_OPT_TPC_GPC(g) = 0x0082_0838 + 4*g`).
pub const ADA_CTRL_OPT_TPC_GPC_BASE: u32 = 0x0082_0838;

/// Per-GPC `RECONF`-cancel override bank (`GPC_OVR(g) = 0x0082_0a40 + 4*g`).
pub const ADA_GPC_OVR_BASE: u32 = 0x0082_0a40;

/// Per-GPC `OPT_TPC_GPCn_DISABLE` BAR0 offsets on Ada (GPC10/11 relocated to `0x820ba0/a4`).
pub const ADA_OPT_TPC_DISABLE: [u32; ADA_MAX_GPCS] = [
    0x0082_0760,
    0x0082_0764,
    0x0082_0768,
    0x0082_076c,
    0x0082_0770,
    0x0082_0774,
    0x0082_0778,
    0x0082_077c,
    0x0082_0780,
    0x0082_0784,
    0x0082_0ba0,
    0x0082_0ba4,
];

/// Per-GPC `OPT_TPC_GPCn_RECONFIG` BAR0 offsets on Ada (GPC6..11 relocated).
pub const ADA_OPT_TPC_RECONFIG: [u32; ADA_MAX_GPCS] = [
    0x0082_0788,
    0x0082_078c,
    0x0082_0790,
    0x0082_0794,
    0x0082_0798,
    0x0082_079c,
    0x0082_0b94,
    0x0082_1218,
    0x0082_121c,
    0x0082_1238,
    0x0082_123c,
    0x0082_125c,
];

/// Per-GPC `OPT_TPC_GPCn_DEFECTIVE` BAR0 offsets on Ada (GPC6..11 relocated).
pub const ADA_OPT_TPC_DEFECTIVE: [u32; ADA_MAX_GPCS] = [
    0x0082_05c8,
    0x0082_0508,
    0x0082_050c,
    0x0082_0514,
    0x0082_0564,
    0x0082_05ac,
    0x0082_0b84,
    0x0082_10a0,
    0x0082_10a4,
    0x0082_10a8,
    0x0082_10ac,
    0x0082_10b0,
];

/// Per-GPC `OPT_TPC_GPCn_DISABLE_CP` BAR0 offsets on Ada (GPC6..11 relocated).
pub const ADA_OPT_TPC_DISABLE_CP: [u32; ADA_MAX_GPCS] = [
    0x0082_0230,
    0x0082_0504,
    0x0082_05f4,
    0x0082_05a0,
    0x0082_04c4,
    0x0082_04cc,
    0x0082_0b8c,
    0x0082_1260,
    0x0082_1264,
    0x0082_1268,
    0x0082_126c,
    0x0082_1270,
];

/// WPR1 allow-read / allow-write registers polled to synchronize around SEC2 `AHESASC`.
pub const WPR_ALLOW_READ: u32 = 0x001f_a814;
pub const WPR_ALLOW_WRITE: u32 = 0x001f_a818;

/// GSP-RM `T_gsp` anchor values on `WPR_ALLOW_READ`/`WPR_ALLOW_WRITE`.
pub const WPR_TGSP_MARKER: u32 = 0x0800_0800;
pub const WPR_TGSP_ALT_READ: u32 = 0x0800_0f00;
/// Early booter-load transient on `WPR_ALLOW_READ` (~105 ms before real `T_gsp`); rejected.
pub const WPR_EARLY_TRANSIENT_READ: u32 = 0x0800_0e00;
/// Lock bit asserted on `WPR_ALLOW_WRITE` once SEC2 `AHESASC` locks WPR1.
pub const WPR_LOCK_BIT: u32 = 0x0000_0080;

/// Default delay (ms) after `T_gsp` before dropping `GPC_OVR` to stock for `AHESASC`.
pub const DEFAULT_DROP_DELAY_MS: u32 = 335;
/// Minimum/maximum allowed `ada_tpc_drop_ms` tuning bounds.
pub const MIN_DROP_DELAY_MS: u32 = 50;
pub const MAX_DROP_DELAY_MS: u32 = 1000;
/// Default delay (ms) after WPR1 lock bit `0x80` before restoring `GPC_OVR`.
pub const DEFAULT_RESTORE_DELAY_MS: u16 = 1;

/// Bounded wait budgets for the `T_gsp` anchor (5 s) and WPR1 lock (2 s).
pub const TGSP_TIMEOUT_NS: u64 = 5_000_000_000;
pub const LOCK_TIMEOUT_NS: u64 = 2_000_000_000;

/// Structured dmesg status tags passed to `nv_rs_ada_tpc_unlock_log`.
pub mod log_status {
    pub const PROBE_ONLY: u8 = 0;
    pub const ARMED: u8 = 1;
    pub const RESTORED: u8 = 2;
    pub const ALREADY_UNLOCKED: u8 = 3;
    pub const NO_CANDIDATES: u8 = 4;
    pub const PLM_LOCKED: u8 = 5;
    pub const UNSUPPORTED_ARCH: u8 = 6;
    pub const BUS_ERROR: u8 = 7;
    pub const VERIFY_FAILED: u8 = 8;
    pub const ROLLED_BACK: u8 = 9;
    pub const UNLOAD_RESTORED: u8 = 10;
}

/// Physical GPC/TPC geometry of a supported Ada Lovelace die.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdaDieLayout {
    pub die_id: u16,
    pub gpc_count: u8,
    pub tpc_widths: [u8; ADA_MAX_GPCS],
}

impl AdaDieLayout {
    /// Looks up the verified Ada die geometry for `die_id` (`(NV_PMC_BOOT_42 >> 20) & 0xfff`).
    #[inline]
    pub const fn for_die_id(die_id: u16) -> Option<Self> {
        match die_id {
            DIE_AD102 => Some(Self {
                die_id,
                gpc_count: 12,
                tpc_widths: [6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6],
            }),
            DIE_AD103 => Some(Self {
                die_id,
                gpc_count: 7,
                // AD103 is physically asymmetric: GPC3 has 4 TPCs, the other six have 6 (40 TPC / 80 SM).
                tpc_widths: [6, 6, 6, 4, 6, 6, 6, 0, 0, 0, 0, 0],
            }),
            DIE_AD104 => Some(Self {
                die_id,
                gpc_count: 5,
                tpc_widths: [6, 6, 6, 6, 6, 0, 0, 0, 0, 0, 0, 0],
            }),
            DIE_AD106 => Some(Self {
                die_id,
                gpc_count: 3,
                tpc_widths: [6, 6, 6, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            }),
            DIE_AD107 => Some(Self {
                die_id,
                gpc_count: 3,
                tpc_widths: [4, 4, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            }),
            _ => None,
        }
    }

    #[inline]
    pub const fn physical_tpcs(&self) -> u16 {
        let mut total = 0u16;
        let mut i = 0usize;
        while i < self.gpc_count as usize {
            total += self.tpc_widths[i] as u16;
            i += 1;
        }
        total
    }
}

/// Clamps the user-supplied `ada_tpc_drop_ms` parameter into the valid range.
#[inline]
pub const fn clamp_drop_delay_ms(raw: u32) -> u16 {
    if raw == 0 {
        DEFAULT_DROP_DELAY_MS as u16
    } else if raw < MIN_DROP_DELAY_MS {
        MIN_DROP_DELAY_MS as u16
    } else if raw > MAX_DROP_DELAY_MS {
        MAX_DROP_DELAY_MS as u16
    } else {
        raw as u16
    }
}

#[inline]
const fn is_pri_fault(v: u32) -> bool {
    (v & 0xfff0_0000) == 0xbad0_0000
}

#[inline]
const fn is_bad_read(v: u32) -> bool {
    v == u32::MAX || is_pri_fault(v)
}

#[inline]
pub const fn status_opt_tpc_gpc_reg(gpc: usize) -> u32 {
    ADA_STATUS_OPT_TPC_GPC_BASE + (gpc as u32) * 4
}

#[inline]
pub const fn ctrl_opt_tpc_gpc_reg(gpc: usize) -> u32 {
    ADA_CTRL_OPT_TPC_GPC_BASE + (gpc as u32) * 4
}

#[inline]
pub const fn gpc_ovr_reg(gpc: usize) -> u32 {
    ADA_GPC_OVR_BASE + (gpc as u32) * 4
}

/// Returns `true` when `(WPR_ALLOW_READ, WPR_ALLOW_WRITE)` matches the real GSP-RM `T_gsp` anchor,
/// explicitly rejecting Ada's early booter-load transient (`READ == 0x0800_0e00`).
#[inline]
pub const fn is_tgsp_anchor(wpr_read: u32, wpr_write: u32) -> bool {
    wpr_write == WPR_TGSP_MARKER
        && (wpr_read == WPR_TGSP_MARKER || wpr_read == WPR_TGSP_ALT_READ)
        && wpr_read != WPR_EARLY_TRANSIENT_READ
}

/// Read-only diagnostic snapshot of Ada `AD10x` TPC floorsweeping and `RECONFIG` state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdaTpcProbe {
    pub valid: bool,
    pub plm_open: bool,
    pub gpc_count: u8,
    pub candidate_tpcs: u8,
    pub already_overridden_tpcs: u8,
    pub defective_tpcs: u8,
    pub die_id: u16,
    pub physical_tpcs: u16,
    pub active_tpcs: u16,
    pub target_gpc_mask: u16,
    pub plm: u32,
    pub status_opt_gpc: u32,
    pub orig_ovr: [u8; ADA_MAX_GPCS],
    pub candidate_mask: [u8; ADA_MAX_GPCS],
}

impl AdaTpcProbe {
    pub const fn empty() -> Self {
        Self {
            valid: false,
            plm_open: false,
            gpc_count: 0,
            candidate_tpcs: 0,
            already_overridden_tpcs: 0,
            defective_tpcs: 0,
            die_id: 0,
            physical_tpcs: 0,
            active_tpcs: 0,
            target_gpc_mask: 0,
            plm: 0,
            status_opt_gpc: 0,
            orig_ovr: [0; ADA_MAX_GPCS],
            candidate_mask: [0; ADA_MAX_GPCS],
        }
    }
}

/// Strictly read-only probe of Ada Lovelace (`AD102`–`AD107`) `RECONF`-cut TPC state.
///
/// Performs zero register writes and is safe to call on every boot. On non-Ada GPUs
/// or PRI/bus read failures, returns `AdaTpcProbe { valid: false, .. }`.
pub fn probe_ada_tpc_reconfig<R: RegisterIo>(regs: &mut R) -> AdaTpcProbe {
    let mut out = AdaTpcProbe::empty();
    let Ok(boot42) = regs.read32(PMC_BOOT_42) else {
        return out;
    };
    if is_bad_read(boot42) {
        return out;
    }
    let die_id = ((boot42 >> 20) & 0xfff) as u16;
    out.die_id = die_id;
    let Some(layout) = AdaDieLayout::for_die_id(die_id) else {
        return out;
    };

    let (Ok(plm), Ok(status_opt_gpc)) = (
        regs.read32(ADA_RECONFIG_PLM),
        regs.read32(ADA_STATUS_OPT_GPC),
    ) else {
        return out;
    };
    // `0xffff_ffff` is a valid Level-0-open PLM (PCI bus-gone was already caught by `boot42`).
    if is_pri_fault(plm) || is_bad_read(status_opt_gpc) {
        return out;
    }

    out.valid = true;
    out.plm = plm;
    out.plm_open = (plm & PLM_WRITE_LEVEL0_ENABLE) != 0;
    out.gpc_count = layout.gpc_count;
    out.status_opt_gpc = status_opt_gpc;
    out.physical_tpcs = layout.physical_tpcs();

    let mut g = 0usize;
    while g < layout.gpc_count as usize {
        // Whole-GPC disable dominates the row; never touch TPCs inside a disabled GPC.
        if ((status_opt_gpc >> g) & 1) != 0 {
            g += 1;
            continue;
        }
        let width = layout.tpc_widths[g];
        if width == 0 || width > 8 {
            g += 1;
            continue;
        }
        let phys_mask = (1u32 << width) - 1;

        let Ok(status) = regs.read32(status_opt_tpc_gpc_reg(g)) else {
            g += 1;
            continue;
        };
        if is_bad_read(status) {
            g += 1;
            continue;
        }
        out.active_tpcs += ((!status) & phys_mask).count_ones() as u16;

        // Read all protection and override planes before accepting any candidate bit.
        let (Ok(opt_dis), Ok(reconf), Ok(defective), Ok(disable_cp), Ok(ctrl), Ok(ovr)) = (
            regs.read32(ADA_OPT_TPC_DISABLE[g]),
            regs.read32(ADA_OPT_TPC_RECONFIG[g]),
            regs.read32(ADA_OPT_TPC_DEFECTIVE[g]),
            regs.read32(ADA_OPT_TPC_DISABLE_CP[g]),
            regs.read32(ctrl_opt_tpc_gpc_reg(g)),
            regs.read32(gpc_ovr_reg(g)),
        ) else {
            g += 1;
            continue;
        };
        if is_bad_read(opt_dis)
            || is_bad_read(reconf)
            || is_bad_read(defective)
            || is_bad_read(disable_cp)
            || is_bad_read(ctrl)
            || is_bad_read(ovr)
        {
            g += 1;
            continue;
        }

        let protected = (defective | disable_cp) & phys_mask;
        out.defective_tpcs += (status & protected).count_ones() as u8;

        // Conservatively reject any slot whose RECONF or OVR word carries garbage bits
        // above the die's physical TPC width.
        if (reconf & !phys_mask) != 0 || (ovr & !phys_mask) != 0 {
            g += 1;
            continue;
        }
        out.orig_ovr[g] = ovr as u8;

        let hard_off = (opt_dis | ctrl) & phys_mask;
        let already = (reconf & ovr) & !hard_off & !protected & phys_mask;
        out.already_overridden_tpcs += already.count_ones() as u8;

        // Only plain non-defective RECONF bits that are actually disabling a TPC right now
        // (status bit set, not OPT/CTRL disabled, not DEF/CP protected, not already in OVR).
        let candidates = (reconf & !ovr) & status & !hard_off & !protected & phys_mask;
        if candidates != 0 {
            out.candidate_mask[g] = candidates as u8;
            out.candidate_tpcs += candidates.count_ones() as u8;
            out.target_gpc_mask |= 1u16 << g;
        }

        g += 1;
    }

    out
}

/// Outcome of [`AdaTpcOvrHandoff::arm`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdaTpcArmResult {
    /// Phase 1 armed `GPC_OVR` and verified expanded `STATUS_OPT_TPC_GPC` readback.
    Armed {
        die_id: u16,
        plm: u32,
        active_tpcs: u16,
        candidate_tpcs: u8,
        target_gpc_mask: u16,
    },
    /// Card already has active `RECONF` overrides and no remaining candidates (zero writes).
    AlreadyUnlocked {
        die_id: u16,
        plm: u32,
        active_tpcs: u16,
        overridden_tpcs: u8,
    },
    /// Supported Ada die has zero non-defective `RECONF`-cut TPCs (zero writes).
    NoCandidates {
        die_id: u16,
        plm: u32,
        active_tpcs: u16,
    },
    /// `RECONFIG_PLM` (`0x8200d8`) denies CPU Level-0 writes (zero writes).
    PlmLocked {
        die_id: u16,
        plm: u32,
        active_tpcs: u16,
        candidate_tpcs: u8,
    },
    /// Non-Ada or unknown die (zero writes).
    UnsupportedArch { die_id: u16 },
    /// MMIO read failed or PRI bus fault while probing (zero writes).
    BusError,
    /// Phase 1 write or readback verification failed; all touched GPCs rolled back.
    VerifyFailed {
        die_id: u16,
        plm: u32,
        failed_gpc: u8,
    },
}

/// Reason a live 3-phase `GPC_OVR` handoff rolled back to stock `orig_ovr`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdaTpcRollbackReason {
    TgspTimeout = 1,
    MissedLockWindow = 2,
    DropVerifyFailed = 3,
    LockTimeout = 4,
    RestoreVerifyFailed = 5,
    BusError = 6,
    BootEndedEarly = 7,
}

/// Terminal event returned by [`AdaTpcOvrHandoff::step`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdaTpcHandoffEvent {
    /// All 3 phases succeeded (`STATUS_OPT_TPC_GPC` reflects the unlocked TPCs post-WPR1 lock).
    Restored {
        candidate_tpcs: u8,
        tgsp_to_drop_ms: u32,
        tgsp_to_lock_ms: u32,
        lock_to_restore_ms: u32,
    },
    /// Handoff aborted and rolled `GPC_OVR` back to stock `orig_ovr`.
    RolledBack {
        reason: AdaTpcRollbackReason,
        detail: u32,
    },
}

const PHASE_INACTIVE: u8 = 0;
const PHASE_ARMED_AWAIT_TGSP: u8 = 1;
const PHASE_AWAIT_DROP: u8 = 2;
const PHASE_AWAIT_WPR1_LOCK: u8 = 3;
const PHASE_AWAIT_RESTORE: u8 = 4;
const PHASE_RESTORED: u8 = 5;
const PHASE_ROLLED_BACK: u8 = 6;
const PHASE_RESTORE_PENDING: u8 = 7;

/// All-zero-valid 3-phase `GPC_OVR` state machine stored inside `Ga10xGsp`.
///
/// Zero-initialization (`alloc_zeroed`) produces `PHASE_INACTIVE` with zero targets,
/// matching `ga10x_gsp::alloc_state()`'s invariant.
#[derive(Clone, Copy, Debug)]
pub struct AdaTpcOvrHandoff {
    phase: u8,
    gpc_count: u8,
    candidate_tpcs: u8,
    _pad: u8,
    die_id: u16,
    target_gpc_mask: u16,
    drop_delay_ms: u16,
    restore_delay_ms: u16,
    plm: u32,
    active_tpcs_before: u16,
    _pad2: u16,
    orig_ovr: [u8; ADA_MAX_GPCS],
    armed_ovr: [u8; ADA_MAX_GPCS],
    candidate_mask: [u8; ADA_MAX_GPCS],
    arm_ns: u64,
    tgsp_ns: u64,
    drop_ns: u64,
    lock_ns: u64,
    restore_ns: u64,
}

impl AdaTpcOvrHandoff {
    pub const fn inactive() -> Self {
        Self {
            phase: PHASE_INACTIVE,
            gpc_count: 0,
            candidate_tpcs: 0,
            _pad: 0,
            die_id: 0,
            target_gpc_mask: 0,
            drop_delay_ms: 0,
            restore_delay_ms: 0,
            plm: 0,
            active_tpcs_before: 0,
            _pad2: 0,
            orig_ovr: [0; ADA_MAX_GPCS],
            armed_ovr: [0; ADA_MAX_GPCS],
            candidate_mask: [0; ADA_MAX_GPCS],
            arm_ns: 0,
            tgsp_ns: 0,
            drop_ns: 0,
            lock_ns: 0,
            restore_ns: 0,
        }
    }

    fn clear(&mut self) {
        self.phase = PHASE_INACTIVE;
        self.gpc_count = 0;
        self.candidate_tpcs = 0;
        self.die_id = 0;
        self.target_gpc_mask = 0;
        self.drop_delay_ms = 0;
        self.restore_delay_ms = 0;
        self.plm = 0;
        self.active_tpcs_before = 0;
        self.arm_ns = 0;
        self.tgsp_ns = 0;
        self.drop_ns = 0;
        self.lock_ns = 0;
        self.restore_ns = 0;
    }

    /// Returns `true` while Phases 2–3 are actively monitoring `WPR_ALLOW_READ`/`WPR_ALLOW_WRITE`.
    #[inline]
    pub const fn is_active(&self) -> bool {
        matches!(
            self.phase,
            PHASE_ARMED_AWAIT_TGSP | PHASE_AWAIT_DROP | PHASE_AWAIT_WPR1_LOCK | PHASE_AWAIT_RESTORE
        )
    }

    /// Returns `true` if any `GPC_OVR` target is armed or awaiting verified stock restoration
    /// after GSP and SEC2 falcons halt on unload.
    #[inline]
    pub const fn needs_restore_on_unload(&self) -> bool {
        self.target_gpc_mask != 0 && !matches!(self.phase, PHASE_INACTIVE | PHASE_ROLLED_BACK)
    }

    #[inline]
    pub const fn is_restored(&self) -> bool {
        self.phase == PHASE_RESTORED
    }

    #[inline]
    pub const fn plm(&self) -> u32 {
        self.plm
    }

    #[inline]
    pub const fn active_tpcs_before(&self) -> u16 {
        self.active_tpcs_before
    }

    #[inline]
    pub const fn candidate_tpcs(&self) -> u8 {
        self.candidate_tpcs
    }

    fn write_ovr_mask<R: RegisterIo>(
        &self,
        regs: &mut R,
        use_armed: bool,
        up_to_gpc: usize,
    ) -> Result<(), u8> {
        let mut g = 0usize;
        while g < up_to_gpc && g < ADA_MAX_GPCS {
            if (self.target_gpc_mask & (1u16 << g)) != 0 {
                let target_ovr = u32::from(if use_armed {
                    self.armed_ovr[g]
                } else {
                    self.orig_ovr[g]
                });
                if regs.write32(gpc_ovr_reg(g), target_ovr).is_err() {
                    return Err(g as u8);
                }
                let Ok(ovr_rb) = regs.read32(gpc_ovr_reg(g)) else {
                    return Err(g as u8);
                };
                let Ok(st_rb) = regs.read32(status_opt_tpc_gpc_reg(g)) else {
                    return Err(g as u8);
                };
                if is_bad_read(ovr_rb) || is_bad_read(st_rb) || ovr_rb != target_ovr {
                    return Err(g as u8);
                }
                let cand = u32::from(self.candidate_mask[g]);
                let expected_status_bits = if use_armed { 0 } else { cand };
                if (st_rb & cand) != expected_status_bits {
                    return Err(g as u8);
                }
            }
            g += 1;
        }
        Ok(())
    }

    /// Writes `orig_ovr` back to every pending GPC below `up_to_gpc`, clearing each GPC's
    /// bit from `self.target_gpc_mask` only once `GPC_OVR` readback matches `orig_ovr`.
    /// Returns `true` iff every pending target is verified restored (`target_gpc_mask == 0`).
    fn try_restore_orig<R: RegisterIo>(&mut self, regs: &mut R, up_to_gpc: usize) -> bool {
        let mut g = 0usize;
        while g < up_to_gpc && g < ADA_MAX_GPCS {
            let bit = 1u16 << g;
            if (self.target_gpc_mask & bit) != 0 {
                let orig = u32::from(self.orig_ovr[g]);
                let verified = regs.write32(gpc_ovr_reg(g), orig).is_ok()
                    && matches!(regs.read32(gpc_ovr_reg(g)), Ok(rb) if !is_bad_read(rb) && rb == orig);
                if verified {
                    self.target_gpc_mask &= !bit;
                }
            }
            g += 1;
        }
        self.target_gpc_mask == 0
    }

    /// Probes Ada `RECONF` state and, if eligible and `RECONFIG_PLM` is open, executes
    /// **Phase 1 (pre-booter arm)** before GSP-RM launches.
    pub fn arm<R: RegisterIo>(
        &mut self,
        regs: &mut R,
        now_ns: u64,
        drop_delay_ms: u16,
        restore_delay_ms: u16,
    ) -> AdaTpcArmResult {
        self.clear();
        let probe = probe_ada_tpc_reconfig(regs);
        if !probe.valid {
            if probe.die_id != 0 && AdaDieLayout::for_die_id(probe.die_id).is_none() {
                return AdaTpcArmResult::UnsupportedArch {
                    die_id: probe.die_id,
                };
            }
            return AdaTpcArmResult::BusError;
        }
        if probe.candidate_tpcs == 0 {
            if probe.already_overridden_tpcs > 0 {
                return AdaTpcArmResult::AlreadyUnlocked {
                    die_id: probe.die_id,
                    plm: probe.plm,
                    active_tpcs: probe.active_tpcs,
                    overridden_tpcs: probe.already_overridden_tpcs,
                };
            }
            return AdaTpcArmResult::NoCandidates {
                die_id: probe.die_id,
                plm: probe.plm,
                active_tpcs: probe.active_tpcs,
            };
        }
        if !probe.plm_open {
            return AdaTpcArmResult::PlmLocked {
                die_id: probe.die_id,
                plm: probe.plm,
                active_tpcs: probe.active_tpcs,
                candidate_tpcs: probe.candidate_tpcs,
            };
        }

        self.gpc_count = probe.gpc_count;
        self.candidate_tpcs = probe.candidate_tpcs;
        self.die_id = probe.die_id;
        self.target_gpc_mask = probe.target_gpc_mask;
        self.drop_delay_ms = drop_delay_ms;
        self.restore_delay_ms = restore_delay_ms;
        self.plm = probe.plm;
        self.active_tpcs_before = probe.active_tpcs;
        let mut g = 0usize;
        while g < ADA_MAX_GPCS {
            self.orig_ovr[g] = probe.orig_ovr[g];
            self.candidate_mask[g] = probe.candidate_mask[g];
            self.armed_ovr[g] = probe.orig_ovr[g] | probe.candidate_mask[g];
            g += 1;
        }

        if let Err(failed_gpc) = self.write_ovr_mask(regs, true, self.gpc_count as usize) {
            let touched = (failed_gpc as usize) + 1;
            let touched_mask = if touched >= 16 {
                u16::MAX
            } else {
                (1u16 << touched) - 1
            };
            self.target_gpc_mask &= touched_mask;
            if self.try_restore_orig(regs, touched) {
                self.clear();
            } else {
                self.phase = PHASE_RESTORE_PENDING;
            }
            return AdaTpcArmResult::VerifyFailed {
                die_id: probe.die_id,
                plm: probe.plm,
                failed_gpc,
            };
        }

        self.arm_ns = now_ns;
        self.phase = PHASE_ARMED_AWAIT_TGSP;
        AdaTpcArmResult::Armed {
            die_id: probe.die_id,
            plm: probe.plm,
            active_tpcs: probe.active_tpcs,
            candidate_tpcs: probe.candidate_tpcs,
            target_gpc_mask: probe.target_gpc_mask,
        }
    }

    fn rollback<R: RegisterIo>(
        &mut self,
        regs: &mut R,
        reason: AdaTpcRollbackReason,
        detail: u32,
    ) -> Option<AdaTpcHandoffEvent> {
        if self.try_restore_orig(regs, self.gpc_count as usize) {
            self.phase = PHASE_ROLLED_BACK;
        } else {
            self.phase = PHASE_RESTORE_PENDING;
        }
        Some(AdaTpcHandoffEvent::RolledBack { reason, detail })
    }

    /// Advances Phases 2–3 while polling for `GSP_INIT_DONE` / `GSP_INIT`.
    pub fn step<R: RegisterIo>(&mut self, regs: &mut R, now_ns: u64) -> Option<AdaTpcHandoffEvent> {
        match self.phase {
            PHASE_ARMED_AWAIT_TGSP => {
                let (Ok(r), Ok(w)) = (regs.read32(WPR_ALLOW_READ), regs.read32(WPR_ALLOW_WRITE))
                else {
                    return self.rollback(regs, AdaTpcRollbackReason::BusError, 0);
                };
                if is_bad_read(r) || is_bad_read(w) {
                    return self.rollback(regs, AdaTpcRollbackReason::BusError, w);
                }
                if (w & WPR_LOCK_BIT) != 0 {
                    return self.rollback(regs, AdaTpcRollbackReason::MissedLockWindow, w);
                }
                if is_tgsp_anchor(r, w) {
                    self.tgsp_ns = now_ns;
                    self.phase = PHASE_AWAIT_DROP;
                    return None;
                }
                if now_ns.saturating_sub(self.arm_ns) >= TGSP_TIMEOUT_NS {
                    return self.rollback(regs, AdaTpcRollbackReason::TgspTimeout, w);
                }
                None
            }
            PHASE_AWAIT_DROP => {
                let Ok(w) = regs.read32(WPR_ALLOW_WRITE) else {
                    return self.rollback(regs, AdaTpcRollbackReason::BusError, 0);
                };
                if is_bad_read(w) {
                    return self.rollback(regs, AdaTpcRollbackReason::BusError, w);
                }
                if (w & WPR_LOCK_BIT) != 0 {
                    return self.rollback(regs, AdaTpcRollbackReason::MissedLockWindow, w);
                }
                let drop_ns = u64::from(self.drop_delay_ms) * 1_000_000;
                if now_ns.saturating_sub(self.tgsp_ns) < drop_ns {
                    return None;
                }
                if let Err(gpc) = self.write_ovr_mask(regs, false, self.gpc_count as usize) {
                    return self.rollback(
                        regs,
                        AdaTpcRollbackReason::DropVerifyFailed,
                        u32::from(gpc),
                    );
                }
                self.drop_ns = now_ns;
                self.phase = PHASE_AWAIT_WPR1_LOCK;
                None
            }
            PHASE_AWAIT_WPR1_LOCK => {
                let Ok(w) = regs.read32(WPR_ALLOW_WRITE) else {
                    return self.rollback(regs, AdaTpcRollbackReason::BusError, 0);
                };
                if is_bad_read(w) {
                    return self.rollback(regs, AdaTpcRollbackReason::BusError, w);
                }
                if (w & WPR_LOCK_BIT) != 0 {
                    self.lock_ns = now_ns;
                    self.phase = PHASE_AWAIT_RESTORE;
                    return None;
                }
                if now_ns.saturating_sub(self.drop_ns) >= LOCK_TIMEOUT_NS {
                    return self.rollback(regs, AdaTpcRollbackReason::LockTimeout, w);
                }
                None
            }
            PHASE_AWAIT_RESTORE => {
                let restore_ns = u64::from(self.restore_delay_ms) * 1_000_000;
                if now_ns.saturating_sub(self.lock_ns) < restore_ns {
                    return None;
                }
                if let Err(gpc) = self.write_ovr_mask(regs, true, self.gpc_count as usize) {
                    return self.rollback(
                        regs,
                        AdaTpcRollbackReason::RestoreVerifyFailed,
                        u32::from(gpc),
                    );
                }
                self.restore_ns = now_ns;
                self.phase = PHASE_RESTORED;
                Some(AdaTpcHandoffEvent::Restored {
                    candidate_tpcs: self.candidate_tpcs,
                    tgsp_to_drop_ms: (self.drop_ns.saturating_sub(self.tgsp_ns) / 1_000_000) as u32,
                    tgsp_to_lock_ms: (self.lock_ns.saturating_sub(self.tgsp_ns) / 1_000_000) as u32,
                    lock_to_restore_ms: (self.restore_ns.saturating_sub(self.lock_ns) / 1_000_000)
                        as u32,
                })
            }
            _ => None,
        }
    }

    /// Called when GSP-RM boot finishes (or aborts): rolls back if still mid-handoff.
    pub fn finish_boot_or_rollback<R: RegisterIo>(
        &mut self,
        regs: &mut R,
    ) -> Option<AdaTpcHandoffEvent> {
        if self.is_active() {
            let phase = u32::from(self.phase);
            self.rollback(regs, AdaTpcRollbackReason::BootEndedEarly, phase)
        } else {
            None
        }
    }

    /// Called in `unload()` ONLY after both GSP and SEC2 falcons have halted/reset:
    /// restores stock `orig_ovr` with readback verification so a subsequent reload starts
    /// cleanly from stock `OVR`. Returns `true` only when every pending target verified
    /// restored; otherwise retains `PHASE_RESTORE_PENDING` and unverified targets for retry.
    pub fn restore_stock_after_halt<R: RegisterIo>(&mut self, regs: &mut R) -> bool {
        if !self.needs_restore_on_unload() {
            return false;
        }
        if self.try_restore_orig(regs, self.gpc_count as usize) {
            self.phase = PHASE_INACTIVE;
            true
        } else {
            self.phase = PHASE_RESTORE_PENDING;
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nv_rs_abi::NvStatus;

    /// Mock Ada BAR0 register bank modeling `STATUS = OPT | (RECONF & ~OVR) | CTRL`.
    struct MockAdaRegs {
        boot42: u32,
        plm: u32,
        status_opt_gpc: u32,
        opt_disable: [u32; ADA_MAX_GPCS],
        reconf: [u32; ADA_MAX_GPCS],
        defective: [u32; ADA_MAX_GPCS],
        disable_cp: [u32; ADA_MAX_GPCS],
        ctrl: [u32; ADA_MAX_GPCS],
        ovr: [u32; ADA_MAX_GPCS],
        wpr_read: u32,
        wpr_write: u32,
        writes: usize,
        raw_override: Option<(u32, u32)>,
        ignore_ovr_writes: bool,
        ignore_ovr_value: Option<u32>,
    }

    impl MockAdaRegs {
        fn new(die_id: u16, plm: u32) -> Self {
            Self {
                boot42: (u32::from(die_id) << 20) | 0xa1,
                plm,
                status_opt_gpc: 0,
                opt_disable: [0; ADA_MAX_GPCS],
                reconf: [0; ADA_MAX_GPCS],
                defective: [0; ADA_MAX_GPCS],
                disable_cp: [0; ADA_MAX_GPCS],
                ctrl: [0; ADA_MAX_GPCS],
                ovr: [0; ADA_MAX_GPCS],
                wpr_read: 0x0800_0000,
                wpr_write: 0x0800_0000,
                writes: 0,
                raw_override: None,
                ignore_ovr_writes: false,
                ignore_ovr_value: None,
            }
        }

        fn effective_status(&self, g: usize) -> u32 {
            self.opt_disable[g] | (self.reconf[g] & !self.ovr[g]) | self.ctrl[g]
        }
    }

    impl RegisterIo for MockAdaRegs {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            if let Some((off, v)) = self.raw_override {
                if offset == off {
                    return Ok(v);
                }
            }
            if offset == PMC_BOOT_42 {
                return Ok(self.boot42);
            }
            if offset == ADA_RECONFIG_PLM {
                return Ok(self.plm);
            }
            if offset == ADA_STATUS_OPT_GPC {
                return Ok(self.status_opt_gpc);
            }
            if offset == WPR_ALLOW_READ {
                return Ok(self.wpr_read);
            }
            if offset == WPR_ALLOW_WRITE {
                return Ok(self.wpr_write);
            }
            for g in 0..ADA_MAX_GPCS {
                if offset == status_opt_tpc_gpc_reg(g) {
                    return Ok(self.effective_status(g));
                }
                if offset == ctrl_opt_tpc_gpc_reg(g) {
                    return Ok(self.ctrl[g]);
                }
                if offset == gpc_ovr_reg(g) {
                    return Ok(self.ovr[g]);
                }
                if offset == ADA_OPT_TPC_DISABLE[g] {
                    return Ok(self.opt_disable[g]);
                }
                if offset == ADA_OPT_TPC_RECONFIG[g] {
                    return Ok(self.reconf[g]);
                }
                if offset == ADA_OPT_TPC_DEFECTIVE[g] {
                    return Ok(self.defective[g]);
                }
                if offset == ADA_OPT_TPC_DISABLE_CP[g] {
                    return Ok(self.disable_cp[g]);
                }
            }
            Ok(0xbadf_1100)
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.writes += 1;
            for g in 0..ADA_MAX_GPCS {
                if offset == gpc_ovr_reg(g) {
                    let blocked = self.ignore_ovr_writes || self.ignore_ovr_value == Some(value);
                    if !blocked && (self.plm & PLM_WRITE_LEVEL0_ENABLE) != 0 {
                        self.ovr[g] = value;
                    }
                    return Ok(());
                }
            }
            Err(NvStatus::INVALID_ARGUMENT)
        }
    }

    #[test]
    fn non_ada_cards_are_unsupported_with_zero_writes() {
        for die_id in [0x140u16, 0x166, 0x172, 0x1b2] {
            let mut regs = MockAdaRegs::new(die_id, 0xffff_ffff);
            let probe = probe_ada_tpc_reconfig(&mut regs);
            assert!(!probe.valid);
            assert_eq!(probe.die_id, die_id);
            let mut handoff = AdaTpcOvrHandoff::inactive();
            assert_eq!(
                handoff.arm(&mut regs, 0, 335, 1),
                AdaTpcArmResult::UnsupportedArch { die_id }
            );
            assert_eq!(regs.writes, 0);
            assert!(!handoff.is_active());
        }
    }

    #[test]
    fn rtx_4090_ad102_probe_respects_disabled_gpc_defects_and_relocated_high_gpcs() {
        // RTX 4090 AD102 (12x6 = 72 TPC / 144 SM):
        // - GPC0 whole-GPC disabled (-6 TPC -> 66)
        // - GPC2.TPC1 defective + RECONF (must stay protected!)
        // - GPC4.TPC3 hard OPT_DISABLE + RECONF (cannot be unlocked via OVR)
        // - GPC10.TPC0 and GPC11.TPC5 (relocated high-GPC offsets!) plain RECONF cuts (+2 TPC = +4 SM)
        let mut regs = MockAdaRegs::new(DIE_AD102, 0xffff_ff8f);
        regs.status_opt_gpc = 1 << 0;
        regs.reconf[2] = 1 << 1;
        regs.defective[2] = 1 << 1;
        regs.reconf[4] = 1 << 3;
        regs.opt_disable[4] = 1 << 3;
        regs.reconf[10] = 1 << 0;
        regs.reconf[11] = 1 << 5;

        let probe = probe_ada_tpc_reconfig(&mut regs);
        assert!(probe.valid);
        assert!(!probe.plm_open);
        assert_eq!(probe.physical_tpcs, 72);
        // 11 active GPCs * 6 - 4 disabled TPCs = 62 active TPCs (124 SM)
        assert_eq!(probe.active_tpcs, 62);
        assert_eq!(probe.defective_tpcs, 1);
        assert_eq!(probe.candidate_tpcs, 2);
        assert_eq!(probe.target_gpc_mask, (1 << 10) | (1 << 11));
        assert_eq!(probe.candidate_mask[2], 0);
        assert_eq!(probe.candidate_mask[4], 0);
        assert_eq!(probe.candidate_mask[10], 1 << 0);
        assert_eq!(probe.candidate_mask[11], 1 << 5);
        assert_eq!(regs.writes, 0);

        // Closed PLM refuses with zero writes.
        let mut handoff = AdaTpcOvrHandoff::inactive();
        assert_eq!(
            handoff.arm(&mut regs, 0, 335, 1),
            AdaTpcArmResult::PlmLocked {
                die_id: DIE_AD102,
                plm: 0xffff_ff8f,
                active_tpcs: 62,
                candidate_tpcs: 2,
            }
        );
        assert_eq!(regs.writes, 0);
        assert!(!handoff.is_active());
    }

    #[test]
    fn rtx_4080_ad103_full_three_phase_handoff_and_unload_restore() {
        // AD103 (7 GPCs, mixed 6/6/6/4/6/6/6 = 40 TPC / 80 SM):
        // 1 OPT cut on GPC3.TPC2 + 1 plain RECONF cut on GPC1.TPC0 -> 38 active TPC (76 SM) -> 39 TPC (78 SM).
        let mut regs = MockAdaRegs::new(DIE_AD103, 0xffff_ffff);
        regs.opt_disable[3] = 1 << 2;
        regs.reconf[1] = 1 << 0;
        // Also put a protected DISABLE_CP bit on GPC5.TPC4 + RECONF to prove it is untouched.
        regs.reconf[5] = 1 << 4;
        regs.disable_cp[5] = 1 << 4;

        let mut handoff = AdaTpcOvrHandoff::inactive();
        let ms = |m: u64| m * 1_000_000;
        assert_eq!(
            handoff.arm(&mut regs, ms(10), 335, 1),
            AdaTpcArmResult::Armed {
                die_id: DIE_AD103,
                plm: 0xffff_ffff,
                active_tpcs: 37,
                candidate_tpcs: 1,
                target_gpc_mask: 1 << 1,
            }
        );
        assert!(handoff.is_active());
        assert_eq!(regs.ovr[1], 1 << 0);
        assert_eq!(regs.ovr[5], 0);
        assert_eq!(regs.effective_status(1), 0);

        // Early Ada booter transient (`READ = 0x0800_0e00, WRITE = 0x0800_0800`) must be ignored.
        regs.wpr_read = WPR_EARLY_TRANSIENT_READ;
        regs.wpr_write = WPR_TGSP_MARKER;
        assert_eq!(handoff.step(&mut regs, ms(100)), None);
        // Even 400 ms later, OVR must NOT have dropped because real T_gsp has not fired yet.
        assert_eq!(handoff.step(&mut regs, ms(500)), None);
        assert_eq!(regs.ovr[1], 1 << 0);

        // Real T_gsp anchor fires at t = 600 ms.
        regs.wpr_read = WPR_TGSP_MARKER;
        regs.wpr_write = WPR_TGSP_MARKER;
        assert_eq!(handoff.step(&mut regs, ms(600)), None);
        assert_eq!(regs.ovr[1], 1 << 0);

        // Still before drop_delay_ms (600 + 334 = 934 ms).
        assert_eq!(handoff.step(&mut regs, ms(934)), None);
        assert_eq!(regs.ovr[1], 1 << 0);

        // Phase 2 drops OVR back to stock at 600 + 335 = 935 ms so signed AHESASC sees stock fuses.
        assert_eq!(handoff.step(&mut regs, ms(935)), None);
        assert_eq!(regs.ovr[1], 0);
        assert_eq!(regs.effective_status(1), 1 << 0);

        // SEC2 AHESASC locks WPR1 at t = 955 ms (lock bit 0x80).
        regs.wpr_write = WPR_TGSP_MARKER | WPR_LOCK_BIT;
        assert_eq!(handoff.step(&mut regs, ms(955)), None);
        assert_eq!(regs.ovr[1], 0);

        // Phase 3 restores OVR at 955 + 1 = 956 ms.
        assert_eq!(
            handoff.step(&mut regs, ms(956)),
            Some(AdaTpcHandoffEvent::Restored {
                candidate_tpcs: 1,
                tgsp_to_drop_ms: 335,
                tgsp_to_lock_ms: 355,
                lock_to_restore_ms: 1,
            })
        );
        assert!(!handoff.is_active());
        assert!(handoff.is_restored());
        assert!(handoff.needs_restore_on_unload());
        assert_eq!(regs.ovr[1], 1 << 0);
        assert_eq!(regs.effective_status(1), 0);

        // Unload after falcon halt restores stock OVR=0 cleanly.
        assert!(handoff.restore_stock_after_halt(&mut regs));
        assert_eq!(regs.ovr[1], 0);
        assert!(!handoff.needs_restore_on_unload());
    }

    #[test]
    fn phase1_verify_failure_rolls_back_all_prior_gpcs() {
        let mut regs = MockAdaRegs::new(DIE_AD107, 0xffff_ffff);
        regs.reconf[0] = 1 << 0;
        regs.reconf[1] = 1 << 1;
        // Force readback mismatch on GPC1 STATUS while GPC0 succeeds.
        regs.raw_override = Some((status_opt_tpc_gpc_reg(1), 1 << 1));

        let mut handoff = AdaTpcOvrHandoff::inactive();
        assert_eq!(
            handoff.arm(&mut regs, 0, 335, 1),
            AdaTpcArmResult::VerifyFailed {
                die_id: DIE_AD107,
                plm: 0xffff_ffff,
                failed_gpc: 1,
            }
        );
        // GPC0 must have been rolled back to 0!
        assert_eq!(regs.ovr[0], 0);
        assert_eq!(regs.ovr[1], 0);
        assert!(!handoff.is_active());
    }

    #[test]
    fn tgsp_timeout_missed_lock_and_early_boot_end_all_roll_back_to_stock() {
        let ms = |m: u64| m * 1_000_000;

        // 1. Timeout waiting for T_gsp.
        let mut regs = MockAdaRegs::new(DIE_AD104, 0xffff_ffff);
        regs.reconf[0] = 1 << 2;
        let mut handoff = AdaTpcOvrHandoff::inactive();
        assert!(matches!(
            handoff.arm(&mut regs, ms(0), 335, 1),
            AdaTpcArmResult::Armed { .. }
        ));
        assert_eq!(regs.ovr[0], 1 << 2);
        assert_eq!(
            handoff.step(&mut regs, TGSP_TIMEOUT_NS),
            Some(AdaTpcHandoffEvent::RolledBack {
                reason: AdaTpcRollbackReason::TgspTimeout,
                detail: 0x0800_0000,
            })
        );
        assert_eq!(regs.ovr[0], 0);
        assert!(!handoff.is_active());

        // 2. WPR1 lock bit already asserted before drop -> MissedLockWindow rollback.
        let mut regs2 = MockAdaRegs::new(DIE_AD104, 0xffff_ffff);
        regs2.reconf[0] = 1 << 2;
        let mut handoff2 = AdaTpcOvrHandoff::inactive();
        assert!(matches!(
            handoff2.arm(&mut regs2, ms(0), 335, 1),
            AdaTpcArmResult::Armed { .. }
        ));
        regs2.wpr_write = WPR_TGSP_MARKER | WPR_LOCK_BIT;
        assert_eq!(
            handoff2.step(&mut regs2, ms(50)),
            Some(AdaTpcHandoffEvent::RolledBack {
                reason: AdaTpcRollbackReason::MissedLockWindow,
                detail: WPR_TGSP_MARKER | WPR_LOCK_BIT,
            })
        );
        assert_eq!(regs2.ovr[0], 0);

        // 3. Early boot failure rolls back mid-handoff.
        let mut regs3 = MockAdaRegs::new(DIE_AD106, 0xffff_ffff);
        regs3.reconf[2] = 1 << 3;
        let mut handoff3 = AdaTpcOvrHandoff::inactive();
        assert!(matches!(
            handoff3.arm(&mut regs3, ms(0), 335, 1),
            AdaTpcArmResult::Armed { .. }
        ));
        assert!(matches!(
            handoff3.finish_boot_or_rollback(&mut regs3),
            Some(AdaTpcHandoffEvent::RolledBack {
                reason: AdaTpcRollbackReason::BootEndedEarly,
                ..
            })
        ));
        assert_eq!(regs3.ovr[2], 0);
    }

    #[test]
    fn out_of_width_tail_bits_are_rejected_conservatively() {
        // AD103 GPC3 is physically 4 TPCs (mask 0x0f); bit 4 in RECONF is garbage and must be ignored.
        let mut regs = MockAdaRegs::new(DIE_AD103, 0xffff_ffff);
        regs.reconf[3] = 0x11;
        let probe = probe_ada_tpc_reconfig(&mut regs);
        assert!(probe.valid);
        assert_eq!(probe.candidate_mask[3], 0);
        assert_eq!(probe.candidate_tpcs, 0);
    }

    #[test]
    fn drop_delay_clamp_and_zeroed_state_invariants() {
        assert_eq!(clamp_drop_delay_ms(0), DEFAULT_DROP_DELAY_MS as u16);
        assert_eq!(clamp_drop_delay_ms(10), MIN_DROP_DELAY_MS as u16);
        assert_eq!(clamp_drop_delay_ms(335), 335);
        assert_eq!(clamp_drop_delay_ms(5000), MAX_DROP_DELAY_MS as u16);

        // Verify all-zero matches `AdaTpcOvrHandoff::inactive()` for `alloc_zeroed`.
        let zeroed = AdaTpcOvrHandoff::inactive();
        assert!(!zeroed.is_active());
        assert!(!zeroed.needs_restore_on_unload());
        assert!(!zeroed.is_restored());
    }

    #[test]
    fn wpr1_lock_during_await_drop_triggers_missed_lock_window() {
        let ms = |m: u64| m * 1_000_000;
        let mut regs = MockAdaRegs::new(DIE_AD103, 0xffff_ffff);
        regs.reconf[1] = 1 << 0;
        let mut handoff = AdaTpcOvrHandoff::inactive();
        assert!(matches!(
            handoff.arm(&mut regs, ms(0), 335, 1),
            AdaTpcArmResult::Armed { .. }
        ));
        // Real T_gsp anchor enters PHASE_AWAIT_DROP.
        regs.wpr_read = WPR_TGSP_MARKER;
        regs.wpr_write = WPR_TGSP_MARKER;
        assert_eq!(handoff.step(&mut regs, ms(100)), None);
        // WPR1 locks early (at +200 ms, before drop_delay_ms=335 ms): must roll back with MissedLockWindow.
        regs.wpr_write = WPR_TGSP_MARKER | WPR_LOCK_BIT;
        assert_eq!(
            handoff.step(&mut regs, ms(300)),
            Some(AdaTpcHandoffEvent::RolledBack {
                reason: AdaTpcRollbackReason::MissedLockWindow,
                detail: WPR_TGSP_MARKER | WPR_LOCK_BIT,
            })
        );
        assert_eq!(regs.ovr[1], 0);
        assert!(!handoff.is_active());
        assert!(!handoff.is_restored());
        assert!(!handoff.needs_restore_on_unload());
    }

    #[test]
    fn failed_restore_retains_pending_cleanup_until_verified() {
        let ms = |m: u64| m * 1_000_000;

        // 1. Rollback fails to clear GPC_OVR -> retains PHASE_RESTORE_PENDING until unload succeeds.
        let mut regs = MockAdaRegs::new(DIE_AD104, 0xffff_ffff);
        regs.reconf[0] = 1 << 1;
        let mut handoff = AdaTpcOvrHandoff::inactive();
        assert!(matches!(
            handoff.arm(&mut regs, ms(0), 335, 1),
            AdaTpcArmResult::Armed { .. }
        ));
        regs.ignore_ovr_writes = true;
        assert_eq!(
            handoff.step(&mut regs, TGSP_TIMEOUT_NS),
            Some(AdaTpcHandoffEvent::RolledBack {
                reason: AdaTpcRollbackReason::TgspTimeout,
                detail: 0x0800_0000,
            })
        );
        assert_eq!(regs.ovr[0], 1 << 1);
        assert!(handoff.needs_restore_on_unload());
        assert!(!handoff.restore_stock_after_halt(&mut regs));
        assert!(handoff.needs_restore_on_unload());
        // Once writes work again, unload verifies stock restoration and clears ownership.
        regs.ignore_ovr_writes = false;
        assert!(handoff.restore_stock_after_halt(&mut regs));
        assert_eq!(regs.ovr[0], 0);
        assert!(!handoff.needs_restore_on_unload());

        // 2. Partial Phase 1 arm fails on GPC1 and restore writes (`0`) are ignored -> retains
        //    PHASE_RESTORE_PENDING for touched GPC0/GPC1 (never touching GPC2) until unload succeeds.
        let mut regs2 = MockAdaRegs::new(DIE_AD107, 0xffff_ffff);
        regs2.reconf[0] = 1 << 0;
        regs2.reconf[1] = 1 << 1;
        regs2.reconf[2] = 1 << 2;
        regs2.raw_override = Some((status_opt_tpc_gpc_reg(1), 1 << 1));
        regs2.ignore_ovr_value = Some(0);
        let mut handoff2 = AdaTpcOvrHandoff::inactive();
        assert_eq!(
            handoff2.arm(&mut regs2, ms(0), 335, 1),
            AdaTpcArmResult::VerifyFailed {
                die_id: DIE_AD107,
                plm: 0xffff_ffff,
                failed_gpc: 1,
            }
        );
        // GPC0 and GPC1 remain armed (restore writes of 0 were ignored), GPC2 was never touched,
        // and cleanup ownership stays pending for unload.
        assert_eq!(regs2.ovr[0], 1 << 0);
        assert_eq!(regs2.ovr[1], 1 << 1);
        assert_eq!(regs2.ovr[2], 0);
        assert!(!handoff2.is_active());
        assert!(handoff2.needs_restore_on_unload());
        assert!(!handoff2.restore_stock_after_halt(&mut regs2));
        assert!(handoff2.needs_restore_on_unload());

        // Clearing the restore fault lets unload restore GPC0/GPC1 to stock and drop ownership.
        regs2.ignore_ovr_value = None;
        assert!(handoff2.restore_stock_after_halt(&mut regs2));
        assert_eq!(regs2.ovr[0], 0);
        assert_eq!(regs2.ovr[1], 0);
        assert_eq!(regs2.ovr[2], 0);
        assert!(!handoff2.needs_restore_on_unload());
    }
}
