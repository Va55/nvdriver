//! PCI probe's Rust-owned preparation state. This is not engine readiness.
use crate::dma::LinuxDma;
use core::{
    cell::{Cell, UnsafeCell},
    ffi::c_void,
    mem,
    ptr::{self, NonNull},
    sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
};
use nv_rs_core::hardware::{self, BootRegisters};
unsafe extern "C" {
    fn nv_rs_pci_retain_devinit_dma(pci: *mut c_void);
    fn nv_rs_pci_drain_removed_dma(pci: *mut c_void) -> i32;
    fn nv_rs_pci_power_get(pci: *mut c_void) -> i32;
    fn nv_rs_pci_power_put(pci: *mut c_void);
    fn nv_rs_gpu_module_get() -> bool;
    fn nv_rs_gpu_module_put();
    fn nv_rs_gpu_module_init_committed() -> bool;
    fn nv_rs_is_runtime_kthread() -> bool;
    fn nv_rs_pci_read32(pci: *mut c_void, offset: u64, value: *mut u32) -> i32;
    fn nv_rs_pci_write32(pci: *mut c_void, offset: u64, value: u32) -> i32;
    fn nv_rs_pci_write32_unless_suspend_revoked(pci: *mut c_void, offset: u64, value: u32) -> i32;
    fn nv_rs_pci_dsn(pci: *mut c_void) -> u64;
    fn nv_rs_pci_upstream_identity(
        pci: *mut c_void,
        bdf_key_out: *mut u64,
        vid_did_out: *mut u32,
        dsn_out: *mut u64,
    ) -> i32;
    fn nv_rs_pci_bridge_identity_present(expected_vid_did: u32, expected_dsn: u64) -> i32;
    fn nv_rs_pci_upstream_restore_target_gen(
        pci: *mut c_void,
        target_gen: u32,
        expected_bdf_key: u64,
        expected_vid_did: u32,
        expected_dsn: u64,
    ) -> i32;
    fn nv_rs_os_busy_us(microseconds: u32);
    fn nv_rs_pci_bar0_info(
        pci: *mut c_void,
        mapped: *mut u64,
        physical: *mut u64,
        bytes: *mut u64,
    ) -> i32;
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ProbeInfo {
    pub vendor: u16,
    pub device: u16,
    pub subvendor: u16,
    pub subdevice: u16,
    pub boot0: u32,
    pub boot1: u32,
    pub boot42: u32,
}
/// Immutable facts captured from this driver's actual retained Linux PCI
/// device before publication. The GPU ID is distinct from an RM instance or
/// device-group ID, and from the private generation-tagged storage key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PciIdentity {
    pub domain: u32,
    pub bus: u8,
    pub slot: u8,
    pub function: u8,
    pub is_virtfn: bool,
}
impl PciIdentity {
    /// Exact580 gpuGenerate32BitId value and gpuEncodeDomainBusDevice layout.
    /// Function is deliberately not encoded. The original high-domain Hyper-V
    /// diagnostic is a separate registration prerequisite, not executed here.
    pub const fn gpu_id(self) -> u32 {
        ((self.domain & 0xffff) << 16) | ((self.bus as u32) << 8) | self.slot as u32
    }
    pub const fn domain_bus_device(self) -> u64 {
        ((self.domain as u64) << 32) | ((self.bus as u64) << 8) | self.slot as u64
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ColdPostDmaExit {
    Completed(Result<(), i32>),
    Retained,
    Precondition(i32),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DevinitProgress {
    Fresh,
    Idle,
    LaunchIncomplete,
    PostUnconfirmed,
    BusPending,
    DmaRetained,
}

/// Pending GV100 PMU VOLT rollback state when an operator-requested `v100_p0_volt_uv`
/// override raised the LOGIC rail and teardown could not safely finish stepping it back
/// down to `target_uv` (e.g. because P0 clock restore stayed incomplete or a PMU RPC failed).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PendingPmuVoltRestore {
    pub cur_uv: u32,
    pub target_uv: u32,
}

/// Pending GP104 LS PMU I2C runtime ownership or Falcon recovery state when
/// startup or park exit could not confirm SEC2 retirement, PMU stop/reset,
/// PRAMIN restoration, or WPR1 unlock.
///
/// Unresolved GP104 PMU-I2C hardware obligations (WPR1, PMU, SEC2, PRAMIN,
/// or pending PGRAPH re-gating) carried across session failure and PCI rebind.
/// Stored in compact scalar fields (`32` bytes) so `Cell` reads/writes never
/// trigger LLVM `memcpy` emission in the kernel object.
#[derive(Clone, Copy, Default)]
pub(crate) struct Gp104PmuI2cRecovery {
    pub sec2_root: u64,
    pramin_restore: u64,
    sec2_saved_irq: u32,
    sec2_completion: u32,
    flags: u16,
    gr_flags: u8,
}

impl Gp104PmuI2cRecovery {
    const WPR_UNRESOLVED: u16 = 1 << 0;
    const PMU_UNRESOLVED: u16 = 1 << 1;
    const PRAMIN_VALID: u16 = 1 << 2;
    const SEC2_PRESENT: u16 = 1 << 3;
    const SEC2_SUBMITTED: u16 = 1 << 4;
    const SEC2_RUNNING: u16 = 1 << 5;
    const SEC2_MAPPED: u16 = 1 << 6;
    const SEC2_PINNED: u16 = 1 << 7;
    const SEC2_SPACE: u16 = 1 << 8;
    const SEC2_INSTANCE: u16 = 1 << 9;
    const SEC2_IRQ_RESTORED: u16 = 1 << 10;
    const SEC2_HAS_SAVED_IRQ: u16 = 1 << 11;
    const SEC2_HAS_COMPLETION: u16 = 1 << 12;
    /// This driver acquired WPR1 and has not yet confirmed its release. A locked
    /// WPR1 without this flag belongs to someone else (e.g. a pre-existing or
    /// foreign owner) and must never be torn down by this driver.
    const WPR_OWNED: u16 = 1 << 13;
    /// The recovery work was recorded before this binding observed POST complete
    /// (or with an unknown baseline). A later clear `REG_DEVINIT_COMPLETED` bit
    /// alone is then not evidence that a reset occurred after the recorded
    /// work, so verified-reset retirement must leave the record for cleanup.
    const RESET_EVIDENCE_REQUIRED: u16 = 1 << 14;
    /// A cold-POST or ACR-unload DMA context is still retained on this binding
    /// and has not yet been drained by `close_dma()`.
    const DMA_RETAINED: u16 = 1 << 15;
    /// `NV_PMC_ENABLE_PGRAPH` was ungated for ACR unload or GR init and still needs gating.
    const PGRAPH_RESTORE_GATED: u8 = 1 << 0;
    /// Owned WPR1 was staged with GP104 GR clients (FECS+GPCCS), so ACR unload
    /// must ungate `NV_PMC_ENABLE_PGRAPH` before launching `0x11413c0`.
    const WPR_HAS_GR_CLIENTS: u8 = 1 << 1;
    /// `NV_PMC_ENABLE_PGRAPH` started enabled, was disabled during GR reset, and
    /// still needs re-enabling.
    const PGRAPH_RESTORE_ENABLED: u8 = 1 << 2;
    /// `NV_PMC_ENABLE_PGRAPH` started enabled, GR init failed, and PGRAPH still
    /// needs a full reset-and-enable cycle before reporting clean.
    const PGRAPH_RESTORE_RESET_ENABLED: u8 = 1 << 3;

    #[inline(always)]
    const fn flag(self, bit: u16) -> bool {
        self.flags & bit != 0
    }

    #[inline(always)]
    fn set_flag(&mut self, bit: u16, value: bool) {
        if value {
            self.flags |= bit;
        } else {
            self.flags &= !bit;
        }
    }

    pub(crate) const fn is_clean(self) -> bool {
        self.flags
            & (Self::WPR_UNRESOLVED
                | Self::WPR_OWNED
                | Self::PMU_UNRESOLVED
                | Self::PRAMIN_VALID
                | Self::SEC2_PRESENT
                | Self::DMA_RETAINED)
            == 0
            && (self.gr_flags
                & (Self::PGRAPH_RESTORE_GATED
                    | Self::PGRAPH_RESTORE_ENABLED
                    | Self::PGRAPH_RESTORE_RESET_ENABLED))
                == 0
    }

    pub(crate) const fn wpr_unresolved(self) -> bool {
        self.flag(Self::WPR_UNRESOLVED)
    }

    pub(crate) fn set_wpr_unresolved(&mut self, value: bool) {
        self.set_flag(Self::WPR_UNRESOLVED, value);
    }

    /// True only when this driver acquired WPR1 and still owes its release.
    /// A locked WPR1 with a clean (or unowned) record is a foreign/pre-existing
    /// region that this driver must leave untouched.
    pub(crate) const fn wpr_owned(self) -> bool {
        self.flag(Self::WPR_OWNED)
    }

    pub(crate) fn set_wpr_owned(&mut self, value: bool) {
        self.set_flag(Self::WPR_OWNED, value);
    }

    /// True when the record was created without observing a completed POST, so
    /// a clear Devinit word at the successor does not prove a new reset.
    pub(crate) const fn requires_reset_evidence(self) -> bool {
        self.flag(Self::RESET_EVIDENCE_REQUIRED)
    }

    pub(crate) fn set_reset_evidence_required(&mut self, value: bool) {
        self.set_flag(Self::RESET_EVIDENCE_REQUIRED, value);
    }

    pub(crate) const fn dma_retained(self) -> bool {
        self.flag(Self::DMA_RETAINED)
    }

    pub(crate) fn set_dma_retained(&mut self, value: bool) {
        self.set_flag(Self::DMA_RETAINED, value);
    }

    /// Records or clears the complete WPR1 ownership obligation together so
    /// ownership and unresolved state can never drift apart.
    pub(crate) fn set_wpr_obligation(&mut self, owned: bool) {
        self.set_wpr_owned(owned);
        self.set_wpr_unresolved(owned);
        if !owned {
            self.set_wpr_has_gr_clients(false);
        }
    }

    pub(crate) const fn wpr_has_gr_clients(self) -> bool {
        self.gr_flags & Self::WPR_HAS_GR_CLIENTS != 0
    }

    pub(crate) fn set_wpr_has_gr_clients(&mut self, value: bool) {
        if value {
            self.gr_flags |= Self::WPR_HAS_GR_CLIENTS;
        } else {
            self.gr_flags &= !Self::WPR_HAS_GR_CLIENTS;
        }
    }

    pub(crate) const fn pgraph_restore_gated(self) -> bool {
        self.gr_flags & Self::PGRAPH_RESTORE_GATED != 0
    }

    pub(crate) fn set_pgraph_restore_gated(&mut self, value: bool) {
        if value {
            self.gr_flags = (self.gr_flags
                & !(Self::PGRAPH_RESTORE_ENABLED | Self::PGRAPH_RESTORE_RESET_ENABLED))
                | Self::PGRAPH_RESTORE_GATED;
        } else {
            self.gr_flags &= !Self::PGRAPH_RESTORE_GATED;
        }
    }

    pub(crate) const fn pgraph_restore_enabled(self) -> bool {
        self.gr_flags & Self::PGRAPH_RESTORE_ENABLED != 0
    }

    pub(crate) fn set_pgraph_restore_enabled(&mut self, value: bool) {
        if value {
            self.gr_flags = (self.gr_flags
                & !(Self::PGRAPH_RESTORE_GATED | Self::PGRAPH_RESTORE_RESET_ENABLED))
                | Self::PGRAPH_RESTORE_ENABLED;
        } else {
            self.gr_flags &= !Self::PGRAPH_RESTORE_ENABLED;
        }
    }

    pub(crate) const fn pgraph_restore_reset_enabled(self) -> bool {
        self.gr_flags & Self::PGRAPH_RESTORE_RESET_ENABLED != 0
    }

    pub(crate) fn set_pgraph_restore_reset_enabled(&mut self, value: bool) {
        if value {
            self.gr_flags = (self.gr_flags
                & !(Self::PGRAPH_RESTORE_GATED | Self::PGRAPH_RESTORE_ENABLED))
                | Self::PGRAPH_RESTORE_RESET_ENABLED;
        } else {
            self.gr_flags &= !Self::PGRAPH_RESTORE_RESET_ENABLED;
        }
    }

    pub(crate) const fn pmu_unresolved(self) -> bool {
        self.flag(Self::PMU_UNRESOLVED)
    }

    pub(crate) fn set_pmu_unresolved(&mut self, value: bool) {
        self.set_flag(Self::PMU_UNRESOLVED, value);
    }

    pub(crate) const fn pramin_restore(self) -> Option<u64> {
        if self.flag(Self::PRAMIN_VALID) {
            Some(self.pramin_restore)
        } else {
            None
        }
    }

    pub(crate) fn set_pramin_restore(&mut self, value: Option<u64>) {
        match value {
            Some(base) => {
                self.pramin_restore = base;
                self.set_flag(Self::PRAMIN_VALID, true);
            }
            None => {
                self.pramin_restore = 0;
                self.set_flag(Self::PRAMIN_VALID, false);
            }
        }
    }

    pub(crate) const fn has_sec2_state(self) -> bool {
        self.flag(Self::SEC2_PRESENT)
    }

    pub(crate) fn sec2_state(self) -> Option<nv_rs_core::gpu::gp106_sec2_run::State> {
        if !self.flag(Self::SEC2_PRESENT) {
            return None;
        }
        let mut st = nv_rs_core::gpu::gp106_sec2_run::State::new();
        st.submitted = self.flag(Self::SEC2_SUBMITTED);
        st.resources.running = self.flag(Self::SEC2_RUNNING);
        st.resources.mapped = self.flag(Self::SEC2_MAPPED);
        st.resources.pinned = self.flag(Self::SEC2_PINNED);
        st.resources.space = self.flag(Self::SEC2_SPACE);
        st.resources.instance = self.flag(Self::SEC2_INSTANCE);
        st.irq_restored = self.flag(Self::SEC2_IRQ_RESTORED);
        st.saved_irq = self
            .flag(Self::SEC2_HAS_SAVED_IRQ)
            .then_some(self.sec2_saved_irq);
        st.completion = self
            .flag(Self::SEC2_HAS_COMPLETION)
            .then_some(nv_rs_abi::NvStatus(self.sec2_completion));
        Some(st)
    }

    pub(crate) fn set_sec2_state(&mut self, state: Option<&nv_rs_core::gpu::gp106_sec2_run::State>) {
        self.flags &= !(Self::SEC2_PRESENT
            | Self::SEC2_SUBMITTED
            | Self::SEC2_RUNNING
            | Self::SEC2_MAPPED
            | Self::SEC2_PINNED
            | Self::SEC2_SPACE
            | Self::SEC2_INSTANCE
            | Self::SEC2_IRQ_RESTORED
            | Self::SEC2_HAS_SAVED_IRQ
            | Self::SEC2_HAS_COMPLETION);
        self.sec2_saved_irq = 0;
        self.sec2_completion = 0;
        if let Some(st) = state {
            self.set_flag(Self::SEC2_PRESENT, true);
            self.set_flag(Self::SEC2_SUBMITTED, st.submitted);
            self.set_flag(Self::SEC2_RUNNING, st.resources.running);
            self.set_flag(Self::SEC2_MAPPED, st.resources.mapped);
            self.set_flag(Self::SEC2_PINNED, st.resources.pinned);
            self.set_flag(Self::SEC2_SPACE, st.resources.space);
            self.set_flag(Self::SEC2_INSTANCE, st.resources.instance);
            self.set_flag(Self::SEC2_IRQ_RESTORED, st.irq_restored);
            if let Some(irq) = st.saved_irq {
                self.sec2_saved_irq = irq;
                self.set_flag(Self::SEC2_HAS_SAVED_IRQ, true);
            }
            if let Some(status) = st.completion {
                self.sec2_completion = status.0;
                self.set_flag(Self::SEC2_HAS_COMPLETION, true);
            }
        } else {
            self.sec2_root = 0;
        }
    }

    pub(crate) fn merge_from(&mut self, extra: Self) {
        if !self.has_sec2_state() && extra.has_sec2_state() {
            const SEC2_MASK: u16 = Gp104PmuI2cRecovery::SEC2_PRESENT
                | Gp104PmuI2cRecovery::SEC2_SUBMITTED
                | Gp104PmuI2cRecovery::SEC2_RUNNING
                | Gp104PmuI2cRecovery::SEC2_MAPPED
                | Gp104PmuI2cRecovery::SEC2_PINNED
                | Gp104PmuI2cRecovery::SEC2_SPACE
                | Gp104PmuI2cRecovery::SEC2_INSTANCE
                | Gp104PmuI2cRecovery::SEC2_IRQ_RESTORED
                | Gp104PmuI2cRecovery::SEC2_HAS_SAVED_IRQ
                | Gp104PmuI2cRecovery::SEC2_HAS_COMPLETION;
            self.flags = (self.flags & !SEC2_MASK) | (extra.flags & SEC2_MASK);
            self.sec2_saved_irq = extra.sec2_saved_irq;
            self.sec2_completion = extra.sec2_completion;
            self.sec2_root = extra.sec2_root;
        }
        self.flags |= extra.flags
            & (Self::WPR_UNRESOLVED
                | Self::WPR_OWNED
                | Self::PMU_UNRESOLVED
                | Self::RESET_EVIDENCE_REQUIRED
                | Self::DMA_RETAINED);
        self.gr_flags |= extra.gr_flags & Self::WPR_HAS_GR_CLIENTS;
        const PGRAPH_RESTORE_MASK: u8 = Gp104PmuI2cRecovery::PGRAPH_RESTORE_GATED
            | Gp104PmuI2cRecovery::PGRAPH_RESTORE_ENABLED
            | Gp104PmuI2cRecovery::PGRAPH_RESTORE_RESET_ENABLED;
        if (self.gr_flags & PGRAPH_RESTORE_MASK) == 0 {
            self.gr_flags |= extra.gr_flags & PGRAPH_RESTORE_MASK;
        }
        if !self.flag(Self::PRAMIN_VALID) && extra.flag(Self::PRAMIN_VALID) {
            self.pramin_restore = extra.pramin_restore;
            self.set_flag(Self::PRAMIN_VALID, true);
        }
    }

    #[inline(never)]
    fn write_into_slot(&self, dst: &mut Self) {
        dst.sec2_root = self.sec2_root;
        dst.pramin_restore = self.pramin_restore;
        dst.sec2_saved_irq = self.sec2_saved_irq;
        dst.sec2_completion = self.sec2_completion;
        dst.flags = self.flags;
        dst.gr_flags = self.gr_flags;
    }

    #[inline(never)]
    fn clear(&mut self) {
        self.sec2_root = 0;
        self.pramin_restore = 0;
        self.sec2_saved_irq = 0;
        self.sec2_completion = 0;
        self.flags = 0;
        self.gr_flags = 0;
    }
}

pub struct KernelGpu {
    // One base reference belongs to the PCI driver until removal's last action.
    lifetime: AtomicU32,
    pm: PmState,
    cleanup: Option<Cleanup>,
    pci: NonNull<c_void>,
    dma: Option<LinuxDma>,
    retained_devinit_dma: Cell<Option<LinuxDma>>,
    retained_unload_dma: Cell<Option<LinuxDma>>,
    devinit_progress: Cell<DevinitProgress>,
    gp104_owner_gen: u64,
    gp104_silicon_uuid: Cell<Option<[u8; 16]>>,
    gp104_slot_owned: Cell<bool>,
    gp104_reset_checked: Cell<bool>,
    // Last valid Devinit POST bit observed by this binding, captured before any
    // recovery state is created so retirement can require reset evidence.
    gp104_devinit_posted: Cell<Option<bool>>,
    gp104_pmu_i2c_recovery: Cell<Gp104PmuI2cRecovery>,
    boot: BootRegisters,
    device: u16,
    architecture: u32,
    implementation: u32,
    pci_identity: Option<PciIdentity>,
    pci_dsn: AtomicU64,
    // Only the actual operation mutex grants mutable access while leases live.
    // The opaque CPU graph contains no GpuLease back to its own containing GPU.
    software: UnsafeCell<Option<SoftwareOwner>>,
    // Retained stock GP100 HBMPLL coefficient (0 = no pending restore) so a failed
    // shutdown restore or unverified tune cannot drop the factory baseline across opens.
    gp100_hbm_baseline: AtomicU32,
    // A Tesla P4 open-loop clock restore that did not finish (`gp104_open_loop::Retained`: boot,
    // held and attempted words; all 0 = none), kept past the runtime worker so the next start
    // finishes it before it reads the clocks. Only the runtime worker of this GPU touches it.
    p4_clock_retained: [AtomicU32; 9],
    // Unrecovered legacy PCIe control baselines from a failed legacy BIF link-speed
    // cleanup (synchronized by `LegacyPcieRetentionGuard`), plus latched recovery identity
    // (PCIe DSN + 128-bit BAR0 silicon fuse UUID), monotonic binding generation, one-way
    // handoff flag, and an atomic flag when a retained slot's identity is not yet verified.
    legacy_pcie_pending: UnsafeCell<nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore>,
    legacy_pcie_owner_gen: u64,
    legacy_pcie_dsn: AtomicU64,
    legacy_pcie_silicon_uuid: UnsafeCell<[u8; 16]>,
    legacy_pcie_handed_off: AtomicBool,
    legacy_pcie_identity_unverified: AtomicBool,
    // Monotonic owner generation & verified 128-bit silicon fuse UUID for GV100
    // cross-rebind P0/VOLT recovery authority.
    gv100_owner_gen: u64,
    gv100_silicon_uuid: Cell<Option<[u8; 16]>>,
    gv100_slot_owned: Cell<bool>,
    // This binding observed a valid Devinit word proving a cold reset; keep the
    // fact until removal so a later UUID read cannot import superseded state.
    gv100_verified_cold_reset_seen: Cell<bool>,
    // Runtime close/reopen on this PCI binding can retry a failed HBM restore.
    retained_gv100_hbm: Cell<Option<nv_rs_core::gpu::hbm_clock::HbmCoeff>>,
    // Retained GV100 P0 baseline and/or pending PMU VOLT rollback when a session teardown
    // could not confirm full restoration, so a subsequent session or device removal can retry.
    retained_gv100_p0: Cell<Option<nv_rs_core::gpu::gv100_p0_boost::SavedP0State>>,
    retained_gv100_pmu_volt: Cell<Option<PendingPmuVoltRestore>>,
    retained_idle_pcie_gen: Cell<Option<nv_rs_core::gpu::pcie_bif::PcieSpeed>>,
}

/// Exact `nv_pm_action_t` values from 580.178.04 `rm_power_management` (`0x6ee4bd0`)
/// and `_nv000816rm`: `0 = HIBERNATE`, `1 = STANDBY`, `2 = RESUME`.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PmAction {
    Hibernate = 0,
    Standby = 1,
    Resume = 2,
}

impl PmAction {
    pub const fn from_u32(raw: u32) -> Option<Self> {
        match raw {
            0 => Some(Self::Hibernate),
            1 => Some(Self::Standby),
            2 => Some(Self::Resume),
            _ => None,
        }
    }
}

/// Bitflags in `PmState::flags`, matching 580.178.04 `NV_FLAG_SUSPENDED`,
/// `_nv000816rm` hibernate flag (`lVar8 + 0x1e0`), and `_nv000768rm` RTD3
/// runtime-suspended flag (`OBJGPU + 0x95b`).
pub const PM_FLAG_SUSPENDED: u32 = 1 << 0;
pub const PM_FLAG_HIBERNATED: u32 = 1 << 1;
pub const PM_FLAG_RUNTIME_SUSPENDED: u32 = 1 << 2;
pub const PM_FLAG_RUNTIME_ENGINES_SAVED: u32 = 1 << 3;
/// System resume failed before restoring hardware to D0 (device remained in D3hot);
/// preserves suspended state and `restart_runtime` intent so either a subsequent
/// system resume or a runtime PM wakeup retries power-on cleanly.
pub const PM_FLAG_RESUME_FAILED: u32 = 1 << 4;

/// Resume output flag bits returned to the Linux PCI PM adapter.
pub const PM_RESUME_FLAG_FROM_HIBERNATE: u32 = 1 << 0;
pub const PM_RESUME_FLAG_RESTART_RUNTIME: u32 = 1 << 1;
pub const PM_RESUME_FLAG_FROM_SYSTEM: u32 = 1 << 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SuspendDecision {
    /// Device is already suspended; `suspend_count` was incremented (nested S3/S4).
    Nested,
    /// Caller must notify modeset suspend, quiesce engines, and save PCI state.
    Perform,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResumeDecision {
    /// Device is not suspended; no-op.
    AlreadyRunning,
    /// Nested suspend depth decremented but still > 0; stay suspended.
    NestedRemaining,
    /// Caller must restore PCI state, restart engines if requested, finish resume, and notify modeset.
    Perform {
        from_hibernate: bool,
        restart_runtime: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuntimeSuspendDecision {
    Noop,
    Perform,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuntimeResumeDecision {
    Noop,
    Perform { restart_runtime: bool },
}

/// Per-GPU S3/S4 + RTD3 dynamic power management state machine.
pub struct PmState {
    flags: AtomicU32,
    suspend_count: AtomicU32,
    transitions: AtomicU32,
}

impl PmState {
    pub const fn new() -> Self {
        Self {
            flags: AtomicU32::new(0),
            suspend_count: AtomicU32::new(0),
            transitions: AtomicU32::new(0),
        }
    }

    /// Evaluates RTD3 preservation policy via `nv_rs_core::gpu::rtd3_pm::Rtd3PmController`
    /// and records the chosen `VramPreservationMode` in `flags[17:16]`
    /// (1 = SelfRefresh, 2 = EvacuateToSysmem).
    pub fn evaluate_rtd3_policy(&self, used_vram_bytes: u64, active_clients: u32) -> u32 {
        let mut ctrl = nv_rs_core::gpu::rtd3_pm::Rtd3PmController::new();
        let mode = match ctrl.evaluate_rtd3_entry(used_vram_bytes, active_clients) {
            Ok(_) => match ctrl.preservation_mode {
                nv_rs_core::gpu::rtd3_pm::VramPreservationMode::None => 0,
                nv_rs_core::gpu::rtd3_pm::VramPreservationMode::SelfRefresh => 1,
                nv_rs_core::gpu::rtd3_pm::VramPreservationMode::EvacuateToSysmem => 2,
            },
            Err(_) => 0,
        };
        let prev = self.flags.load(Ordering::Acquire);
        self.flags.store(
            (prev & !(0x3 << 16)) | ((mode & 0x3) << 16),
            Ordering::Release,
        );
        mode
    }

    pub fn flags(&self) -> u32 {
        self.flags.load(Ordering::Acquire)
    }

    pub fn is_suspended(&self) -> bool {
        self.flags() & PM_FLAG_SUSPENDED != 0
    }

    pub fn is_runtime_suspended(&self) -> bool {
        self.flags() & PM_FLAG_RUNTIME_SUSPENDED != 0
    }

    pub fn has_resume_failed(&self) -> bool {
        self.flags() & PM_FLAG_RESUME_FAILED != 0
    }

    pub fn suspend_count(&self) -> u32 {
        self.suspend_count.load(Ordering::Acquire)
    }

    pub fn transitions(&self) -> u32 {
        self.transitions.load(Ordering::Acquire)
    }

    /// Mirrors 580.178.04 `nvidia_suspend` (`nv.c:4499-4545`) and `_nv000816rm`.
    pub fn begin_suspend(
        &self,
        action: PmAction,
        runtime_was_active: bool,
    ) -> Result<SuspendDecision, i32> {
        if matches!(action, PmAction::Resume) {
            return Err(-22);
        }
        let cur = self.flags.load(Ordering::Acquire);
        if cur & PM_FLAG_SUSPENDED != 0 {
            if cur & PM_FLAG_RESUME_FAILED != 0 && self.suspend_count.load(Ordering::Acquire) == 0 {
                let mut next = cur & !PM_FLAG_RESUME_FAILED;
                if matches!(action, PmAction::Hibernate) {
                    next |= PM_FLAG_HIBERNATED;
                }
                if runtime_was_active {
                    next |= PM_FLAG_RUNTIME_ENGINES_SAVED;
                }
                self.flags.store(next, Ordering::Release);
                return Ok(SuspendDecision::Nested);
            }
            let incremented =
                self.suspend_count
                    .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_add(1));
            return match incremented {
                Ok(_) => Ok(SuspendDecision::Nested),
                Err(_) => Err(-75),
            };
        }
        let mut next = PM_FLAG_SUSPENDED;
        if matches!(action, PmAction::Hibernate) {
            next |= PM_FLAG_HIBERNATED;
        }
        if runtime_was_active || (cur & PM_FLAG_RUNTIME_ENGINES_SAVED != 0) {
            next |= PM_FLAG_RUNTIME_ENGINES_SAVED;
        }
        self.flags.store(next, Ordering::Release);
        Ok(SuspendDecision::Perform)
    }

    /// Rolls back a failed `begin_suspend`, matching `nv_pmops_suspend`/`nv_pmops_freeze`.
    pub fn rollback_suspend(&self) {
        self.flags.store(0, Ordering::Release);
        self.suspend_count.store(0, Ordering::Release);
    }

    /// Mirrors 580.178.04 `nvidia_resume` (`nv.c:4575-4594`) and `_nv000816rm`.
    pub fn begin_resume(&self) -> ResumeDecision {
        let cur = self.flags.load(Ordering::Acquire);
        if cur & PM_FLAG_SUSPENDED == 0 {
            return ResumeDecision::AlreadyRunning;
        }
        if self
            .suspend_count
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
            .is_ok()
        {
            return ResumeDecision::NestedRemaining;
        }
        ResumeDecision::Perform {
            from_hibernate: cur & PM_FLAG_HIBERNATED != 0,
            restart_runtime: cur & PM_FLAG_RUNTIME_ENGINES_SAVED != 0,
        }
    }

    pub fn finish_resume(&self) {
        self.flags.store(0, Ordering::Release);
        self.transitions.fetch_add(1, Ordering::AcqRel);
    }

    /// Records that a system resume failed before restoring hardware to D0 (leaving
    /// the GPU in D3hot). Keeps `PM_FLAG_SUSPENDED`, `PM_FLAG_HIBERNATED`, and
    /// `PM_FLAG_RUNTIME_ENGINES_SAVED` intact while setting `PM_FLAG_RESUME_FAILED`
    /// so either a subsequent system resume or a runtime PM wakeup retries power-on.
    pub fn fail_resume(&self) {
        let _ = self
            .flags
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                if cur & PM_FLAG_SUSPENDED != 0 {
                    Some(cur | PM_FLAG_RESUME_FAILED)
                } else {
                    None
                }
            });
    }

    /// Mirrors 580.178.04 `rm_transition_dynamic_power(enter=true)` (`0x6ee4ee0`)
    /// and `_nv000768rm`: returns `-EAGAIN` (`-11`) when active leases hold the GPU.
    pub fn runtime_suspend(
        &self,
        active_refs: u32,
        runtime_was_active: bool,
    ) -> Result<RuntimeSuspendDecision, i32> {
        let cur = self.flags.load(Ordering::Acquire);
        if cur & (PM_FLAG_SUSPENDED | PM_FLAG_RUNTIME_SUSPENDED) != 0 {
            return Ok(RuntimeSuspendDecision::Noop);
        }
        if active_refs > 1 {
            return Err(-11);
        }
        let mut next = cur | PM_FLAG_RUNTIME_SUSPENDED;
        if runtime_was_active {
            next |= PM_FLAG_RUNTIME_ENGINES_SAVED;
        }
        self.flags.store(next, Ordering::Release);
        Ok(RuntimeSuspendDecision::Perform)
    }

    /// Begins RTD3 dynamic runtime resume (`rm_transition_dynamic_power(enter=false)`).
    /// Preserves `PM_FLAG_RUNTIME_SUSPENDED` (or failed system-resume
    /// `PM_FLAG_SUSPENDED | PM_FLAG_RESUME_FAILED`) and `PM_FLAG_RUNTIME_ENGINES_SAVED`
    /// until [`Self::finish_runtime_resume`] commits the transition after PCI power-on
    /// and retained-DMA recovery succeed.
    pub fn begin_runtime_resume(&self) -> RuntimeResumeDecision {
        let cur = self.flags.load(Ordering::Acquire);
        let failed_sys_resume = cur & (PM_FLAG_SUSPENDED | PM_FLAG_RESUME_FAILED)
            == (PM_FLAG_SUSPENDED | PM_FLAG_RESUME_FAILED)
            && self.suspend_count.load(Ordering::Acquire) == 0;
        if !failed_sys_resume
            && (cur & PM_FLAG_SUSPENDED != 0 || cur & PM_FLAG_RUNTIME_SUSPENDED == 0)
        {
            return RuntimeResumeDecision::Noop;
        }
        let restart_runtime = cur & PM_FLAG_RUNTIME_ENGINES_SAVED != 0;
        RuntimeResumeDecision::Perform { restart_runtime }
    }

    /// Commits a runtime resume begun by [`Self::begin_runtime_resume`] after hardware
    /// power-on and retained-DMA recovery have succeeded.
    pub fn finish_runtime_resume(&self) {
        let suspend_count_zero = self.suspend_count.load(Ordering::Acquire) == 0;
        if self
            .flags
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                let normal_rtd3 =
                    cur & PM_FLAG_SUSPENDED == 0 && cur & PM_FLAG_RUNTIME_SUSPENDED != 0;
                let failed_sys_resume = suspend_count_zero
                    && cur & (PM_FLAG_SUSPENDED | PM_FLAG_RESUME_FAILED)
                        == (PM_FLAG_SUSPENDED | PM_FLAG_RESUME_FAILED);
                if normal_rtd3 || failed_sys_resume {
                    Some(0)
                } else {
                    None
                }
            })
            .is_ok()
        {
            self.transitions.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// Mirrors 580.178.04 `rm_transition_dynamic_power(enter=false)` (`0x6ee4ee0`).
    /// Commits the transition immediately; callers that can fail and leave the device
    /// in D3hot (such as retained-DMA recovery in `nv_rs_pmops_runtime_resume`) must
    /// use [`Self::begin_runtime_resume`] + [`Self::finish_runtime_resume`].
    pub fn runtime_resume(&self) -> RuntimeResumeDecision {
        let decision = self.begin_runtime_resume();
        if matches!(decision, RuntimeResumeDecision::Perform { .. }) {
            self.finish_runtime_resume();
        }
        decision
    }
}
/// Linear private per-device CPU graph. Finish releases the instance only AFTER
/// graph children and DMA have closed; failed phases retain the exact owner.
pub(crate) struct SoftwareOwner {
    pub allocation: NonNull<c_void>,
    pub operations: &'static SoftwareOperations,
}
pub(crate) struct SoftwareOperations {
    pub close_children: unsafe fn(NonNull<c_void>) -> Result<(), i32>,
    pub finish: unsafe fn(NonNull<c_void>) -> Result<(), i32>,
}
/// Internal OS-mapping facts, not permission to dereference the kernel address.
/// Actual accesses still go through the owning GPU's checked register backend.
pub struct Bar0Mapping {
    pub kernel_base: core::num::NonZeroU64,
    pub physical: u64,
    pub bytes: u64,
}
const MANAGED: u32 = 1 << 29;
const REMOVED: u32 = 1 << 30;
const CLOSED: u32 = 1 << 31;
const REFERENCES: u32 = MANAGED - 1;
#[derive(Clone, Copy)]
struct Cleanup {
    owner: *mut c_void,
    destroy: unsafe extern "C" fn(*mut c_void),
    retry: unsafe extern "C" fn(*mut c_void),
    operation: Option<Operation>,
}
#[derive(Clone, Copy)]
struct Operation {
    lock: unsafe extern "C" fn(*mut c_void) -> i32,
    unlock: unsafe extern "C" fn(*mut c_void),
}
/// Owns GPU storage lifetime, not hardware readiness or an operational GPU lock.
/// It intentionally is not Send/Sync. Leaking it retains storage/resources.
/// Final Drop runs in a live module context: active VFS/probe/removal callback
/// or a worker joined by module exit. !Send alone does not establish that rule.
pub struct GpuLease {
    raw: NonNull<KernelGpu>,
    pinned_module: bool,
}
impl GpuLease {
    /// # Safety
    /// The caller retains this exact same-GPU operation guard and does not
    /// expose or recursively borrow the software cell. The descriptor owns its
    /// allocation, retains failed cleanup, and contains no self-pinning lease.
    pub(crate) unsafe fn install_software(
        &self,
        guard: &mut LockedGpuRegisters,
        owner: SoftwareOwner,
    ) -> Result<(), (i32, SoftwareOwner)> {
        unsafe {
            if !guard.matches_gpu(self) {
                return Err((-19, owner));
            }
            let slot = &mut *(*self.raw.as_ptr()).software.get();
            if slot.is_some() {
                return Err((-17, owner));
            }
            *slot = Some(owner);
            Ok(())
        }
    }
    /// # Safety
    /// Same scoped-exclusive operation contract as install_software. The
    /// returned allocation is internal typed storage, never a UAPI pointer.
    pub(crate) unsafe fn software_allocation(
        &self,
        guard: &mut LockedGpuRegisters,
        operations: &'static SoftwareOperations,
    ) -> Result<NonNull<c_void>, i32> {
        unsafe {
            if !guard.matches_gpu(self) || self.removed() {
                return Err(-19);
            }
            let owner = (&*(*self.raw.as_ptr()).software.get()).as_ref().ok_or(-2)?;
            if !core::ptr::eq(owner.operations, operations) {
                return Err(-22);
            }
            Ok(owner.allocation)
        }
    }
    /// Exact retained storage identity, including probe generation. Two live
    /// leases prevent either allocation from being freed/reused. This grants
    /// no readiness and remains true for leases to the same retired owner.
    pub fn same_owner(&self, other: &Self) -> bool {
        self.raw == other.raw
    }
    /// Snapshot under the same operation guard used for initialization. This
    /// metadata does not retain a mapping after the GPU lease is dropped and
    /// must never be copied to a userspace control response.
    pub fn bar0_mapping(&self) -> Result<Bar0Mapping, i32> {
        if self.removed() {
            return Err(-19);
        }
        let (mut mapped, mut physical, mut bytes) = (0, 0, 0);
        let error = unsafe {
            nv_rs_pci_bar0_info(
                (*self.raw.as_ptr()).pci.as_ptr(),
                &mut mapped,
                &mut physical,
                &mut bytes,
            )
        };
        if error != 0 {
            return Err(error);
        }
        Ok(Bar0Mapping {
            kernel_base: core::num::NonZeroU64::new(mapped).ok_or(-19)?,
            physical,
            bytes,
        })
    }
    pub fn pci_identity(&self) -> Result<PciIdentity, i32> {
        if self.removed() {
            return Err(-19);
        }
        unsafe { (*self.raw.as_ptr()).pci_identity.ok_or(-95) }
    }
    pub fn boot(&self) -> Result<BootRegisters, i32> {
        if self.removed() {
            return Err(-19);
        }
        unsafe { Ok((*self.raw.as_ptr()).boot) }
    }
    /// Returns any retained GP100 HBMPLL baseline still awaiting verified restore.
    pub(crate) fn gp100_hbm_baseline(&self) -> Option<nv_rs_core::gpu::hbm_clock::HbmCoeff> {
        // SAFETY: `self` holds a live pinned lease to `KernelGpu` and reads an atomic field.
        let raw = unsafe { (*self.raw.as_ptr()).gp100_hbm_baseline.load(Ordering::Acquire) };
        (raw != 0).then_some(nv_rs_core::gpu::hbm_clock::HbmCoeff(raw))
    }
    /// A Tesla P4 open-loop clock restore that did not finish, kept by [`Self::retain_p4_clock`].
    pub(crate) fn p4_clock_retained(&self) -> Option<nv_rs_core::gpu::gp104_open_loop::Retained> {
        // SAFETY: `self` holds a live pinned lease to `KernelGpu` and reads atomic fields.
        let words = unsafe { &(*self.raw.as_ptr()).p4_clock_retained };
        let w: [u32; 9] = core::array::from_fn(|i| words[i].load(Ordering::Acquire));
        (w[0] != 0).then_some(nv_rs_core::gpu::gp104_open_loop::Retained {
            boot: [w[0], w[1], w[2]],
            held: [w[3], w[4], w[5]],
            attempted: [w[6], w[7], w[8]],
        })
    }
    /// Keeps `retained` (or, with `None`, forgets it) for the next runtime start of this GPU.
    pub(crate) fn retain_p4_clock(&self, retained: Option<nv_rs_core::gpu::gp104_open_loop::Retained>) {
        let w = retained.map_or([0; 9], |r| {
            let [b0, b1, b2] = r.boot;
            let [h0, h1, h2] = r.held;
            let [a0, a1, a2] = r.attempted;
            [b0, b1, b2, h0, h1, h2, a0, a1, a2]
        });
        // SAFETY: `self` holds a live pinned lease to `KernelGpu` and writes atomic fields.
        let words = unsafe { &(*self.raw.as_ptr()).p4_clock_retained };
        // Only this GPU's runtime worker reads or writes the record, so the order of the stores
        // does not matter to it.
        for (word, value) in words.iter().zip(w) {
            word.store(value, Ordering::Release);
        }
    }
    /// Releases a previously reserved (uncommitted) GP100 HBMPLL retention slot when no
    /// clock change was applied.
    pub(crate) fn release_unused_gp100_hbm_slot(&self) {
        // SAFETY: live pinned lease; `pci_identity`/`boot` are immutable, `gp100_hbm_baseline`/`pci_dsn` are atomic.
        unsafe {
            if (*self.raw.as_ptr())
                .gp100_hbm_baseline
                .load(Ordering::Acquire)
                != 0
            {
                return;
            }
            if let Some(id) = (*self.raw.as_ptr()).pci_identity {
                let dsn = (*self.raw.as_ptr()).pci_dsn.load(Ordering::Acquire);
                clear_retained_gp100_baseline(id, dsn, (*self.raw.as_ptr()).boot.boot0);
            }
        }
    }
    /// Records the stock GP100 HBMPLL baseline if no unrestored baseline is already retained.
    pub(crate) fn record_gp100_hbm_baseline(&self, coeff: nv_rs_core::gpu::hbm_clock::HbmCoeff) {
        if coeff.0 == 0 {
            return;
        }
        // SAFETY: live pinned lease; `pci_identity`/`boot` are immutable, `gp100_hbm_baseline`/`pci_dsn` are atomic.
        unsafe {
            let _ = (*self.raw.as_ptr()).gp100_hbm_baseline.compare_exchange(
                0,
                coeff.0,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
            if let Some(id) = (*self.raw.as_ptr()).pci_identity {
                let dsn = (*self.raw.as_ptr()).pci_dsn.load(Ordering::Acquire);
                let _ = retain_gp100_baseline_for_identity(id, dsn, (*self.raw.as_ptr()).boot.boot0, coeff.0);
            }
        }
    }
    /// Clears the retained GP100 HBMPLL baseline once hardware restore has been verified.
    pub(crate) fn clear_gp100_hbm_baseline(&self) {
        // SAFETY: live pinned lease; `pci_identity`/`boot` are immutable, `gp100_hbm_baseline`/`pci_dsn` are atomic.
        unsafe {
            (*self.raw.as_ptr())
                .gp100_hbm_baseline
                .store(0, Ordering::Release);
            if let Some(id) = (*self.raw.as_ptr()).pci_identity {
                let dsn = (*self.raw.as_ptr()).pci_dsn.load(Ordering::Acquire);
                clear_retained_gp100_baseline(id, dsn, (*self.raw.as_ptr()).boot.boot0);
            }
        }
    }
    /// Returns any unrecovered legacy PCIe control baselines persisted from an earlier failed open,
    /// distinguishing bridge-only identity uncertainty (`UnverifiedBridge`) from endpoint identity
    /// uncertainty (`UnverifiedEndpoint`).
    pub(crate) fn pending_legacy_pcie_restore(
        &self,
    ) -> Result<nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore, PendingLegacyPcieLoadError>
    {
        // SAFETY: `self.raw` is a live `KernelGpu` pinned for the duration of this lease.
        unsafe {
            let gpu = &*self.raw.as_ptr();
            match try_revalidate_legacy_pcie_identity(gpu) {
                LegacyPcieIdentityCheck::Verified => Ok(load_gpu_pending_legacy_pcie_restore(gpu)),
                LegacyPcieIdentityCheck::UnverifiedBridge => {
                    Err(PendingLegacyPcieLoadError::UnverifiedBridge(-5))
                }
                LegacyPcieIdentityCheck::UnverifiedEndpoint => {
                    Err(PendingLegacyPcieLoadError::UnverifiedEndpoint(-5))
                }
            }
        }
    }
    /// Returns this binding's monotonic legacy PCIe recovery owner generation.
    pub(crate) fn legacy_pcie_owner_gen(&self) -> u64 {
        // SAFETY: `self.raw` is a live `KernelGpu` pinned for the duration of this lease.
        unsafe { (*self.raw.as_ptr()).legacy_pcie_owner_gen }
    }
    /// Refreshes and returns this binding's physical endpoint identity `(dsn, silicon_uuid, boot0)`
    /// for retained baseline matching.
    pub(crate) fn legacy_pcie_endpoint_identity(&self) -> LegacyPcieIdentity {
        // SAFETY: `self.raw` is a live `KernelGpu` pinned for the duration of this lease.
        unsafe { refresh_legacy_pcie_identity(&*self.raw.as_ptr()) }
    }
    /// Reserves a module-lifetime legacy PCIe baseline retention slot and module pin BEFORE
    /// mutating hardware during an opt-in legacy PCIe link-speed override.
    ///
    /// Requires a verifiable physical die identity (nonzero PCIe DSN or readable 128-bit BAR0
    /// silicon fuse UUID) so a deferred rollback can never be pinned without a verifiable
    /// successor recovery path.
    ///
    /// Returns:
    /// - `Ok(true)` when a slot is reserved for this binding;
    /// - `Ok(false)` when the override should be safely skipped (handed off, unverifiable
    ///   identity, module pin refused, or table capacity exhausted);
    /// - `Err(-5)` when refreshing identity discovers unresolved retained recovery work, setting
    ///   `legacy_pcie_identity_unverified = true` so subsequent opens recheck and restore it.
    pub(crate) fn reserve_legacy_pcie_slot(&self) -> Result<bool, i32> {
        // SAFETY: `self.raw` is a live `KernelGpu` pinned for the duration of this lease.
        unsafe {
            let gpu = &*self.raw.as_ptr();
            if gpu.legacy_pcie_handed_off.load(Ordering::Acquire) {
                return Ok(false);
            }
            let Some(id) = gpu.pci_identity else {
                return Ok(false);
            };
            let ident = refresh_legacy_pcie_identity(gpu);
            reserve_legacy_pcie_slot_for_binding_with_hooks(
                id,
                ident,
                gpu.legacy_pcie_owner_gen,
                &gpu.legacy_pcie_identity_unverified,
                real_gv100_module_get,
                real_gv100_module_put,
            )
        }
    }
    /// Releases a previously reserved (uncommitted) legacy PCIe retention slot when the
    /// opt-in override completed cleanly with no pending restoration work.
    pub(crate) fn release_unused_legacy_pcie_slot(&self) {
        // SAFETY: `self.raw` is a live `KernelGpu` pinned for the duration of this lease.
        unsafe {
            let gpu = &*self.raw.as_ptr();
            if load_gpu_pending_legacy_pcie_restore(gpu).is_empty() {
                if let Some(id) = gpu.pci_identity {
                    release_unused_legacy_pcie_slot_for_identity(id, gpu.legacy_pcie_owner_gen);
                }
            }
        }
    }
    /// Persists unrecovered legacy PCIe control baselines without overwriting earlier saved baselines,
    /// and commits them into the pre-reserved module-lifetime retention slot when present.
    pub(crate) fn record_pending_legacy_pcie_restore(
        &self,
        pending: &nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore,
    ) {
        // SAFETY: `self.raw` is a live `KernelGpu` pinned for the duration of this lease.
        unsafe {
            let gpu = &*self.raw.as_ptr();
            if gpu.legacy_pcie_handed_off.load(Ordering::Acquire) {
                return;
            }
            let merged = merge_gpu_pending_legacy_pcie_restore(gpu, pending);
            if !merged.is_empty() {
                if let Some(id) = gpu.pci_identity {
                    let ident = latched_legacy_pcie_identity(gpu);
                    let _ = retain_legacy_pcie_restore_for_identity(
                        id,
                        ident,
                        gpu.legacy_pcie_owner_gen,
                        false,
                        &merged,
                    );
                }
            }
        }
    }
    /// Replaces the persisted legacy PCIe pending-restore state after a recovery attempt.
    pub(crate) fn set_pending_legacy_pcie_restore(
        &self,
        pending: &nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore,
    ) {
        // SAFETY: `self.raw` is a live `KernelGpu` pinned for the duration of this lease.
        unsafe {
            let gpu = &*self.raw.as_ptr();
            if gpu.legacy_pcie_handed_off.load(Ordering::Acquire) {
                return;
            }
            store_gpu_pending_legacy_pcie_restore(gpu, pending);
            if pending.is_empty() {
                if let Some(id) = gpu.pci_identity {
                    clear_retained_legacy_pcie_restore(id, gpu.legacy_pcie_owner_gen);
                }
            }
        }
    }
    #[cfg(all(test, feature = "host"))]
    pub(crate) unsafe fn set_legacy_pcie_unverified_for_test(&self) -> (Option<PciIdentity>, bool) {
        // SAFETY: caller guarantees exclusive test access to `self.raw`; field pointers avoid
        // creating a whole-object `&mut KernelGpu` alongside `&GpuLease`.
        unsafe {
            let raw = self.raw.as_ptr();
            let prev_unverified = (*raw)
                .legacy_pcie_identity_unverified
                .swap(true, Ordering::AcqRel);
            let prev_id = ptr::replace(ptr::addr_of_mut!((*raw).pci_identity), None);
            (prev_id, prev_unverified)
        }
    }
    #[cfg(all(test, feature = "host"))]
    pub(crate) unsafe fn restore_legacy_pcie_identity_for_test(
        &self,
        saved: (Option<PciIdentity>, bool),
    ) {
        // SAFETY: caller guarantees exclusive test access to `self.raw`; field pointers avoid
        // creating a whole-object `&mut KernelGpu` alongside `&GpuLease`.
        unsafe {
            let raw = self.raw.as_ptr();
            ptr::write(ptr::addr_of_mut!((*raw).pci_identity), saved.0);
            (*raw)
                .legacy_pcie_identity_unverified
                .store(saved.1, Ordering::Release);
        }
    }
    #[cfg(all(test, feature = "host"))]
    pub(crate) unsafe fn set_legacy_pcie_rebind_state_for_test(
        &self,
        id: Option<PciIdentity>,
        dsn: u64,
        unverified: bool,
    ) -> (Option<PciIdentity>, u64, bool) {
        // SAFETY: caller guarantees exclusive test access to `self.raw`; field pointers avoid
        // creating a whole-object `&mut KernelGpu` alongside `&GpuLease`.
        unsafe {
            let raw = self.raw.as_ptr();
            let prev_id = ptr::replace(ptr::addr_of_mut!((*raw).pci_identity), id);
            let prev_dsn = (*raw).legacy_pcie_dsn.swap(dsn, Ordering::AcqRel);
            let prev_unverified = (*raw)
                .legacy_pcie_identity_unverified
                .swap(unverified, Ordering::AcqRel);
            (prev_id, prev_dsn, prev_unverified)
        }
    }
    #[cfg(all(test, feature = "host"))]
    pub(crate) fn seed_unowned_legacy_pcie_slot_for_test(
        id: PciIdentity,
        ident: LegacyPcieIdentity,
        pending: &nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore,
    ) -> bool {
        fn noop_get() -> bool {
            true
        }
        fn noop_put() {}
        retain_legacy_pcie_restore_with_hooks(id, ident, 1, true, pending, noop_get, noop_put)
    }
    #[cfg(all(test, feature = "host"))]
    pub(crate) fn clear_all_retained_legacy_pcie_for_test() {
        let _guard = LegacyPcieRetentionGuard::lock();
        // SAFETY: `LegacyPcieRetentionGuard` serializes access to `RETAINED_LEGACY_PCIE_RESTORE`.
        let slots = unsafe { &mut *RETAINED_LEGACY_PCIE_RESTORE.0.get() };
        for slot in slots.iter_mut() {
            let _ = retire_retained_legacy_pcie_slot(slot);
        }
    }
    /// # Safety
    /// storage is pinned until its installed cleanup callback destroys it.
    /// Caller serializes first lookup with PCI removal/close, or holds another
    /// lease. No whole-object &mut reference may coexist with active leases.
    /// Caller executes in an active module context (file/probe/removal, or an
    /// exit-joined worker); release of the final module reference occurs there.
    pub unsafe fn acquire_pinned(storage: *mut KernelGpu) -> Result<Self, i32> {
        unsafe {
            if !valid(storage) {
                return Err(-22);
            }
            let pin_module = !nv_rs_is_runtime_kthread();
            if pin_module && !nv_rs_gpu_module_get() {
                return Err(-19);
            }
            let counter = &*ptr::addr_of!((*storage).lifetime);
            let acquired = counter.try_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                if state & (REMOVED | CLOSED) != 0
                    || state & REFERENCES == 0
                    || state & REFERENCES == REFERENCES
                    || state & MANAGED == 0
                {
                    None
                } else {
                    Some(state + 1)
                }
            });
            if let Err(state) = acquired {
                if pin_module {
                    nv_rs_gpu_module_put();
                }
                return Err(
                    if state & (REMOVED | CLOSED) != 0 || state & REFERENCES == 0 {
                        -19
                    } else if state & REFERENCES == REFERENCES {
                        -75
                    } else {
                        -95
                    },
                );
            }
            Ok(Self {
                raw: NonNull::new_unchecked(storage),
                pinned_module: pin_module,
            })
        }
    }
    pub fn try_clone(&self) -> Result<Self, i32> {
        unsafe { Self::acquire_pinned(self.raw.as_ptr()) }
    }
    pub fn hardware_ready(&self) -> bool {
        unsafe {
            let p = self.raw.as_ptr();
            (&*ptr::addr_of!((*p).lifetime)).load(Ordering::Acquire) & (REMOVED | CLOSED) == 0
                && (*p).hardware_ready()
        }
    }
    pub fn matches_pci(&self, pci: *mut c_void) -> bool {
        self.pci_token() == pci
    }
    pub(crate) fn pci_token(&self) -> *mut c_void {
        unsafe { (*self.raw.as_ptr()).pci.as_ptr() }
    }
    pub(crate) fn matches_storage(&self, storage: *mut KernelGpu) -> bool {
        self.raw.as_ptr() == storage
    }
    /// Acquire adapter power before entering the RM thread and API phases.
    /// # Safety
    /// The caller holds the device-open gate. Removal joins that gate before
    /// disabling PCI access. The lease pins the PCI owner through power put.
    pub(crate) unsafe fn with_open_power<R>(&self, body: impl FnOnce() -> R) -> Result<R, i32> {
        unsafe {
            self.identity()?;
            let _power = PowerReference::acquire((*self.raw.as_ptr()).pci)?;
            self.identity()?;
            Ok(body())
        }
    }
    /// Immutable boot-derived architecture/implementation admitted at probe.
    /// GV100 uses raw0x14, not RM control-architecture0x140. This does not prove
    /// PF/VF runtime selection, actual HAL factory construction, or readiness.
    pub fn identity(&self) -> Result<(u32, u32), i32> {
        if self.removed() {
            return Err(-19);
        }
        unsafe {
            let gpu = self.raw.as_ptr();
            Ok(((*gpu).architecture, (*gpu).implementation))
        }
    }
    pub(crate) fn device(&self) -> Result<u16, i32> {
        if self.removed() {
            return Err(-19);
        }
        Ok(unsafe { (*self.raw.as_ptr()).device })
    }
    fn removed(&self) -> bool {
        // SAFETY: `gpu` is a valid live `KernelGpu` pointer; access follows the lease/retention lock discipline.
        unsafe {
            (&*ptr::addr_of!((*self.raw.as_ptr()).lifetime)).load(Ordering::Acquire)
                & (REMOVED | CLOSED)
                != 0
        }
    }
    pub(crate) fn gp104_pmu_i2c_recovery(&self) -> Gp104PmuI2cRecovery {
        let _guard = Gp104RetentionGuard::lock();
        // SAFETY: `gpu` is a valid live `KernelGpu` pointer; access follows the lease/retention lock discipline.
        unsafe { (*self.raw.as_ptr()).gp104_pmu_i2c_recovery.get() }
    }
    pub(crate) fn has_gp104_recovery_or_waiting(&self) -> bool {
        // SAFETY: `self.raw` points to a valid live `KernelGpu` whose `boot` fields are immutable after prepare.
        let boot0 = unsafe { (*self.raw.as_ptr()).boot.boot0 };
        if !is_gp10x_pmu_i2c_boot0(boot0) {
            return false;
        }
        let (local_pending, owner_gen) = {
            let _guard = Gp104RetentionGuard::lock();
            // SAFETY: `gpu` is a valid live `KernelGpu` pointer; access follows the lease/retention lock discipline.
            unsafe {
                let gpu = &*self.raw.as_ptr();
                (
                    !gpu.gp104_pmu_i2c_recovery.get().is_clean(),
                    gpu.gp104_owner_gen,
                )
            }
        };
        local_pending || has_any_other_or_waiting_gp104_recovery(owner_gen)
    }
    pub(crate) fn retain_gp104_pmu_i2c_recovery(&self, extra: Gp104PmuI2cRecovery) {
        if extra.is_clean() {
            return;
        }
        let gpu = self.raw.as_ptr();
        let need_reserve = {
            let _guard = Gp104RetentionGuard::lock();
            // SAFETY: caller holds `RETAINED_GP104_LOCK` via `_guard` and `gpu` is live for `&self`.
            let (slot_owned, owner_gen, mut rec) = unsafe {
                (
                    (*gpu).gp104_slot_owned.get(),
                    (*gpu).gp104_owner_gen,
                    (*gpu).gp104_pmu_i2c_recovery.get(),
                )
            };
            rec.merge_from(extra);
            if unsafe { (*gpu).gp104_devinit_posted.get() } != Some(true) {
                rec.set_reset_evidence_required(true);
            }
            // SAFETY: caller holds `RETAINED_GP104_LOCK` via `_guard` and `gpu` is live for `&self`.
            unsafe { (*gpu).gp104_pmu_i2c_recovery.set(rec) };
            if slot_owned {
                update_gp104_recovery_for_owner_locked(owner_gen, rec);
                false
            } else {
                true
            }
        };
        if need_reserve {
            // SAFETY: `gpu` is a valid live `KernelGpu` pointer owned by this lease/register guard.
            let uuid = unsafe { read_or_cached_gp104_silicon_uuid(gpu) };
            if let Some(u) = uuid {
                // SAFETY: `gpu.boot.boot0` and `gpu.gp104_owner_gen` are immutable for the live lease.
                let (boot0, owner_gen) = unsafe { ((*gpu).boot.boot0, (*gpu).gp104_owner_gen) };
                let (ok, waiting) = reserve_gp104_recovery_slot_for_owner(u, boot0, owner_gen);
                if ok {
                    let _guard = Gp104RetentionGuard::lock();
                    // SAFETY: caller holds `RETAINED_GP104_LOCK` via `_guard` and `gpu` is live for `&self`.
                    let mut rec = unsafe {
                        (*gpu).gp104_slot_owned.set(true);
                        (*gpu).gp104_pmu_i2c_recovery.get()
                    };
                    if let Some(prev) = waiting {
                        rec.merge_from(prev);
                        // SAFETY: caller holds `RETAINED_GP104_LOCK` via `_guard` and `gpu` is live for `&self`.
                        unsafe { (*gpu).gp104_pmu_i2c_recovery.set(rec) };
                    }
                    update_gp104_recovery_for_owner_locked(owner_gen, rec);
                }
            }
        }
    }
    pub(crate) fn release_gp104_recovery_if_clean(&self) {
        let gpu = self.raw.as_ptr();
        let need_put = {
            let _guard = Gp104RetentionGuard::lock();
            // SAFETY: caller holds `RETAINED_GP104_LOCK` via `_guard` and `gpu` is live for `&self`.
            let (is_clean, was_owned, owner_gen) = unsafe {
                (
                    (*gpu).gp104_pmu_i2c_recovery.get().is_clean(),
                    (*gpu).gp104_slot_owned.get(),
                    (*gpu).gp104_owner_gen,
                )
            };
            if !is_clean || !was_owned {
                return;
            }
            // SAFETY: caller holds `RETAINED_GP104_LOCK` via `_guard` and `gpu` is live for `&self`.
            unsafe { (*gpu).gp104_slot_owned.set(false) };
            release_clean_gp104_slot_locked(owner_gen)
        };
        if need_put {
            // SAFETY: balances the module refcount taken when the GP104 recovery slot was pinned.
            unsafe { nv_rs_gpu_module_put() };
        }
    }
    /// Acquire an owned process-context register backend. The GPU cleanup
    /// owner retains its PCI lease until this cloned GPU/module lease drains.
    /// This does not establish engine readiness or acquire a HAL operation lock.
    ///
    /// # Safety
    /// Caller selects the actual physical HAL and holds its operation/access
    /// policy lock for subsequent register sequences. Register writes must be
    /// valid for actual GPU initialization/mapping/IRQ state; this guard grants
    /// lifetime only. Removal must quiesce engines/IRQs before owner teardown.
    /// Preserve an active module execution context through final guard Drop,
    /// exactly as required for the underlying GpuLease.
    pub unsafe fn register_io(&self) -> Result<GpuRegisters, i32> {
        let gpu = self.try_clone()?;
        Ok(GpuRegisters { gpu })
    }
    /// Acquire this owner's process-context sequence mutex and an owned GPU
    /// lease. Removal blocks new acquisitions, then drains this mutex before
    /// marking PCI removed. Recursive acquisition on the same task is forbidden.
    ///
    /// # Safety
    /// Same actual HAL/access-policy and module-context requirements as
    /// register_io. The mutex serializes this owner's operations only; it is
    /// not the original RM global/multi-GPU lock hierarchy or a readiness token.
    /// Must run in sleepable context, with no spinlock or RCU read-side section.
    /// Drop must occur on the acquiring task. Registry/operation/PCI lock order
    /// must be consistent; do not acquire a removal-held registry lock inside.
    pub unsafe fn lock_register_io(&self) -> Result<LockedGpuRegisters, i32> {
        unsafe {
            let registers = self.register_io()?;
            let cleanup = (*registers.gpu.raw.as_ptr()).cleanup.ok_or(-95)?;
            let operation = cleanup.operation.ok_or(-95)?;
            let status = (operation.lock)(cleanup.owner);
            if status != 0 {
                return Err(status);
            }
            // Acquisition may have slept while removal marked GPU removed.
            if registers.gpu.removed() {
                (operation.unlock)(cleanup.owner);
                return Err(-19);
            }
            Ok(LockedGpuRegisters {
                registers,
                owner: cleanup.owner,
                unlock: operation.unlock,
            })
        }
    }
}

pub struct LockedGpuRegisters {
    registers: GpuRegisters,
    owner: *mut c_void,
    unlock: unsafe extern "C" fn(*mut c_void),
}
struct PowerReference(NonNull<c_void>);
impl PowerReference {
    unsafe fn acquire(pci: NonNull<c_void>) -> Result<Self, i32> {
        unsafe {
            let status = nv_rs_pci_power_get(pci.as_ptr());
            if status != 0 {
                return Err(status);
            }
            Ok(Self(pci))
        }
    }
}
impl Drop for PowerReference {
    fn drop(&mut self) {
        unsafe { nv_rs_pci_power_put(self.0.as_ptr()) };
    }
}

impl LockedGpuRegisters {
    /// Execute a sleepable adapter operation under a temporary PCI runtime
    /// power reference. The reference is always released before unlocking.
    /// # Safety
    /// The caller has admitted this device for PCI runtime resume. Hardware
    /// callbacks must not reacquire this operation mutex. This does not
    /// establish GPU engine readiness or implement the RM power policy.
    pub unsafe fn with_power<R>(
        &mut self,
        operation: impl FnOnce(&mut Self) -> R,
    ) -> Result<R, i32> {
        unsafe {
            self.registers.gpu.identity()?;
            let pci = (*self.registers.gpu.raw.as_ptr()).pci;
            let _power = PowerReference::acquire(pci)?;
            self.registers.gpu.identity()?;
            Ok(operation(self))
        }
    }

    /// Exact retained owner identity only; this grants no hardware readiness.
    pub fn matches_gpu(&self, gpu: &GpuLease) -> bool {
        self.registers.gpu.same_owner(gpu)
    }
    pub(crate) fn pci_token(&self) -> *mut c_void {
        self.registers.gpu.pci_token()
    }
    pub(crate) fn refresh_gp100_hbm_baseline(&self) -> Result<Option<nv_rs_core::gpu::hbm_clock::HbmCoeff>, i32> {
        let lease = &self.registers.gpu;
        // SAFETY: `lease` keeps `KernelGpu` alive; only probe-immutable/atomic fields are read.
        let gpu = unsafe { lease.raw.as_ref() };
        if let Some(id) = gpu.pci_identity {
            let dsn = gpu.read_pci_dsn();
            if gpu.gp100_hbm_baseline.load(Ordering::Acquire) != 0 {
                let cached = gpu.pci_dsn.load(Ordering::Acquire);
                if dsn == 0 || (cached != 0 && dsn != cached) {
                    return Err(-11);
                }
                if cached == 0 {
                    gpu.pci_dsn.store(dsn, Ordering::Release);
                }
            } else {
                let baseline = load_retained_gp100_baseline_verified(id, dsn, gpu.boot.boot0)?;
                if dsn != 0 { gpu.pci_dsn.store(dsn, Ordering::Release); }
                if baseline != 0 { gpu.gp100_hbm_baseline.store(baseline, Ordering::Release); }
            }
        }
        Ok(lease.gp100_hbm_baseline())
    }
    pub(crate) fn reserve_gp100_hbm_slot(&self) -> bool {
        // SAFETY: `self.registers.gpu` keeps `KernelGpu` alive; only immutable/atomic fields are read.
        let gpu = unsafe { self.registers.gpu.raw.as_ref() };
        let Some(id) = gpu.pci_identity else { return false };
        let dsn = gpu.read_pci_dsn();
        if dsn == 0 {
            return false;
        }
        gpu.pci_dsn.store(dsn, Ordering::Release);
        reserve_gp100_baseline_slot(id, dsn, gpu.boot.boot0)
    }
    #[cfg(not(nv_rs_edu_guest))]
    pub(crate) fn device_id(&self) -> Result<u16, i32> {
        self.registers.gpu.device()
    }
    pub(crate) fn devinit_progress(&self) -> &Cell<DevinitProgress> {
        unsafe { &(*self.registers.gpu.raw.as_ptr()).devinit_progress }
    }
    /// Whether a system or a runtime suspend has begun. Stock skips the PreOS start only for GC6 entry
    /// (GPU+69e4 = 1, 5e6ece) and does start it for standby and hibernate: stock divergence SD-141.
    #[cfg(not(nv_rs_edu_guest))]
    pub(crate) fn suspending(&self) -> bool {
        // SAFETY: the lease behind this guard keeps the GPU alive, and `pm` is only read.
        let pm = unsafe { &*ptr::addr_of!((*self.registers.gpu.raw.as_ptr()).pm) };
        pm.is_suspended() || pm.is_runtime_suspended()
    }
    pub(crate) fn has_retained_dma_capacity(&self) -> bool {
        let gpu = self.registers.gpu.raw.as_ptr();
        // SAFETY: `gpu` is a valid live `KernelGpu` pointer owned by this locked register guard.
        unsafe {
            let devinit = (*gpu).retained_devinit_dma.take();
            let has_devinit = devinit.is_none();
            (*gpu).retained_devinit_dma.set(devinit);
            if has_devinit {
                return true;
            }
            let unload = (*gpu).retained_unload_dma.take();
            let has_unload = unload.is_none();
            (*gpu).retained_unload_dma.set(unload);
            has_unload
        }
    }
    pub(crate) fn retain_devinit_dma(&mut self, dma: LinuxDma) {
        // SAFETY: `gpu` is a valid live `KernelGpu` pointer owned by this locked register guard.
        unsafe {
            let gpu = self.registers.gpu.raw.as_ptr();
            let prev = (*gpu).retained_devinit_dma.take();
            if prev.is_some() {
                (*gpu).retained_devinit_dma.set(prev);
                let prev_unload = (*gpu).retained_unload_dma.take();
                if prev_unload.is_some() {
                    (*gpu).retained_unload_dma.set(prev_unload);
                    // Preserve any unexpected third DMA context rather than calling Drop,
                    // which would leave its allocations unrecoverable.
                    core::mem::forget(dma);
                } else {
                    (*gpu).retained_unload_dma.set(Some(dma));
                }
            } else {
                (*gpu).retained_devinit_dma.set(Some(dma));
            }
            (*gpu).devinit_progress.set(DevinitProgress::DmaRetained);
            nv_rs_pci_retain_devinit_dma((*gpu).pci.as_ptr());
            let _guard = Gp104RetentionGuard::lock();
            let mut rec = (*gpu).gp104_pmu_i2c_recovery.get();
            rec.set_dma_retained(true);
            if (*gpu).gp104_devinit_posted.get() != Some(true) {
                rec.set_reset_evidence_required(true);
            }
            (*gpu).gp104_pmu_i2c_recovery.set(rec);
            if (*gpu).gp104_slot_owned.get() {
                update_gp104_recovery_for_owner_locked((*gpu).gp104_owner_gen, rec);
            }
        }
    }
    pub(crate) fn release_gp104_recovery_if_clean(&self) {
        self.registers.gpu.release_gp104_recovery_if_clean();
    }
    /// Runs `run` with a bus-master-capable cold-POST `LinuxDma` handle while enforcing
    /// retained-DMA capacity, optional GP104/GP106 recovery-slot reservation before DMA
    /// publication, clean-exit slot release, and durable DMA retention on incomplete teardown.
    pub(crate) fn with_gp104_cold_post_dma<F>(
        &mut self,
        track_recovery: bool,
        run: F,
    ) -> ColdPostDmaExit
    where
        F: FnOnce(&mut Self, &mut LinuxDma) -> Result<(), i32>,
    {
        if !self.has_retained_dma_capacity() {
            return ColdPostDmaExit::Precondition(-16);
        }
        if track_recovery {
            if let Err(err) = self.reserve_gp104_recovery_slot() {
                return ColdPostDmaExit::Precondition(err);
            }
        }
        let pci = self.registers.gpu.pci_token();
        // SAFETY: `pci` is derived from `self.registers.gpu`, a live bus-master-capable PCI token owned by `self`.
        let mut dma = match unsafe { LinuxDma::from_owned_pci(pci, 32) } {
            Ok(dma) => dma,
            Err(error) => {
                if track_recovery {
                    self.release_gp104_recovery_if_clean();
                }
                return ColdPostDmaExit::Precondition(error.0);
            }
        };
        let prev_progress = self.devinit_progress().get();
        if prev_progress == DevinitProgress::DmaRetained {
            self.devinit_progress().set(DevinitProgress::Idle);
        }
        let result = run(self, &mut dma);
        let attempt_retained = self.devinit_progress().get() == DevinitProgress::DmaRetained;
        if prev_progress == DevinitProgress::DmaRetained {
            self.devinit_progress().set(DevinitProgress::DmaRetained);
        }
        if !attempt_retained && dma.close_in_place().is_ok() {
            if result.is_ok() {
                self.record_gp104_devinit_posted(true);
            }
            if track_recovery {
                self.release_gp104_recovery_if_clean();
            }
            return ColdPostDmaExit::Completed(result);
        }
        self.retain_devinit_dma(dma);
        ColdPostDmaExit::Retained
    }
    #[cfg(test)]
    pub(crate) fn gp104_slot_owned(&self) -> bool {
        let _guard = Gp104RetentionGuard::lock();
        // SAFETY: `gpu` is a valid live `KernelGpu` pointer; access follows the lease/retention lock discipline.
        unsafe { (*self.registers.gpu.raw.as_ptr()).gp104_slot_owned.get() }
    }
    #[cfg(test)]
    pub(crate) fn gp104_reset_checked(&self) -> bool {
        // SAFETY: `gpu` is a valid live `KernelGpu` pointer owned by this locked register guard.
        unsafe { (*self.registers.gpu.raw.as_ptr()).gp104_reset_checked.get() }
    }
    pub(crate) fn gp104_pmu_i2c_recovery(&self) -> Gp104PmuI2cRecovery {
        let _guard = Gp104RetentionGuard::lock();
        // SAFETY: `gpu` is a valid live `KernelGpu` pointer; access follows the lease/retention lock discipline.
        unsafe { (*self.registers.gpu.raw.as_ptr()).gp104_pmu_i2c_recovery.get() }
    }
    /// Record a successful cold POST as the current POST observation. Existing
    /// recovery records keep their own evidence flag; only obligations created
    /// after this observation use the refreshed posted baseline.
    pub(crate) fn record_gp104_devinit_posted(&self, posted: bool) {
        let gpu = self.registers.gpu.raw.as_ptr();
        // SAFETY: `gpu` is a valid live `KernelGpu` pointer; access follows the lease/retention lock discipline.
        unsafe { (*gpu).gp104_devinit_posted.set(Some(posted)) }
    }
    pub(crate) fn set_gp104_pmu_i2c_recovery(&self, rec: Gp104PmuI2cRecovery) {
        let gpu = self.registers.gpu.raw.as_ptr();
        // If this binding has not observed Devinit yet, capture its current
        // POST state before latching any recovery obligation.
        // SAFETY: `gpu` is a valid live `KernelGpu` pointer; access follows the lease/retention lock discipline.
        unsafe {
            if (*gpu).gp104_devinit_posted.get().is_none()
                && let Some(devinit_word) = read_verified_devinit_word((*gpu).pci.as_ptr())
            {
                (*gpu).gp104_devinit_posted.set(Some(
                    devinit_word & nv_rs_core::gpu::vbios_devinit::DEVINIT_COMPLETED_BIT != 0,
                ));
            }
        }
        let _guard = Gp104RetentionGuard::lock();
        // SAFETY: `gpu` is a valid live `KernelGpu` pointer; access follows the lease/retention lock discipline.
        unsafe {
            let mut rec = rec;
            if rec.is_clean() {
                rec.set_reset_evidence_required(false);
                rec.set_wpr_has_gr_clients(false);
            } else if (*gpu).gp104_devinit_posted.get() != Some(true) {
                // Recording work without having observed POST complete cannot be
                // retired later by the same clear Devinit level.
                rec.set_reset_evidence_required(true);
            }
            (*gpu).gp104_pmu_i2c_recovery.set(rec);
            if (*gpu).gp104_slot_owned.get() {
                update_gp104_recovery_for_owner_locked((*gpu).gp104_owner_gen, rec);
            }
        }
    }
    pub(crate) fn reserve_gp104_recovery_slot(&mut self) -> Result<bool, i32> {
        let gpu = self.registers.gpu.raw.as_ptr();
        {
            let _guard = Gp104RetentionGuard::lock();
            // SAFETY: `gpu` is a valid live `KernelGpu` pointer; access follows the lease/retention lock discipline.
            if unsafe { (*gpu).gp104_slot_owned.get() } {
                return Ok(false);
            }
        }
        // SAFETY: `gpu` is a valid live `KernelGpu` pointer owned by this lease/register guard.
        let boot0 = unsafe { (*gpu).boot.boot0 };
        let owner_gen = unsafe { (*gpu).gp104_owner_gen };
        let Some(uuid) = (unsafe { read_or_cached_gp104_silicon_uuid(gpu) }) else {
            return Err(-5);
        };
        let (ok, waiting) = reserve_gp104_recovery_slot_for_owner(uuid, boot0, owner_gen);
        if !ok {
            return Err(-16);
        }
        let _guard = Gp104RetentionGuard::lock();
        // SAFETY: `gpu` is a valid live `KernelGpu` pointer; access follows the lease/retention lock discipline.
        let imported = unsafe {
            (*gpu).gp104_slot_owned.set(true);
            let mut rec = (*gpu).gp104_pmu_i2c_recovery.get();
            let imported = waiting.as_ref().is_some_and(|prev| !prev.is_clean());
            if let Some(prev) = waiting {
                rec.merge_from(prev);
                (*gpu).gp104_pmu_i2c_recovery.set(rec);
            }
            update_gp104_recovery_for_owner_locked(owner_gen, rec);
            imported
        };
        Ok(imported)
    }
    pub(crate) fn gp104_slot_busy_for_same_die(&self) -> bool {
        let gpu = self.registers.gpu.raw.as_ptr();
        // SAFETY: `gpu` is a valid live `KernelGpu` pointer owned by this lease/register guard.
        let boot0 = unsafe { (*gpu).boot.boot0 };
        let owner_gen = unsafe { (*gpu).gp104_owner_gen };
        let Some(uuid) = (unsafe { read_or_cached_gp104_silicon_uuid(gpu) }) else {
            return false;
        };
        has_other_reserved_gp104_recovery(uuid, boot0, owner_gen)
    }
    fn read_and_record_gp104_devinit_if_unchecked(&self) -> Result<Option<u32>, i32> {
        let gpu = self.registers.gpu.raw.as_ptr();
        // SAFETY: `gpu` is a valid live `KernelGpu` pointer owned by this active `LockedGpuRegisters`.
        if unsafe { (*gpu).gp104_reset_checked.get() } {
            return Ok(None);
        }
        // SAFETY: `(*gpu).pci` is a valid live PCI token owned by this active `LockedGpuRegisters`.
        let Some(devinit_word) = (unsafe { read_verified_devinit_word((*gpu).pci.as_ptr()) }) else {
            return Err(-5);
        };
        self.record_gp104_devinit_posted(
            devinit_word & nv_rs_core::gpu::vbios_devinit::DEVINIT_COMPLETED_BIT != 0,
        );
        Ok(Some(devinit_word))
    }

    /// Verifies cold-reset status (before any legacy programming runs) and claims any
    /// waiting GP104 recovery record belonging to this die, or blocks with `-EBUSY` (`-16`)
    /// while a removed-but-still-referenced owner still holds an active reservation on the
    /// same die. Distinguishes an unreadable silicon UUID or Devinit status (`Err(-5)`) from
    /// a confirmed non-match (`Ok(())`).
    pub(crate) fn check_or_claim_gp104_recovery(&mut self) -> Result<(), i32> {
        let gpu = self.registers.gpu.raw.as_ptr();
        // SAFETY: `gpu` is a valid live `KernelGpu` pointer; access follows the lease/retention lock discipline.
        let boot0 = unsafe { (*gpu).boot.boot0 };
        if !is_gp10x_pmu_i2c_boot0(boot0) {
            return Ok(());
        }
        // SAFETY: `gpu` is a valid live `KernelGpu` pointer; access follows the lease/retention lock discipline.
        let owner_gen = unsafe { (*gpu).gp104_owner_gen };
        let (owned, local_pending, any_other_or_waiting) = {
            let _guard = Gp104RetentionGuard::lock();
            // SAFETY: `gpu` is a valid live `KernelGpu` pointer; access follows the lease/retention lock discipline.
            unsafe {
                let gpu_ref = &*gpu;
                let slots = &*RETAINED_GP104_RECOVERY.0.get();
                (
                    gpu_ref.gp104_slot_owned.get(),
                    !gpu_ref.gp104_pmu_i2c_recovery.get().is_clean(),
                    slots.iter().any(|slot| {
                        slot.occupied
                            && (!slot.reserved
                                || (slot.owner_gen != owner_gen && !slot.recovery.is_clean()))
                    }),
                )
            }
        };
        if !any_other_or_waiting && !local_pending {
            // Latch the initial verified Devinit observation before any session can
            // create recovery state. Otherwise a later open with pending obligations
            // reads the same uncompleted POST word and mistakes it for a fresh cold
            // reset that superseded them.
            if self.read_and_record_gp104_devinit_if_unchecked()?.is_some() {
                // SAFETY: `gpu` is a valid live `KernelGpu` pointer owned by this lease/register guard.
                unsafe { (*gpu).gp104_reset_checked.set(true) };
            }
            return Ok(());
        }
        let mut observed_uuid: Option<[u8; 16]> = None;
        if !owned && any_other_or_waiting {
            // SAFETY: `gpu` is a valid live `KernelGpu` pointer owned by this lease/register guard.
            let Some(uuid) = (unsafe { read_or_cached_gp104_silicon_uuid(gpu) }) else {
                return Err(-5);
            };
            if has_other_reserved_gp104_recovery(uuid, boot0, owner_gen) {
                return Err(-16);
            }
            observed_uuid = Some(uuid);
        }
        if let Some(devinit_word) = self.read_and_record_gp104_devinit_if_unchecked()? {
            if is_verified_cold_reset_word(devinit_word) {
                // SAFETY: `gpu` is a valid live `KernelGpu` pointer owned by this lease/register guard.
                let Some(uuid) = (unsafe { read_or_cached_gp104_silicon_uuid(gpu) }) else {
                    return Err(-5);
                };
                let view = gp104_verified_reset_view(Some(uuid), boot0, owner_gen);
                if view.other_reserved {
                    return Err(-16);
                }
                let local_unproven = {
                    // SAFETY: `gpu` is a valid live `KernelGpu` pointer; access follows the lease/retention lock discipline.
                    unsafe { (*gpu).gp104_pmu_i2c_recovery.get().requires_reset_evidence() }
                };
                let unproven = (!view.retired && view.requires_reset_evidence) || local_unproven;
                // SAFETY: `gpu` is a valid live `KernelGpu` pointer; access follows the lease/retention lock discipline.
                unsafe { (*gpu).gp104_reset_checked.set(true) };
                if !unproven {
                    let need_put = {
                        let _guard = Gp104RetentionGuard::lock();
                        // SAFETY: caller holds `RETAINED_GP104_LOCK` via `_guard` and `gpu` is live for `&mut self`.
                        unsafe {
                            let prev = (*gpu).gp104_pmu_i2c_recovery.get();
                            let dma_retained =
                                (*gpu).devinit_progress.get() == DevinitProgress::DmaRetained
                                    || prev.dma_retained();
                            if dma_retained {
                                let mut rec = Gp104PmuI2cRecovery::default();
                                rec.set_dma_retained(true);
                                rec.set_reset_evidence_required(prev.requires_reset_evidence());
                                (*gpu).gp104_pmu_i2c_recovery.set(rec);
                                if (*gpu).gp104_slot_owned.get() {
                                    update_gp104_recovery_for_owner_locked(owner_gen, rec);
                                }
                                false
                            } else {
                                (*gpu)
                                    .gp104_pmu_i2c_recovery
                                    .set(Gp104PmuI2cRecovery::default());
                                if (*gpu).gp104_slot_owned.replace(false) {
                                    release_clean_gp104_slot_locked(owner_gen)
                                } else {
                                    false
                                }
                            }
                        }
                    };
                    if need_put {
                        // SAFETY: balances the module refcount taken when the GP104 recovery slot was pinned.
                        unsafe { nv_rs_gpu_module_put() };
                    }
                    return Ok(());
                }
                // Without reset evidence, keep the waiting record for cleanup by
                // the claim below instead of retiring and dropping its module pin.
            } else {
                // SAFETY: `gpu` is a valid live `KernelGpu` pointer; access follows the lease/retention lock discipline.
                unsafe { (*gpu).gp104_reset_checked.set(true) };
            }
        }
        if !owned && any_other_or_waiting {
            let uuid = match observed_uuid {
                Some(uuid) => uuid,
                None => {
                    // SAFETY: `gpu` is a valid live `KernelGpu` pointer owned by this lease/register guard.
                    let Some(uuid) = (unsafe { read_or_cached_gp104_silicon_uuid(gpu) }) else {
                        return Err(-5);
                    };
                    uuid
                }
            };
            // Re-decide defer-or-claim from one locked same-die view instead of
            // reusing a waiting flag sampled before a concurrent handoff.
            if let Some(rec) = claim_or_defer_same_die_gp104_recovery(uuid, boot0, owner_gen)? {
                let _guard = Gp104RetentionGuard::lock();
                // SAFETY: `gpu` is a valid live `KernelGpu` pointer; access follows the lease/retention lock discipline.
                unsafe {
                    (*gpu).gp104_slot_owned.set(true);
                    let mut cur = (*gpu).gp104_pmu_i2c_recovery.get();
                    cur.merge_from(rec);
                    (*gpu).gp104_pmu_i2c_recovery.set(cur);
                }
            }
        }
        Ok(())
    }
    /// Retries claiming any waiting durable GV100 recovery record for this die if the
    /// probe-time fuse read failed transiently, without allocating a brand-new slot.
    pub(crate) fn try_claim_retained_gv100_recovery(&mut self) {
        unsafe {
            let gpu = self.registers.gpu.raw.as_ptr();
            if (*gpu).gv100_slot_owned.get()
                || (*gpu).boot.boot0 != nv_rs_core::gpu::gv100_p0_boost::BOOT0_GV100
                || !has_any_waiting_gv100_recovery()
            {
                return;
            }
            let uuid = read_or_cached_gv100_silicon_uuid(gpu);
            retire_waiting_after_late_uuid_if_verified_reset(
                (*gpu).gv100_verified_cold_reset_seen.get(),
                (*gpu).gv100_slot_owned.get(),
                uuid,
                (*gpu).boot.boot0,
                (*gpu).gv100_owner_gen,
                real_gv100_module_put,
            );
            let (p0, volt, pcie, claimed) = claim_retained_gv100_recovery_payload_on_probe(
                uuid,
                (*gpu).boot.boot0,
                (*gpu).gv100_owner_gen,
            );
            if claimed {
                (*gpu).gv100_slot_owned.set(true);
                if p0.is_some() && (*gpu).retained_gv100_p0.get().is_none() {
                    (*gpu).retained_gv100_p0.set(p0);
                }
                if volt.is_some() && (*gpu).retained_gv100_pmu_volt.get().is_none() {
                    (*gpu).retained_gv100_pmu_volt.set(volt);
                }
                if pcie.is_some() && (*gpu).retained_idle_pcie_gen.get().is_none() {
                    (*gpu).retained_idle_pcie_gen.set(pcie);
                }
            }
        }
    }
    /// Secures a verified 128-bit hardware silicon identity and reserves recovery capacity
    /// in `RETAINED_GV100_RECOVERY` BEFORE any GV100 P0 clock or PMU VOLT write.
    ///
    /// Returns `false` if this card's silicon UUID cannot be verified or all 32 recovery
    /// slots are occupied by other GPUs; callers must leave the GPU untuned on `false`.
    pub(crate) fn reserve_gv100_recovery_slot(&mut self) -> bool {
        unsafe {
            let gpu = self.registers.gpu.raw.as_ptr();
            if (*gpu).boot.boot0 != nv_rs_core::gpu::gv100_p0_boost::BOOT0_GV100 {
                return false;
            }
            if (*gpu).gv100_slot_owned.get() {
                return is_gv100_slot_owned_by((*gpu).gv100_owner_gen);
            }
            let Some(uuid) = read_or_cached_gv100_silicon_uuid(gpu) else {
                return false;
            };
            retire_waiting_after_late_uuid_if_verified_reset(
                (*gpu).gv100_verified_cold_reset_seen.get(),
                (*gpu).gv100_slot_owned.get(),
                Some(uuid),
                (*gpu).boot.boot0,
                (*gpu).gv100_owner_gen,
                real_gv100_module_put,
            );
            let (ok, p0, volt, pcie) = reserve_gv100_recovery_payload_for_owner(
                uuid,
                (*gpu).boot.boot0,
                (*gpu).gv100_owner_gen,
            );
            if ok {
                (*gpu).gv100_slot_owned.set(true);
                if p0.is_some() && (*gpu).retained_gv100_p0.get().is_none() {
                    (*gpu).retained_gv100_p0.set(p0);
                }
                if volt.is_some() && (*gpu).retained_gv100_pmu_volt.get().is_none() {
                    (*gpu).retained_gv100_pmu_volt.set(volt);
                }
                if pcie.is_some() && (*gpu).retained_idle_pcie_gen.get().is_none() {
                    (*gpu).retained_idle_pcie_gen.set(pcie);
                }
            }
            ok
        }
    }
    /// Releases a clean GV100 recovery reservation (and its `THIS_MODULE` pin) once
    /// teardown has confirmed that both P0 clocks and PMU VOLT are back at baseline.
    /// Leaves the slot and module pin intact if any P0 or PMU VOLT recovery remains pending.
    #[inline(never)]
    pub(crate) fn release_clean_gv100_recovery_slot(&mut self) {
        unsafe {
            let gpu = self.registers.gpu.raw.as_ptr();
            if !(*gpu).gv100_slot_owned.get()
                || (*gpu).retained_gv100_p0.get().is_some()
                || (*gpu).retained_gv100_pmu_volt.get().is_some()
                || (*gpu).retained_idle_pcie_gen.get().is_some()
            {
                return;
            }
            handoff_gv100_recovery_at_removal((*gpu).gv100_owner_gen, None, None, None);
            (*gpu).gv100_slot_owned.set(false);
        }
    }
    /// Retires any superseded GV100 recovery record (and releases its `THIS_MODULE` pin)
    /// for this verified physical die after a hardware cold reset (`REG_DEVINIT_COMPLETED`
    /// bit 1 observed clear before Devinit).
    #[cfg(not(nv_rs_edu_guest))]
    #[inline(never)]
    pub(crate) fn retire_gv100_recovery_after_verified_reset(&mut self) {
        unsafe {
            let gpu = self.registers.gpu.raw.as_ptr();
            if (*gpu).boot.boot0 != nv_rs_core::gpu::gv100_p0_boost::BOOT0_GV100 {
                return;
            }
            if !(*gpu).gv100_slot_owned.get() {
                if !has_any_waiting_gv100_recovery() {
                    return;
                }
                let uuid = read_or_cached_gv100_silicon_uuid(gpu);
                retire_waiting_gv100_recovery_after_verified_reset(
                    uuid,
                    (*gpu).boot.boot0,
                    (*gpu).gv100_owner_gen,
                );
                return;
            }
            (*gpu).retained_gv100_p0.set(None);
            (*gpu).retained_gv100_pmu_volt.set(None);
            (*gpu).retained_idle_pcie_gen.set(None);
            self.release_clean_gv100_recovery_slot();
        }
    }
    pub(crate) fn mark_gv100_verified_cold_reset_seen(&mut self) {
        // SAFETY: the register guard retains a live GPU lease and serializes this state update.
        unsafe {
            let gpu = self.registers.gpu.raw.as_ptr();
            if (*gpu).boot.boot0 == nv_rs_core::gpu::gv100_p0_boost::BOOT0_GV100 {
                (*gpu).gv100_verified_cold_reset_seen.set(true);
            }
        }
    }
    #[cfg(not(nv_rs_edu_guest))]
    pub(crate) fn retained_gv100_hbm(&self) -> Option<nv_rs_core::gpu::hbm_clock::HbmCoeff> {
        // SAFETY: the register guard holds a live GPU lease and serializes access to the cell.
        unsafe { (*self.registers.gpu.raw.as_ptr()).retained_gv100_hbm.get() }
    }

    #[cfg(not(nv_rs_edu_guest))]
    pub(crate) fn set_retained_gv100_hbm(
        &mut self,
        coeff: Option<nv_rs_core::gpu::hbm_clock::HbmCoeff>,
    ) {
        // SAFETY: the register guard holds a live GPU lease and serializes access to the cell.
        unsafe { (*self.registers.gpu.raw.as_ptr()).retained_gv100_hbm.set(coeff) };
    }

    pub(crate) fn retained_gv100_p0(&self) -> Option<nv_rs_core::gpu::gv100_p0_boost::SavedP0State> {
        unsafe { (*self.registers.gpu.raw.as_ptr()).retained_gv100_p0.get() }
    }
    pub(crate) fn retain_gv100_p0(&mut self, saved: nv_rs_core::gpu::gv100_p0_boost::SavedP0State) {
        unsafe {
            let gpu = self.registers.gpu.raw.as_ptr();
            (*gpu).retained_gv100_p0.set(Some(saved));
            sync_durable_gv100_recovery(gpu);
        }
    }
    pub(crate) fn clear_retained_gv100_p0(&mut self) {
        unsafe {
            let gpu = self.registers.gpu.raw.as_ptr();
            (*gpu).retained_gv100_p0.set(None);
            sync_durable_gv100_recovery(gpu);
        }
    }
    pub(crate) fn retained_gv100_pmu_volt(&self) -> Option<PendingPmuVoltRestore> {
        unsafe {
            (*self.registers.gpu.raw.as_ptr())
                .retained_gv100_pmu_volt
                .get()
        }
    }
    pub(crate) fn retain_gv100_pmu_volt(&mut self, pending: PendingPmuVoltRestore) {
        unsafe {
            let gpu = self.registers.gpu.raw.as_ptr();
            (*gpu).retained_gv100_pmu_volt.set(Some(pending));
            sync_durable_gv100_recovery(gpu);
        }
    }
    pub(crate) fn clear_retained_gv100_pmu_volt(&mut self) {
        unsafe {
            let gpu = self.registers.gpu.raw.as_ptr();
            (*gpu).retained_gv100_pmu_volt.set(None);
            sync_durable_gv100_recovery(gpu);
        }
    }
    pub(crate) fn retained_idle_pcie_gen(
        &self,
    ) -> Option<nv_rs_core::gpu::pcie_bif::PcieSpeed> {
        // SAFETY: the locked register guard holds a live GPU lease and serializes
        // access to the cell; `raw` remains valid for the guard's lifetime.
        unsafe {
            (*self.registers.gpu.raw.as_ptr())
                .retained_idle_pcie_gen
                .get()
        }
    }
    pub(crate) fn retain_idle_pcie_gen(
        &mut self,
        speed: nv_rs_core::gpu::pcie_bif::PcieSpeed,
    ) {
        // SAFETY: the locked register guard holds a live GPU lease and serializes
        // this update; the cell and the durable recovery owner stay valid for the
        // guard's lifetime.
        unsafe {
            let gpu = self.registers.gpu.raw.as_ptr();
            (*gpu).retained_idle_pcie_gen.set(Some(speed));
            sync_durable_gv100_recovery(gpu);
        }
    }
    pub(crate) fn clear_retained_idle_pcie_gen(&mut self) {
        // SAFETY: the locked register guard holds a live GPU lease and serializes
        // this update; the cell and the durable recovery owner stay valid for the
        // guard's lifetime.
        unsafe {
            let gpu = self.registers.gpu.raw.as_ptr();
            (*gpu).retained_idle_pcie_gen.set(None);
            sync_durable_gv100_recovery(gpu);
        }
    }
    pub(crate) fn probe_inputs(&self) -> Result<(PciIdentity, BootRegisters), i32> {
        Ok((
            self.registers.gpu.pci_identity()?,
            self.registers.gpu.boot()?,
        ))
    }
    pub fn read(&mut self, offset: u32) -> Result<u32, i32> {
        self.registers.read(offset)
    }
    pub fn write(&mut self, offset: u32, value: u32) -> Result<(), i32> {
        self.registers.write(offset, value)
    }
    pub fn write_unless_suspend_revoked(&mut self, offset: u32, value: u32) -> Result<(), i32> {
        self.registers.write_unless_suspend_revoked(offset, value)
    }
}
impl Drop for LockedGpuRegisters {
    fn drop(&mut self) {
        // Rust drops registers afterwards: release the embedded C mutex before
        // the final GPU lease can destroy its containing owner/storage.
        unsafe { (self.unlock)(self.owner) }
    }
}
impl nv_rs_core::gpu::registers::RegisterIo for LockedGpuRegisters {
    fn read32(&mut self, offset: u32) -> Result<u32, nv_rs_abi::NvStatus> {
        self.read(offset).map_err(|_| nv_rs_abi::NvStatus(0xffff))
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), nv_rs_abi::NvStatus> {
        self.write(offset, value)
            .map_err(|_| nv_rs_abi::NvStatus(0xffff))
    }
}

/// Owns GPU storage, the transitive PCI lease and module code through every
/// process-context MMIO call. No raw PCI pointer or escaping LinuxPci lease is
/// exposed. Non-Send/non-Sync, like its GpuLease. Same final module-context
/// contract as GpuLease applies to Drop. HAL/RMW serialization stays required.
pub struct GpuRegisters {
    gpu: GpuLease,
}
impl GpuRegisters {
    pub fn read(&mut self, offset: u32) -> Result<u32, i32> {
        if self.gpu.removed() {
            return Err(-19);
        }
        // SAFETY: `pci` is valid for this active `LockedGpuRegisters` and `devinit_word` is a stack local.
        let pci = unsafe { (*self.gpu.raw.as_ptr()).pci.as_ptr() };
        let mut value = 0;
        let status = unsafe { nv_rs_pci_read32(pci, u64::from(offset), &mut value) };
        if status == 0 {
            Ok(value)
        } else {
            Err(status)
        }
    }
    pub fn write(&mut self, offset: u32, value: u32) -> Result<(), i32> {
        self.write_through(nv_rs_pci_write32, offset, value)
    }
    pub fn write_unless_suspend_revoked(&mut self, offset: u32, value: u32) -> Result<(), i32> {
        self.write_through(nv_rs_pci_write32_unless_suspend_revoked, offset, value)
    }
    /// One BAR0 write through the C adapter's `write`: -ENODEV once the GPU is removed, else its status.
    fn write_through(
        &mut self,
        write: unsafe extern "C" fn(*mut c_void, u64, u32) -> i32,
        offset: u32,
        value: u32,
    ) -> Result<(), i32> {
        if self.gpu.removed() {
            return Err(-19);
        }
        let pci = unsafe { (*self.gpu.raw.as_ptr()).pci.as_ptr() };
        match unsafe { write(pci, u64::from(offset), value) } {
            0 => Ok(()),
            error => Err(error),
        }
    }
}
impl nv_rs_core::gpu::registers::RegisterIo for GpuRegisters {
    fn read32(&mut self, offset: u32) -> Result<u32, nv_rs_abi::NvStatus> {
        self.read(offset).map_err(|_| nv_rs_abi::NvStatus(0xffff))
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), nv_rs_abi::NvStatus> {
        self.write(offset, value)
            .map_err(|_| nv_rs_abi::NvStatus(0xffff))
    }
}
impl Drop for GpuLease {
    fn drop(&mut self) {
        // SAFETY: balances the module refcount taken when the GP104 recovery slot was pinned.
        unsafe {
            release(self.raw.as_ptr());
            if self.pinned_module {
                nv_rs_gpu_module_put();
            }
        }
    }
}
/// Caller consumes exactly one live reference and makes no further storage access.
unsafe fn release(storage: *mut KernelGpu) {
    unsafe {
        let previous = (&*ptr::addr_of!((*storage).lifetime)).fetch_sub(1, Ordering::AcqRel);
        if previous & REFERENCES == 1 && previous & REMOVED != 0 {
            finish_removed(storage);
        }
    }
}
unsafe fn finish_removed(storage: *mut KernelGpu) {
    unsafe {
        let Ok(prev_state) = (&*ptr::addr_of!((*storage).lifetime)).try_update(
            Ordering::AcqRel,
            Ordering::Acquire,
            |state| {
                if state & CLOSED == 0 && state & REMOVED != 0 && state & REFERENCES == 0 {
                    Some(state | CLOSED)
                } else {
                    None
                }
            },
        ) else {
            return;
        };
        let managed = prev_state & MANAGED;
        // No live lease or driver reference exists now. Only here may &mut form.
        let result = (&mut *storage).close_resources();
        let cleanup = (*storage).cleanup;
        if result.is_ok() {
            ptr::drop_in_place(storage);
            if let Some(c) = cleanup {
                (c.destroy)(c.owner);
            }
        } else {
            // Transfer a reference to the cleanup worker before scheduling it.
            (&*ptr::addr_of!((*storage).lifetime))
                .store(managed | REMOVED | 1, Ordering::Release);
            if let Some(c) = cleanup {
                (c.retry)(c.owner);
            }
        }
    }
}
impl KernelGpu {
    fn read_pci_dsn(&self) -> u64 {
        // SAFETY: `self.pci` is a live `nv_rs_pci` lease owned by this `KernelGpu`.
        normalize_dsn(unsafe { nv_rs_pci_dsn(self.pci.as_ptr()) })
    }
    /// # Safety
    /// pci is an owning Linux nv_rs_pci lease for the device described by info.
    /// The caller serializes probe/remove and has not enabled engine DMA/IRQs.
    pub unsafe fn prepare(pci: *mut c_void, info: ProbeInfo) -> Result<Self, i32> {
        // SAFETY: `pci` is checked non-null before `LinuxDma::from_owned_pci` and
        // `NonNull::new_unchecked`, and the caller guarantees an owning `nv_rs_pci` lease
        // with serialized probe/remove and no active engine DMA or IRQs.
        unsafe {
            if pci.is_null()
                || info.vendor != 0x10de
                || hardware::product(info.device, info.subvendor, info.subdevice).is_none()
            {
                return Err(-19);
            }
            if info.boot0 == u32::MAX
                || (info.boot0 >> 20) == 0xbad
                || info.boot42 == u32::MAX
                || (info.boot42 >> 20) == 0xbad
            {
                return Err(-19);
            }
            let architecture = (info.boot42 >> 24) & 63;
            let implementation = (info.boot42 >> 20) & 15;
            // Tuple admission does not establish a live HAL factory or hardware
            // state. Never fabricate factory slots/readiness from this match.
            if !hardware::runtime_chip_admitted(info.boot0, info.boot42) {
                return Err(-95);
            }
            // Original PCI probe begins with a conservative 32-bit DMA mask. A
            // verified chip/platform capability must widen it before wider use.
            let dma = LinuxDma::from_owned_pci(pci, 32).map_err(|e| e.0)?;
            Ok(Self {
                lifetime: AtomicU32::new(1),
                pm: PmState::new(),
                cleanup: None,
                pci: NonNull::new_unchecked(pci),
                dma: Some(dma),
                retained_devinit_dma: Cell::new(None),
                retained_unload_dma: Cell::new(None),
                devinit_progress: Cell::new(DevinitProgress::Fresh),
                gp104_owner_gen: NEXT_GP104_OWNER_GEN.fetch_add(1, Ordering::Relaxed),
                gp104_silicon_uuid: Cell::new(None),
                gp104_slot_owned: Cell::new(false),
                gp104_reset_checked: Cell::new(false),
                gp104_devinit_posted: Cell::new(None),
                gp104_pmu_i2c_recovery: Cell::new(Gp104PmuI2cRecovery::default()),
                boot: BootRegisters {
                    boot0: info.boot0,
                    boot1: info.boot1,
                    boot42: info.boot42,
                },
                device: info.device,
                architecture,
                implementation,
                pci_identity: None,
                pci_dsn: AtomicU64::new(0),
                software: UnsafeCell::new(None),
                gp100_hbm_baseline: AtomicU32::new(0),
                p4_clock_retained: [const { AtomicU32::new(0) }; 9],
                legacy_pcie_pending: UnsafeCell::new(empty_pending_legacy_pcie()),
                legacy_pcie_owner_gen: NEXT_LEGACY_PCIE_OWNER_GEN.fetch_add(1, Ordering::Relaxed),
                legacy_pcie_dsn: AtomicU64::new(0),
                legacy_pcie_silicon_uuid: UnsafeCell::new([0u8; 16]),
                legacy_pcie_handed_off: AtomicBool::new(false),
                legacy_pcie_identity_unverified: AtomicBool::new(false),
                gv100_owner_gen: NEXT_GV100_OWNER_GEN.fetch_add(1, Ordering::Relaxed),
                gv100_silicon_uuid: Cell::new(None),
                gv100_slot_owned: Cell::new(false),
                gv100_verified_cold_reset_seen: Cell::new(false),
                retained_gv100_hbm: Cell::new(None),
                retained_gv100_p0: Cell::new(None),
                retained_gv100_pmu_volt: Cell::new(None),
                retained_idle_pcie_gen: Cell::new(None),
            })
        }
    }
    pub fn close(&mut self) -> Result<(), i32> {
        // For ordinary exclusively-owned Rust values only. Pinned C storage
        // uses nv_rs_gpu_close, which checks references BEFORE forming &mut.
        if self.cleanup.is_some() {
            return Err(-16);
        }
        claim_base_close(&self.lifetime)?;
        let result = self.close_resources();
        if result.is_err() {
            self.lifetime.store(1, Ordering::Release);
        }
        result
    }
    fn close_resources(&mut self) -> Result<(), i32> {
        let pending_hbm = self.gp100_hbm_baseline.load(Ordering::Acquire);
        if pending_hbm != 0 {
            let dsn = self.pci_dsn.load(Ordering::Acquire);
            let retained = match self.pci_identity {
                Some(id) => {
                    retain_gp100_baseline_for_identity(id, dsn, self.boot.boot0, pending_hbm)
                }
                None => false,
            };
            if !retained {
                // Never free the only copy of an unrestored stock coefficient if retention failed.
                return Err(-5);
            }
        }
        // One-way handoff of any still-owned legacy PCIe recovery obligation if PCI removal
        // (`nv_rs_gpu_retry_legacy_pcie_restore`) did not already consume it. Once handed off
        // (or if this binding never verified/adopted a retained slot), a deferred final close
        // never revalidates or adopts a slot that a successor binding may already own.
        if !self.legacy_pcie_handed_off.swap(true, Ordering::AcqRel)
            && !self.legacy_pcie_identity_unverified.load(Ordering::Acquire)
        {
            let pending_pcie = take_gpu_pending_legacy_pcie_restore(self);
            if !pending_pcie.is_empty() {
                let retained = match self.pci_identity {
                    Some(id) => retain_legacy_pcie_restore_for_identity(
                        id,
                        latched_legacy_pcie_identity(self),
                        self.legacy_pcie_owner_gen,
                        true,
                        &pending_pcie,
                    ),
                    None => false,
                };
                if !retained {
                    // Never free the only copy of an unrecovered PCIe baseline if retention failed.
                    store_gpu_pending_legacy_pcie_restore(self, &pending_pcie);
                    self.legacy_pcie_handed_off.store(false, Ordering::Release);
                    return Err(-5);
                }
            } else if let Some(id) = self.pci_identity {
                release_unused_legacy_pcie_slot_for_identity(id, self.legacy_pcie_owner_gen);
            }
        }
        // Hand off any still-owned GV100 recovery slot once if removal did not already
        // consume it (e.g. direct close without `nv_rs_gpu_retry_gv100_p0_restore`).
        // Because capacity is pre-reserved before any P0/VOLT write and ownership is
        // guarded by `gv100_owner_gen`, this releases clean reservations, preserves pending
        // state without blocking DMA teardown, and can never republish after a newer owner
        // has claimed the slot.
        if self.gv100_slot_owned.replace(false) {
            let pending_p0 = self.retained_gv100_p0.take();
            let pending_volt = self.retained_gv100_pmu_volt.take();
            let pending_pcie = self.retained_idle_pcie_gen.take();
            handoff_gv100_recovery_at_removal(
                self.gv100_owner_gen,
                pending_p0,
                pending_volt,
                pending_pcie,
            );
        }
        if let Some(owner) = self.software.get_mut().as_ref() {
            // SAFETY: `self` is exclusively owned during removal teardown, `owner.operations.close_children`
            // is the registered teardown callback, and `owner.allocation` remains valid until `finish`.
            unsafe { (owner.operations.close_children)(owner.allocation)? };
        }
        self.close_dma()?;
        {
            let _guard = Gp104RetentionGuard::lock();
            let mut pending_gp104 = self.gp104_pmu_i2c_recovery.get();
            pending_gp104.set_dma_retained(false);
            if pending_gp104.is_clean() {
                pending_gp104.set_reset_evidence_required(false);
            }
            if self.gp104_slot_owned.replace(false) {
                // SAFETY: `self` is an exclusively owned `KernelGpu` during removal teardown.
                unsafe { (*self.gp104_pmu_i2c_recovery.as_ptr()).clear() };
                drop(_guard);
                handoff_gp104_recovery_at_removal(self.gp104_owner_gen, pending_gp104);
            } else {
                self.gp104_pmu_i2c_recovery.set(pending_gp104);
            }
        }
        if let Some(owner) = self.software.get_mut().as_ref() {
            unsafe { (owner.operations.finish)(owner.allocation)? };
            *self.software.get_mut() = None;
        }
        Ok(())
    }
    fn close_dma(&mut self) -> Result<(), i32> {
        for slot in [
            self.retained_devinit_dma.get_mut(),
            self.retained_unload_dma.get_mut(),
        ] {
            if let Some(dma) = slot.as_mut() {
                // SAFETY: `self` owns the removed `KernelGpu` DMA context exclusively after quiesce/teardown.
                let status = unsafe { nv_rs_pci_drain_removed_dma(self.pci.as_ptr()) };
                if status != 0 {
                    return Err(status);
                }
                // SAFETY: `self` owns the removed `KernelGpu` DMA context exclusively after quiesce/teardown.
                unsafe { dma.force_close() }.map_err(|error| error.0)?;
                *slot = None;
            }
        }
        let Some(dma) = self.dma.take() else {
            return Ok(());
        };
        match dma.close() {
            Ok(()) => Ok(()),
            Err(failure) => {
                self.dma = Some(failure.backend);
                Err(failure.error.0)
            }
        }
    }
    pub const fn hardware_ready(&self) -> bool {
        false
    }
    pub const fn boot(&self) -> BootRegisters {
        self.boot
    }
    pub const fn device(&self) -> u16 {
        self.device
    }
    pub const fn architecture(&self) -> (u32, u32) {
        (self.architecture, self.implementation)
    }
    /// Writes `self` field-by-field into uninitialized `storage` so LLVM never
    /// synthesizes a bulk `memcpy` call (forbidden by the kernel module gate).
    unsafe fn write_into(self, storage: *mut Self) {
        // SAFETY: the caller supplies a valid, properly aligned, exclusively owned pointer
        // to uninitialized `Self` storage, so field-wise `ptr::write` initializes it in place.
        unsafe {
            ptr::write(ptr::addr_of_mut!((*storage).lifetime), self.lifetime);
            ptr::write(ptr::addr_of_mut!((*storage).pm), self.pm);
            ptr::write(ptr::addr_of_mut!((*storage).cleanup), self.cleanup);
            ptr::write(ptr::addr_of_mut!((*storage).pci), self.pci);
            ptr::write(ptr::addr_of_mut!((*storage).dma), self.dma);
            ptr::write(
                ptr::addr_of_mut!((*storage).retained_devinit_dma),
                self.retained_devinit_dma,
            );
            ptr::write(
                ptr::addr_of_mut!((*storage).retained_unload_dma),
                self.retained_unload_dma,
            );
            ptr::write(ptr::addr_of_mut!((*storage).devinit_progress), self.devinit_progress);
            ptr::write(
                ptr::addr_of_mut!((*storage).gp104_owner_gen),
                self.gp104_owner_gen,
            );
            ptr::write(
                ptr::addr_of_mut!((*storage).gp104_silicon_uuid),
                self.gp104_silicon_uuid,
            );
            ptr::write(
                ptr::addr_of_mut!((*storage).gp104_slot_owned),
                self.gp104_slot_owned,
            );
            ptr::write(
                ptr::addr_of_mut!((*storage).gp104_reset_checked),
                self.gp104_reset_checked,
            );
            ptr::write(
                ptr::addr_of_mut!((*storage).gp104_devinit_posted),
                self.gp104_devinit_posted,
            );
            ptr::write(
                ptr::addr_of_mut!((*storage).gp104_pmu_i2c_recovery),
                self.gp104_pmu_i2c_recovery,
            );
            ptr::write(ptr::addr_of_mut!((*storage).boot), self.boot);
            ptr::write(ptr::addr_of_mut!((*storage).device), self.device);
            ptr::write(
                ptr::addr_of_mut!((*storage).architecture),
                self.architecture,
            );
            ptr::write(
                ptr::addr_of_mut!((*storage).implementation),
                self.implementation,
            );
            ptr::write(
                ptr::addr_of_mut!((*storage).pci_identity),
                self.pci_identity,
            );
            ptr::write(ptr::addr_of_mut!((*storage).pci_dsn), self.pci_dsn);
            ptr::write(ptr::addr_of_mut!((*storage).software), self.software);
            ptr::write(
                ptr::addr_of_mut!((*storage).gp100_hbm_baseline),
                self.gp100_hbm_baseline,
            );
            ptr::write(
                ptr::addr_of_mut!((*storage).p4_clock_retained),
                self.p4_clock_retained,
            );
            ptr::write(
                ptr::addr_of_mut!((*storage).legacy_pcie_pending),
                self.legacy_pcie_pending,
            );
            ptr::write(
                ptr::addr_of_mut!((*storage).legacy_pcie_dsn),
                self.legacy_pcie_dsn,
            );
            ptr::write(
                ptr::addr_of_mut!((*storage).legacy_pcie_silicon_uuid),
                self.legacy_pcie_silicon_uuid,
            );
            ptr::write(
                ptr::addr_of_mut!((*storage).legacy_pcie_owner_gen),
                self.legacy_pcie_owner_gen,
            );
            ptr::write(
                ptr::addr_of_mut!((*storage).legacy_pcie_handed_off),
                self.legacy_pcie_handed_off,
            );
            ptr::write(
                ptr::addr_of_mut!((*storage).legacy_pcie_identity_unverified),
                self.legacy_pcie_identity_unverified,
            );
            ptr::write(
                ptr::addr_of_mut!((*storage).gv100_owner_gen),
                self.gv100_owner_gen,
            );
            ptr::write(
                ptr::addr_of_mut!((*storage).gv100_silicon_uuid),
                self.gv100_silicon_uuid,
            );
            ptr::write(
                ptr::addr_of_mut!((*storage).gv100_slot_owned),
                self.gv100_slot_owned,
            );
            ptr::write(
                ptr::addr_of_mut!((*storage).gv100_verified_cold_reset_seen),
                self.gv100_verified_cold_reset_seen,
            );
            ptr::write(
                ptr::addr_of_mut!((*storage).retained_gv100_hbm),
                self.retained_gv100_hbm,
            );
            ptr::write(
                ptr::addr_of_mut!((*storage).retained_gv100_p0),
                self.retained_gv100_p0,
            );
            ptr::write(
                ptr::addr_of_mut!((*storage).retained_gv100_pmu_volt),
                self.retained_gv100_pmu_volt,
            );
            ptr::write(
                ptr::addr_of_mut!((*storage).retained_idle_pcie_gen),
                self.retained_idle_pcie_gen,
            );
        }
    }
}

/// # Safety
/// The C probe exclusively owns valid initialized storage, before publishing
/// any registry entry or exposing a lease. Facts come from its retained PCI
/// device. No lookup or other reference to storage may race this initialization.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_set_probe_identity(
    storage: *mut KernelGpu,
    domain: u32,
    bus: u32,
    slot: u32,
    function: u32,
    flags: u32,
) -> i32 {
    // SAFETY: C probe caller passes an initialized `KernelGpu` storage pointer validated via `valid(storage)` before exclusive single-reference setup.
    unsafe {
        if !valid(storage) || bus > 255 || slot > 31 || function > 7 || flags & !1 != 0 {
            return -22;
        }
        if (*storage).lifetime.load(Ordering::Acquire) & !MANAGED != 1 {
            return -16;
        }
        if (*storage).pci_identity.is_some() {
            return -17;
        }
        let id = PciIdentity {
            domain,
            bus: bus as u8,
            slot: slot as u8,
            function: function as u8,
            is_virtfn: flags & 1 != 0,
        };
        (*storage).pci_identity = Some(id);
        let dsn = (*storage).read_pci_dsn();
        (*storage).pci_dsn.store(dsn, Ordering::Release);
        (*storage).legacy_pcie_dsn.store(dsn, Ordering::Release);
        let boot0 = (*storage).boot.boot0;
        if let Ok(retained) = load_retained_gp100_baseline_verified(id, dsn, boot0) {
            (*storage).gp100_hbm_baseline.store(retained, Ordering::Release);
        }
        if has_any_retained_legacy_pcie_slot() {
            let silicon_uuid =
                read_silicon_uuid_from_pci((*storage).pci.as_ptr()).unwrap_or([0u8; 16]);
            store_gpu_legacy_pcie_silicon_uuid(&*storage, silicon_uuid);
            let ident = LegacyPcieIdentity {
                dsn,
                silicon_uuid,
                boot0,
            };
            match load_retained_legacy_pcie_restore_verified(
                id,
                ident,
                probe_upstream_port_id((*storage).pci.as_ptr()),
                (*storage).legacy_pcie_owner_gen,
            ) {
                RetainedLegacyPcieLoad::None => {}
                RetainedLegacyPcieLoad::Verified(retained_pcie) => {
                    if !retained_pcie.is_empty() {
                        store_gpu_pending_legacy_pcie_restore(&*storage, &retained_pcie);
                    }
                }
                RetainedLegacyPcieLoad::UnverifiedBridge
                | RetainedLegacyPcieLoad::UnverifiedIdentity => {
                    (*storage)
                        .legacy_pcie_identity_unverified
                        .store(true, Ordering::Release);
                }
            }
        }
        if boot0 == nv_rs_core::gpu::gv100_p0_boost::BOOT0_GV100
            && has_any_waiting_gv100_recovery()
        {
            let silicon_uuid = read_or_cached_gv100_silicon_uuid(storage);
            let mut devinit_word = 0u32;
            let verified_cold_reset = nv_rs_pci_read32(
                (*storage).pci.as_ptr(),
                u64::from(nv_rs_core::gpu::vbios_devinit::REG_DEVINIT_COMPLETED),
                &mut devinit_word,
            ) == 0
                && is_verified_cold_reset_word(devinit_word);
            if verified_cold_reset {
                (*storage).gv100_verified_cold_reset_seen.set(true);
                retire_waiting_gv100_recovery_after_verified_reset(
                    silicon_uuid,
                    boot0,
                    (*storage).gv100_owner_gen,
                );
            } else {
                let (retained_p0, retained_volt, retained_pcie, claimed) =
                    claim_retained_gv100_recovery_payload_on_probe(
                        silicon_uuid,
                        boot0,
                        (*storage).gv100_owner_gen,
                    );
                if claimed {
                    (*storage).gv100_slot_owned.set(true);
                    if retained_p0.is_some() {
                        (*storage).retained_gv100_p0.set(retained_p0);
                    }
                    if retained_volt.is_some() {
                        (*storage).retained_gv100_pmu_volt.set(retained_volt);
                    }
                    if retained_pcie.is_some() {
                        (*storage).retained_idle_pcie_gen.set(retained_pcie);
                    }
                }
            }
        }
        if is_gp10x_pmu_i2c_boot0(boot0) && has_any_waiting_gp104_recovery() {
            let silicon_uuid = read_or_cached_gp104_silicon_uuid(storage);
            if let Some(devinit_word) = read_verified_devinit_word((*storage).pci.as_ptr()) {
                (*storage).gp104_devinit_posted.set(Some(
                    devinit_word & nv_rs_core::gpu::vbios_devinit::DEVINIT_COMPLETED_BIT != 0,
                ));
                if is_verified_cold_reset_word(devinit_word) {
                    if let Some(uuid) = silicon_uuid {
                        let view = gp104_verified_reset_view(
                            Some(uuid),
                            boot0,
                            (*storage).gp104_owner_gen,
                        );
                        let unproven = !view.retired && view.requires_reset_evidence;
                        if !unproven && !view.other_reserved {
                            (*storage).gp104_reset_checked.set(true);
                        }
                    }
                } else {
                    if !silicon_uuid.is_some_and(|u| {
                        has_other_reserved_gp104_recovery(u, boot0, (*storage).gp104_owner_gen)
                    }) {
                        (*storage).gp104_reset_checked.set(true);
                    }
                    if let Some(retained_gp104) = claim_retained_gp104_recovery_on_probe(
                        silicon_uuid,
                        boot0,
                        (*storage).gp104_owner_gen,
                    ) {
                        let _guard = Gp104RetentionGuard::lock();
                        (*storage).gp104_slot_owned.set(true);
                        let mut cur = (*storage).gp104_pmu_i2c_recovery.get();
                        cur.merge_from(retained_gp104);
                        (*storage).gp104_pmu_i2c_recovery.set(cur);
                    }
                }
            }
        }
        0
    }
}
fn claim_base_close(counter: &AtomicU32) -> Result<(), i32> {
    counter
        .compare_exchange(1, CLOSED, Ordering::AcqRel, Ordering::Acquire)
        .map(|_| ())
        .map_err(|state| if state & CLOSED != 0 { -22 } else { -16 })
}
fn valid<T>(p: *const T) -> bool {
    !p.is_null() && (p as usize).is_multiple_of(mem::align_of::<T>())
}
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_gpu_state_size() -> usize {
    mem::size_of::<KernelGpu>()
}
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_gpu_state_align() -> usize {
    mem::align_of::<KernelGpu>()
}
/// # Safety
/// Pointers refer to correctly sized kernel allocations; storage is uninitialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_prepare(
    pci: *mut c_void,
    info: *const ProbeInfo,
    storage: *mut KernelGpu,
) -> i32 {
    unsafe {
        if !valid(info) || !valid(storage) {
            return -22;
        }
        match KernelGpu::prepare(pci, ptr::read(info)) {
            Ok(gpu) => {
                gpu.write_into(storage);
                0
            }
            Err(error) => error,
        }
    }
}
/// # Safety
/// Same storage/PCI contract as prepare; owner callbacks remain live until the
/// final GPU reference is destroyed, and destroy frees this pinned storage.
/// Optional lock/unlock are supplied as a pair. A nonzero lock result must not
/// retain its mutex; success must remain locked until the matching unlock.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_prepare_owned(
    pci: *mut c_void,
    info: *const ProbeInfo,
    storage: *mut KernelGpu,
    owner: *mut c_void,
    destroy: Option<unsafe extern "C" fn(*mut c_void)>,
    retry: Option<unsafe extern "C" fn(*mut c_void)>,
    lock: Option<unsafe extern "C" fn(*mut c_void) -> i32>,
    unlock: Option<unsafe extern "C" fn(*mut c_void)>,
) -> i32 {
    unsafe {
        if !valid(info) || !valid(storage) || owner.is_null() {
            return -22;
        }
        let (Some(destroy), Some(retry)) = (destroy, retry) else {
            return -22;
        };
        let operation = match (lock, unlock) {
            (Some(lock), Some(unlock)) => Some(Operation { lock, unlock }),
            (None, None) => None,
            _ => return -22,
        };
        match KernelGpu::prepare(pci, ptr::read(info)) {
            Ok(mut gpu) => {
                gpu.lifetime = AtomicU32::new(MANAGED | 1);
                gpu.cleanup = Some(Cleanup {
                    owner,
                    destroy,
                    retry,
                    operation,
                });
                gpu.write_into(storage);
                0
            }
            Err(error) => error,
        }
    }
}
/// # Safety
/// Storage is live through a base reference or lease; caller serializes legacy
/// base close with first lookup. Managed owner storage always returns Busy and
/// must use owner_remove/final-reference cleanup. Unmanaged quiescent storage
/// may be destroyed on success. No &mut is formed on the Busy path.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_close(storage: *mut KernelGpu) -> i32 {
    unsafe {
        if !valid(storage) {
            return -22;
        }
        if (*storage).cleanup.is_some() {
            return -16;
        }
        if let Err(e) = claim_base_close(&*ptr::addr_of!((*storage).lifetime)) {
            return e;
        }
        match (&mut *storage).close_resources() {
            Ok(()) => {
                ptr::drop_in_place(storage);
                0
            }
            Err(e) => {
                (&*ptr::addr_of!((*storage).lifetime)).store(1, Ordering::Release);
                e
            }
        }
    }
}
/// # Safety
/// Called only during exclusive probe setup before publishing storage/leases.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_set_cleanup(
    storage: *mut KernelGpu,
    owner: *mut c_void,
    destroy: Option<unsafe extern "C" fn(*mut c_void)>,
    retry: Option<unsafe extern "C" fn(*mut c_void)>,
) -> i32 {
    unsafe {
        if !valid(storage) || owner.is_null() {
            return -22;
        }
        let (Some(destroy), Some(retry)) = (destroy, retry) else {
            return -22;
        };
        if (&*ptr::addr_of!((*storage).lifetime)).load(Ordering::Acquire) != 1 {
            return -16;
        }
        if (*storage).cleanup.is_some() {
            return -16;
        }
        ptr::write(
            ptr::addr_of_mut!((*storage).cleanup),
            Some(Cleanup {
                owner,
                destroy,
                retry,
                operation: None,
            }),
        );
        (&*ptr::addr_of!((*storage).lifetime)).store(MANAGED | 1, Ordering::Release);
        0
    }
}
/// # Safety
/// Driver still owns its base reference. Blocks new acquisitions/readiness.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_mark_removed(storage: *mut KernelGpu) {
    unsafe {
        (&*ptr::addr_of!((*storage).lifetime)).fetch_or(REMOVED, Ordering::AcqRel);
    }
}
/// # Safety
/// PCI/IRQ access has been quiesced/marked removed. Consume the driver base
/// reference exactly once, as the caller's LAST access to its cleanup context.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_release_driver(storage: *mut KernelGpu) {
    unsafe {
        nv_rs_gpu_mark_removed(storage);
        release(storage);
    }
}
/// # Safety
/// Called by the serialized cleanup worker holding the retained retry reference.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_retry_cleanup(storage: *mut KernelGpu) {
    unsafe {
        release(storage);
    }
}

/// The caller retains the PCI token and serializes register access for the operation.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn with_pci_registers<T>(
    pci: *mut c_void,
    op: impl FnOnce(&mut DirectPciRegIo) -> T,
) -> T {
    op(&mut DirectPciRegIo(pci))
}

pub(crate) struct DirectPciRegIo(*mut c_void);

impl nv_rs_core::gpu::registers::RegisterIo for DirectPciRegIo {
    fn read32(&mut self, offset: u32) -> Result<u32, nv_rs_abi::NvStatus> {
        let mut value = 0u32;
        // SAFETY: `pci` is valid for this active `LockedGpuRegisters` and `devinit_word` is a stack local.
        if unsafe { nv_rs_pci_read32(self.0, u64::from(offset), &mut value) } != 0 {
            return Err(nv_rs_abi::NvStatus(0x40));
        }
        Ok(value)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), nv_rs_abi::NvStatus> {
        if unsafe { nv_rs_pci_write32(self.0, u64::from(offset), value) } != 0 {
            return Err(nv_rs_abi::NvStatus(0x40));
        }
        Ok(())
    }
}

struct RetainedGp100Baseline { bdf_key: u64, dsn: u64, boot0: u32, baseline: u32 }

const EMPTY_RETAINED_GP100: RetainedGp100Baseline =
    RetainedGp100Baseline { bdf_key: 0, dsn: 0, boot0: 0, baseline: 0 };

struct RetainedGp100Table(UnsafeCell<[RetainedGp100Baseline; 32]>);
// SAFETY: every access to `RETAINED_GP100_BASELINES` is serialized by `ClockRetentionGuard`.
unsafe impl Sync for RetainedGp100Table {}

static RETAINED_GP100_BASELINES: RetainedGp100Table =
    RetainedGp100Table(UnsafeCell::new([EMPTY_RETAINED_GP100; 32]));

const fn gp100_bdf_key(id: PciIdentity) -> u64 {
    (1u64 << 63)
        | ((id.domain as u64) << 16)
        | ((id.bus as u64) << 8)
        | ((id.slot as u64) << 3)
        | (id.function as u64)
}

#[inline]
pub(crate) const fn normalize_dsn(dsn: u64) -> u64 {
    if dsn as u32 == u32::MAX || (dsn >> 32) as u32 == u32::MAX { 0 } else { dsn }
}

fn reserve_gp100_baseline_slot(id: PciIdentity, dsn: u64, boot0: u32) -> bool {
    store_gp100_baseline(id, dsn, boot0, 0)
}

fn retain_gp100_baseline_for_identity(id: PciIdentity, dsn: u64, boot0: u32, baseline: u32) -> bool {
    baseline == 0 || store_gp100_baseline(id, dsn, boot0, baseline)
}

fn store_gp100_baseline(id: PciIdentity, dsn: u64, boot0: u32, baseline: u32) -> bool {
    let dsn = normalize_dsn(dsn);
    let key = gp100_bdf_key(id);
    let _guard = ClockRetentionGuard::lock();
    // SAFETY: `ClockRetentionGuard` serializes all access to `RETAINED_GP100_BASELINES`.
    let slots = unsafe { &mut *RETAINED_GP100_BASELINES.0.get() };
    if let Some(slot) = slots.iter_mut().find(|s| (s.bdf_key, s.dsn, s.boot0) == (key, dsn, boot0)) {
        if slot.baseline == 0 {
            slot.baseline = baseline;
        }
        return true;
    }
    let Some(slot) = slots.iter_mut().find(|s| s.bdf_key == 0) else {
        return false;
    };
    *slot = RetainedGp100Baseline { bdf_key: key, dsn, boot0, baseline };
    true
}

fn load_retained_gp100_baseline_verified(id: PciIdentity, dsn: u64, boot0: u32) -> Result<u32, i32> {
    let dsn = normalize_dsn(dsn);
    let key = gp100_bdf_key(id);
    let _guard = ClockRetentionGuard::lock();
    // SAFETY: `ClockRetentionGuard` serializes all access to `RETAINED_GP100_BASELINES`.
    let slots = unsafe { &*RETAINED_GP100_BASELINES.0.get() };
    let mut unverified = false;
    for slot in slots.iter().filter(|s| s.bdf_key == key && s.boot0 == boot0 && s.baseline != 0) {
        if dsn != 0 && slot.dsn == dsn {
            return Ok(slot.baseline);
        }
        unverified |= dsn == 0 || slot.dsn == 0;
    }
    if unverified { Err(-11) } else { Ok(0) }
}

fn clear_retained_gp100_baseline(id: PciIdentity, dsn: u64, boot0: u32) {
    let dsn = normalize_dsn(dsn);
    let key = gp100_bdf_key(id);
    let _guard = ClockRetentionGuard::lock();
    // SAFETY: `ClockRetentionGuard` serializes all access to `RETAINED_GP100_BASELINES`.
    let slots = unsafe { &mut *RETAINED_GP100_BASELINES.0.get() };
    if let Some(slot) = slots.iter_mut().find(|s| (s.bdf_key, s.dsn, s.boot0) == (key, dsn, boot0)) {
        *slot = EMPTY_RETAINED_GP100;
    }
}

#[derive(Clone, Copy)]
struct RetainedGv100Slot {
    occupied: bool,
    owner_gen: u64,
    silicon_uuid: [u8; 16],
    boot0: u32,
    reserved: bool,
    module_pinned: bool,
    p0_baseline: Option<nv_rs_core::gpu::gv100_p0_boost::SavedP0State>,
    pmu_volt: Option<PendingPmuVoltRestore>,
    idle_pcie_gen: Option<nv_rs_core::gpu::pcie_bif::PcieSpeed>,
}

const EMPTY_RETAINED_GV100: RetainedGv100Slot = RetainedGv100Slot {
    occupied: false,
    owner_gen: 0,
    silicon_uuid: [0u8; 16],
    boot0: 0,
    reserved: false,
    module_pinned: false,
    p0_baseline: None,
    pmu_volt: None,
    idle_pcie_gen: None,
};

struct RetainedGv100Table(UnsafeCell<[RetainedGv100Slot; 32]>);
unsafe impl Sync for RetainedGv100Table {}

/// Module-lifetime table (32 slots, matching `RETAINED_GP100_BASELINES`) preserving
/// unrestored GV100 P0 baselines and pending PMU VOLT rollbacks across `KernelGpu`
/// destruction, PCI removal/re-probe, and PCI bus renumbering/slot swaps.
///
/// GV100 cards do not expose a PCIe Device Serial Number capability (`pci_get_dsn() == 0`),
/// so waiting slots are keyed purely by the 128-bit BAR0 silicon fuse UUID
/// (`try_compute_gpu_uuid_from_fuses`, non-zero) plus `PMC_BOOT_0` (`BOOT0_GV100`), never
/// by PCI BDF. Capacity and a `THIS_MODULE` reference (`nv_rs_gpu_module_get`) are reserved
/// BEFORE any P0/VOLT write: every occupied slot holds exactly one module pin, preventing
/// `rmmod` from entering `module_exit` and discarding the only recovery baseline until the
/// matching die reconciles and teardown confirms both P0 clocks and PMU VOLT are cleanly
/// restored, or a verified hardware cold reset (`REG_DEVINIT_COMPLETED` bit 1 clear) retires
/// the superseded pre-reset record for that verified die. Probing another GPU (or an
/// unreadable PRI bus) never deletes a displaced die's waiting record; a permanently removed
/// die with unrestored clocks/voltage intentionally keeps the module pinned until host
/// reboot, matching `nv_rs_pci_retain_devinit_dma` (`gpu_owner.c`). Active slot mutations
/// and handoffs are authorized solely by monotonic `owner_gen` so a superseded owner can
/// never republish or clear a record after a newer probe has claimed it.
static NEXT_GV100_OWNER_GEN: AtomicU64 = AtomicU64::new(1);
static CLOCK_RETENTION_LOCK: AtomicBool = AtomicBool::new(false);
static RETAINED_GV100_RECOVERY: RetainedGv100Table =
    RetainedGv100Table(UnsafeCell::new([EMPTY_RETAINED_GV100; 32]));

/// `nv_rs_gpu_retry_gv100_p0_restore` status when only a per-GPU (non-GV100)
/// idle PCIe link restore remained unconfirmed. There is no durable record for
/// that target, so removal must not report a retained GV100 recovery slot.
const PCIE_RESTORE_INCOMPLETE: i32 = -121;

/// Return code for `nv_rs_gpu_retry_gv100_p0_restore` from the remaining
/// recovery state. A durable GV100 handoff (`rem_pcie`) keeps the historic
/// `-5` code; `-121` is only for a per-GPU target that was not retained.
/// The only caller (`kernel-open/nvidia/gpu_owner.c`) checks only for a
/// nonzero code and logs it, so the `-5`/`-11`/`-121` precedence does not
/// select different recovery actions there.
fn removal_recovery_status(
    rem_p0: bool,
    rem_volt: bool,
    rem_pcie: bool,
    pcie_pending: bool,
) -> i32 {
    if rem_p0 || rem_pcie {
        -5
    } else if rem_volt {
        -11
    } else if pcie_pending {
        PCIE_RESTORE_INCOMPLETE
    } else {
        0
    }
}

fn real_gv100_module_get() -> bool {
    // Refuse GV100 tuning/recovery pins until nvidia_rs_init has committed past its
    // final fallible step so an init-error unwind cannot discard an unrestored baseline.
    // SAFETY: balances the module refcount taken when the GP104 recovery slot was pinned.
    unsafe { nv_rs_gpu_module_init_committed() && nv_rs_gpu_module_get() }
}

fn real_gv100_module_put() {
    // SAFETY: balances the module refcount taken when the GP104 recovery slot was pinned.
    unsafe { nv_rs_gpu_module_put() }
}

struct ClockRetentionGuard;
impl ClockRetentionGuard {
    fn lock() -> Self {
        while CLOCK_RETENTION_LOCK
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        Self
    }
}
impl Drop for ClockRetentionGuard {
    fn drop(&mut self) {
        CLOCK_RETENTION_LOCK.store(false, Ordering::Release);
    }
}

unsafe fn read_or_cached_gv100_silicon_uuid(gpu: *mut KernelGpu) -> Option<[u8; 16]> {
    // SAFETY: `gpu` is a valid live `KernelGpu` pointer; access follows the lease/retention lock discipline.
    unsafe {
        if let Some(u) = (*gpu).gv100_silicon_uuid.get() {
            return Some(u);
        }
        let pci = (*gpu).pci.as_ptr();
        let computed = nv_rs_core::rmapi::gpu::try_compute_gpu_uuid_from_fuses(|off| {
            let mut v = 0u32;
            (nv_rs_pci_read32(pci, off, &mut v) == 0).then_some(v)
        })
        .filter(|u| *u != [0u8; 16]);
        if computed.is_some() {
            (*gpu).gv100_silicon_uuid.set(computed);
        }
        computed
    }
}

fn has_any_waiting_gv100_recovery() -> bool {
    let _guard = ClockRetentionGuard::lock();
    // SAFETY: `ClockRetentionGuard` serializes access to `RETAINED_GV100_RECOVERY`.
    let slots = unsafe { &*RETAINED_GV100_RECOVERY.0.get() };
    slots.iter().any(|slot| slot.occupied && !slot.reserved)
}

#[cfg(test)]
pub(crate) unsafe fn fixture_seed_waiting_gv100_recovery(
    storage: *mut KernelGpu,
    uuid: [u8; 16],
) -> u64 {
    // SAFETY: caller provides a live fixture GPU while holding its operation guard.
    unsafe { (*storage).gv100_silicon_uuid.set(Some(uuid)) };
    // SAFETY: the same live fixture GPU owns this generation for the call.
    let (boot0, generation) = unsafe { ((*storage).boot.boot0, (*storage).gv100_owner_gen) };
    let (ok, _, _, _) = reserve_gv100_recovery_payload_with_hooks(
        uuid,
        boot0,
        generation,
        real_gv100_module_get,
        real_gv100_module_put,
    );
    assert!(ok);
    handoff_gv100_recovery_payload_at_removal_with_hooks(
        generation,
        None,
        Some(PendingPmuVoltRestore { cur_uv: 900_000, target_uv: 850_000 }),
        None,
        real_gv100_module_put,
    );
    generation
}

#[cfg(test)]
pub(crate) fn fixture_waiting_gv100_recovery(uuid: [u8; 16]) -> bool {
    let _guard = ClockRetentionGuard::lock();
    // SAFETY: the retention guard excludes concurrent mutation of this table.
    let slots = unsafe { &*RETAINED_GV100_RECOVERY.0.get() };
    slots.iter().any(|slot| slot.occupied && !slot.reserved && slot.silicon_uuid == uuid)
}

#[cfg(test)]
pub(crate) fn fixture_retire_gv100_recovery(uuid: [u8; 16], generation: u64) -> bool {
    retire_waiting_gv100_recovery_after_verified_reset_with_hooks(
        Some(uuid),
        nv_rs_core::gpu::gv100_p0_boost::BOOT0_GV100,
        generation,
        real_gv100_module_put,
    )
}

/// Reads `REG_DEVINIT_COMPLETED` (`0x2240c`) and returns `Some(word)` only when the PCI
/// read succeeds and produces a non-PRI-fault, non-`0xffff_ffff` register value.
unsafe fn read_verified_devinit_word(pci: *mut c_void) -> Option<u32> {
    let mut word = 0u32;
    // SAFETY: `pci` is a live PCI token owned by the caller and `word` is a stack local.
    let ok = unsafe {
        nv_rs_pci_read32(
            pci,
            u64::from(nv_rs_core::gpu::vbios_devinit::REG_DEVINIT_COMPLETED),
            &mut word,
        ) == 0
    };
    if ok && word != u32::MAX && (word >> 20) != 0xbad {
        Some(word)
    } else {
        None
    }
}

/// Returns `true` when `REG_DEVINIT_COMPLETED` (`0x2240c`) reads a valid non-PRI-error
/// register value with `DEVINIT_COMPLETED_BIT` (bit 1) clear, proving a hardware cold reset
/// wiped prior P0 clock and PMU VOLT overrides.
pub(crate) const fn is_verified_cold_reset_word(word: u32) -> bool {
    word != u32::MAX
        && (word >> 20) != 0xbad
        && (word & nv_rs_core::gpu::vbios_devinit::DEVINIT_COMPLETED_BIT) == 0
}

fn retire_waiting_after_late_uuid_if_verified_reset(
    verified_cold_reset_seen: bool,
    slot_owned: bool,
    silicon_uuid: Option<[u8; 16]>,
    boot0: u32,
    owner_gen: u64,
    module_put: fn(),
) -> bool {
    if verified_cold_reset_seen && !slot_owned {
        retire_waiting_gv100_recovery_after_verified_reset_with_hooks(
            silicon_uuid,
            boot0,
            owner_gen,
            module_put,
        )
    } else {
        false
    }
}

/// Retires a waiting GV100 recovery record (and releases its `THIS_MODULE` pin) for this
/// verified physical die after a hardware cold reset superseded the pre-reset clock/voltage
/// session. Never touches unverifiable reads, active (`reserved`) slots, newer owners, or
/// any other die's waiting record.
#[inline(never)]
fn retire_waiting_gv100_recovery_after_verified_reset_with_hooks(
    silicon_uuid: Option<[u8; 16]>,
    boot0: u32,
    owner_gen: u64,
    module_put: fn(),
) -> bool {
    if owner_gen == 0 || boot0 != nv_rs_core::gpu::gv100_p0_boost::BOOT0_GV100 {
        return false;
    }
    let Some(uuid) = silicon_uuid.filter(|u| *u != [0u8; 16]) else {
        return false;
    };
    let (retired, need_put) = {
        let _guard = ClockRetentionGuard::lock();
        let slots = unsafe { &mut *RETAINED_GV100_RECOVERY.0.get() };
        let mut outcome = (false, false);
        for slot in slots.iter_mut() {
            if slot.occupied && !slot.reserved && slot.silicon_uuid == uuid && slot.boot0 == boot0 {
                if slot.owner_gen <= owner_gen {
                    let was_pinned = slot.module_pinned;
                    *slot = EMPTY_RETAINED_GV100;
                    outcome = (true, was_pinned);
                }
                break;
            }
        }
        outcome
    };
    if need_put {
        module_put();
    }
    retired
}

fn retire_waiting_gv100_recovery_after_verified_reset(
    silicon_uuid: Option<[u8; 16]>,
    boot0: u32,
    owner_gen: u64,
) -> bool {
    retire_waiting_gv100_recovery_after_verified_reset_with_hooks(
        silicon_uuid,
        boot0,
        owner_gen,
        real_gv100_module_put,
    )
}

fn is_gv100_slot_owned_by(owner_gen: u64) -> bool {
    if owner_gen == 0 {
        return false;
    }
    let _guard = ClockRetentionGuard::lock();
    let slots = unsafe { &*RETAINED_GV100_RECOVERY.0.get() };
    slots.iter().any(|slot| {
        slot.occupied && slot.owner_gen == owner_gen && slot.reserved && slot.module_pinned
    })
}

/// Reserves a recovery slot and pins `THIS_MODULE` for `owner_gen` before any GV100 P0 or
/// PMU VOLT write.
///
/// Keyed purely by `(silicon_uuid, boot0)`:
/// - Rejects zero/unverifiable `silicon_uuid`, `owner_gen == 0`, or non-GV100 `boot0`.
/// - Refuses if module init has not committed or the module is already unloading
///   (`module_get()` returns `false`).
/// - Reuses an existing waiting slot for the same `(silicon_uuid, boot0)` (inheriting its
///   pending recovery state and existing module pin) or accepts an idempotent call by the
///   same `owner_gen`.
/// - Refuses if a newer owner superseded `owner_gen` or a different live owner holds the
///   same `(silicon_uuid, boot0)` slot.
/// - Never evicts or deletes any other die's waiting record; returns `(false, None, None)`
///   if all 32 slots are occupied so callers leave the GPU untuned instead of risking an
///   unrecoverable close or module unload.
#[inline(never)]
fn reserve_gv100_recovery_payload_with_hooks(
    silicon_uuid: [u8; 16],
    boot0: u32,
    owner_gen: u64,
    module_get: fn() -> bool,
    module_put: fn(),
) -> (
    bool,
    Option<nv_rs_core::gpu::gv100_p0_boost::SavedP0State>,
    Option<PendingPmuVoltRestore>,
    Option<nv_rs_core::gpu::pcie_bif::PcieSpeed>,
) {
    if silicon_uuid == [0u8; 16]
        || owner_gen == 0
        || boot0 != nv_rs_core::gpu::gv100_p0_boost::BOOT0_GV100
    {
        return (false, None, None, None);
    }
    if !module_get() {
        return (false, None, None, None);
    }
    let (result, need_put) = {
        let _guard = ClockRetentionGuard::lock();
        let slots = unsafe { &mut *RETAINED_GV100_RECOVERY.0.get() };
        let mut outcome = None;
        for slot in slots.iter_mut() {
            if slot.occupied && slot.silicon_uuid == silicon_uuid && slot.boot0 == boot0 {
                if slot.owner_gen > owner_gen || (slot.reserved && slot.owner_gen != owner_gen) {
                    outcome = Some(((false, None, None, None), true));
                } else {
                    let already_pinned = slot.module_pinned;
                    slot.owner_gen = owner_gen;
                    slot.reserved = true;
                    slot.module_pinned = true;
                    outcome = Some((
                        (true, slot.p0_baseline, slot.pmu_volt, slot.idle_pcie_gen),
                        already_pinned,
                    ));
                }
                break;
            }
        }
        if let Some(res) = outcome {
            res
        } else {
            let mut allocated = false;
            for slot in slots.iter_mut() {
                if !slot.occupied {
                    *slot = RetainedGv100Slot {
                        occupied: true,
                        owner_gen,
                        silicon_uuid,
                        boot0,
                        reserved: true,
                        module_pinned: true,
                        p0_baseline: None,
                        pmu_volt: None,
                        idle_pcie_gen: None,
                    };
                    allocated = true;
                    break;
                }
            }
            if allocated {
                ((true, None, None, None), false)
            } else {
                ((false, None, None, None), true)
            }
        }
    };
    if need_put {
        module_put();
    }
    result
}

#[cfg(test)]
fn reserve_gv100_recovery_slot_with_hooks(
    silicon_uuid: [u8; 16],
    boot0: u32,
    owner_gen: u64,
    module_get: fn() -> bool,
    module_put: fn(),
) -> (
    bool,
    Option<nv_rs_core::gpu::gv100_p0_boost::SavedP0State>,
    Option<PendingPmuVoltRestore>,
) {
    let (ok, p0, volt, _) = reserve_gv100_recovery_payload_with_hooks(
        silicon_uuid,
        boot0,
        owner_gen,
        module_get,
        module_put,
    );
    (ok, p0, volt)
}

fn reserve_gv100_recovery_payload_for_owner(
    silicon_uuid: [u8; 16],
    boot0: u32,
    owner_gen: u64,
) -> (
    bool,
    Option<nv_rs_core::gpu::gv100_p0_boost::SavedP0State>,
    Option<PendingPmuVoltRestore>,
    Option<nv_rs_core::gpu::pcie_bif::PcieSpeed>,
) {
    reserve_gv100_recovery_payload_with_hooks(
        silicon_uuid,
        boot0,
        owner_gen,
        real_gv100_module_get,
        real_gv100_module_put,
    )
}

/// Claims a waiting GV100 recovery record on probe ONLY when `boot0 == BOOT0_GV100`,
/// `owner_gen != 0`, and `silicon_uuid` is verified non-zero and matches a waiting slot's
/// `(silicon_uuid, boot0)`.
///
/// Matches across any PCI BDF so bus renumbering or hotplug slot swaps still reconcile the
/// right physical die. Never deletes or unpins any other die's waiting record; if no waiting
/// slot matches (or `silicon_uuid` is `None` / `[0; 16]`), returns `(None, None, None, false)`
/// and leaves every slot and module pin intact.
#[inline(never)]
fn claim_retained_gv100_recovery_payload_on_probe(
    silicon_uuid: Option<[u8; 16]>,
    boot0: u32,
    owner_gen: u64,
) -> (
    Option<nv_rs_core::gpu::gv100_p0_boost::SavedP0State>,
    Option<PendingPmuVoltRestore>,
    Option<nv_rs_core::gpu::pcie_bif::PcieSpeed>,
    bool,
) {
    if owner_gen == 0 || boot0 != nv_rs_core::gpu::gv100_p0_boost::BOOT0_GV100 {
        return (None, None, None, false);
    }
    let Some(uuid) = silicon_uuid.filter(|u| *u != [0u8; 16]) else {
        return (None, None, None, false);
    };
    let _guard = ClockRetentionGuard::lock();
    let slots = unsafe { &mut *RETAINED_GV100_RECOVERY.0.get() };
    for slot in slots.iter_mut() {
        if slot.occupied && !slot.reserved && slot.silicon_uuid == uuid && slot.boot0 == boot0 {
            if slot.owner_gen > owner_gen {
                break;
            }
            slot.owner_gen = owner_gen;
            slot.reserved = true;
            return (slot.p0_baseline, slot.pmu_volt, slot.idle_pcie_gen, true);
        }
    }
    (None, None, None, false)
}

#[cfg(test)]
fn claim_retained_gv100_recovery_on_probe(
    silicon_uuid: Option<[u8; 16]>,
    boot0: u32,
    owner_gen: u64,
) -> (
    Option<nv_rs_core::gpu::gv100_p0_boost::SavedP0State>,
    Option<PendingPmuVoltRestore>,
    bool,
) {
    let (p0, volt, _, ok) =
        claim_retained_gv100_recovery_payload_on_probe(silicon_uuid, boot0, owner_gen);
    (p0, volt, ok)
}

/// Updates the pending payload in `owner_gen`'s reserved slot without releasing the
/// reservation or its module pin (keeping capacity guaranteed for subsequent runtime
/// sessions on this device). A superseded, handed-off, or non-owning caller cannot mutate
/// the slot.
fn update_gv100_recovery_payload_for_owner(
    owner_gen: u64,
    p0_baseline: Option<nv_rs_core::gpu::gv100_p0_boost::SavedP0State>,
    pmu_volt: Option<PendingPmuVoltRestore>,
    idle_pcie_gen: Option<nv_rs_core::gpu::pcie_bif::PcieSpeed>,
) -> bool {
    if owner_gen == 0 {
        return false;
    }
    let _guard = ClockRetentionGuard::lock();
    let slots = unsafe { &mut *RETAINED_GV100_RECOVERY.0.get() };
    for slot in slots.iter_mut() {
        if slot.occupied && slot.owner_gen == owner_gen {
            if !slot.reserved {
                return false;
            }
            slot.p0_baseline = p0_baseline;
            slot.pmu_volt = pmu_volt;
            slot.idle_pcie_gen = idle_pcie_gen;
            return true;
        }
    }
    false
}

#[cfg(test)]
fn update_gv100_recovery_for_owner(
    owner_gen: u64,
    p0_baseline: Option<nv_rs_core::gpu::gv100_p0_boost::SavedP0State>,
    pmu_volt: Option<PendingPmuVoltRestore>,
) -> bool {
    update_gv100_recovery_payload_for_owner(owner_gen, p0_baseline, pmu_volt, None)
}

/// Final one-time handoff when `owner_gen` leaves hardware (clean teardown, PCI removal,
/// or close):
/// - If no state is pending, frees the reserved slot cleanly and releases its `THIS_MODULE` pin.
/// - If P0, PMU VOLT, or idle PCIe link state remains pending, marks `reserved = false`, keeps
///   `module_pinned` held so `rmmod` returns `-EBUSY` instead of discarding the only recovery
///   baseline, and leaves the verified record durable for a matching re-probe at any PCI BDF.
/// - If the slot was already handed off (`!slot.reserved`) or a newer owner already claimed
///   it (`slot.owner_gen != owner_gen`), does nothing so a retired owner can never republish,
///   clear, or unpin a waiting or re-claimed record.
#[inline(never)]
fn handoff_gv100_recovery_payload_at_removal_with_hooks(
    owner_gen: u64,
    p0_baseline: Option<nv_rs_core::gpu::gv100_p0_boost::SavedP0State>,
    pmu_volt: Option<PendingPmuVoltRestore>,
    idle_pcie_gen: Option<nv_rs_core::gpu::pcie_bif::PcieSpeed>,
    module_put: fn(),
) {
    if owner_gen == 0 {
        return;
    }
    let need_put = {
        let _guard = ClockRetentionGuard::lock();
        let slots = unsafe { &mut *RETAINED_GV100_RECOVERY.0.get() };
        let mut put = false;
        for slot in slots.iter_mut() {
            if slot.occupied && slot.owner_gen == owner_gen {
                if !slot.reserved {
                    break;
                }
                if p0_baseline.is_none() && pmu_volt.is_none() && idle_pcie_gen.is_none() {
                    put = slot.module_pinned;
                    *slot = EMPTY_RETAINED_GV100;
                } else {
                    slot.p0_baseline = p0_baseline;
                    slot.pmu_volt = pmu_volt;
                    slot.idle_pcie_gen = idle_pcie_gen;
                    slot.reserved = false;
                }
                break;
            }
        }
        put
    };
    if need_put {
        module_put();
    }
}

#[cfg(test)]
fn handoff_gv100_recovery_at_removal_with_hooks(
    owner_gen: u64,
    p0_baseline: Option<nv_rs_core::gpu::gv100_p0_boost::SavedP0State>,
    pmu_volt: Option<PendingPmuVoltRestore>,
    module_put: fn(),
) {
    handoff_gv100_recovery_payload_at_removal_with_hooks(
        owner_gen,
        p0_baseline,
        pmu_volt,
        None,
        module_put,
    );
}

fn handoff_gv100_recovery_at_removal(
    owner_gen: u64,
    p0_baseline: Option<nv_rs_core::gpu::gv100_p0_boost::SavedP0State>,
    pmu_volt: Option<PendingPmuVoltRestore>,
    idle_pcie_gen: Option<nv_rs_core::gpu::pcie_bif::PcieSpeed>,
) {
    handoff_gv100_recovery_payload_at_removal_with_hooks(
        owner_gen,
        p0_baseline,
        pmu_volt,
        idle_pcie_gen,
        real_gv100_module_put,
    );
}

unsafe fn sync_durable_gv100_recovery(gpu: *mut KernelGpu) -> bool {
    unsafe {
        if !(*gpu).gv100_slot_owned.get() {
            return false;
        }
        let p0 = (*gpu).retained_gv100_p0.get();
        let volt = (*gpu).retained_gv100_pmu_volt.get();
        let pcie = (*gpu).retained_idle_pcie_gen.get();
        update_gv100_recovery_payload_for_owner((*gpu).gv100_owner_gen, p0, volt, pcie)
    }
}

#[derive(Clone, Copy)]
struct RetainedGp104Slot {
    occupied: bool,
    owner_gen: u64,
    silicon_uuid: [u8; 16],
    boot0: u32,
    reserved: bool,
    module_pinned: bool,
    recovery: Gp104PmuI2cRecovery,
}

const EMPTY_RETAINED_GP104: RetainedGp104Slot = RetainedGp104Slot {
    occupied: false,
    owner_gen: 0,
    silicon_uuid: [0u8; 16],
    boot0: 0,
    reserved: false,
    module_pinned: false,
    recovery: Gp104PmuI2cRecovery {
        sec2_root: 0,
        pramin_restore: 0,
        sec2_saved_irq: 0,
        sec2_completion: 0,
        flags: 0,
        gr_flags: 0,
    },
};

impl RetainedGp104Slot {
    #[inline(never)]
    fn clear(&mut self) {
        self.occupied = false;
        self.owner_gen = 0;
        self.silicon_uuid = [0u8; 16];
        self.boot0 = 0;
        self.reserved = false;
        self.module_pinned = false;
        self.recovery.clear();
    }

    #[inline(never)]
    fn init_reserved(&mut self, uuid: [u8; 16], boot0: u32, owner_gen: u64) {
        self.occupied = true;
        self.owner_gen = owner_gen;
        self.silicon_uuid = uuid;
        self.boot0 = boot0;
        self.reserved = true;
        self.module_pinned = true;
        self.recovery.clear();
    }
}

struct RetainedGp104Table(UnsafeCell<[RetainedGp104Slot; 32]>);
// SAFETY: all reads and writes to `RETAINED_GP104_RECOVERY` are serialized by `RETAINED_GP104_LOCK` (`Gp104RetentionGuard`).
unsafe impl Sync for RetainedGp104Table {}

static NEXT_GP104_OWNER_GEN: AtomicU64 = AtomicU64::new(1);
static RETAINED_GP104_LOCK: AtomicBool = AtomicBool::new(false);
static RETAINED_GP104_RECOVERY: RetainedGp104Table =
    RetainedGp104Table(UnsafeCell::new([EMPTY_RETAINED_GP104; 32]));

struct Gp104RetentionGuard;
impl Gp104RetentionGuard {
    fn lock() -> Self {
        while RETAINED_GP104_LOCK
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        Self
    }
}
impl Drop for Gp104RetentionGuard {
    fn drop(&mut self) {
        RETAINED_GP104_LOCK.store(false, Ordering::Release);
    }
}

/// PMC_BOOT_0 chip field (bits 20..28) of the two GP10x parts that run the
/// shared LS PMU board-power session: GP104 (0x134) and GP106 (0x136).
const fn is_gp10x_pmu_i2c_boot0(boot0: u32) -> bool {
    boot0 != u32::MAX && matches!((boot0 >> 20) & 0x1ff, 0x134 | 0x136)
}

/// # Safety
/// `gpu` must point to a valid `KernelGpu` for the active lease/probe call.
unsafe fn read_or_cached_gp104_silicon_uuid(gpu: *mut KernelGpu) -> Option<[u8; 16]> {
    // SAFETY: `gpu` is a valid live `KernelGpu` pointer; access follows the lease/retention lock discipline.
    unsafe {
        if let Some(u) = (*gpu).gp104_silicon_uuid.get() {
            return Some(u);
        }
        let pci = (*gpu).pci.as_ptr();
        let computed = nv_rs_core::rmapi::gpu::try_compute_gpu_uuid_from_fuses(|off| {
            let mut v = 0u32;
            (nv_rs_pci_read32(pci, off, &mut v) == 0).then_some(v)
        })
        .filter(|u| *u != [0u8; 16]);
        if computed.is_some() {
            (*gpu).gp104_silicon_uuid.set(computed);
        }
        computed
    }
}

fn has_any_waiting_gp104_recovery() -> bool {
    let _guard = Gp104RetentionGuard::lock();
    // SAFETY: caller holds `RETAINED_GP104_LOCK` via `Gp104RetentionGuard`.
    let slots = unsafe { &*RETAINED_GP104_RECOVERY.0.get() };
    slots.iter().any(|slot| slot.occupied && !slot.reserved)
}

fn has_any_other_or_waiting_gp104_recovery(owner_gen: u64) -> bool {
    let _guard = Gp104RetentionGuard::lock();
    // SAFETY: caller holds `RETAINED_GP104_LOCK` via `Gp104RetentionGuard`.
    let slots = unsafe { &*RETAINED_GP104_RECOVERY.0.get() };
    slots.iter().any(|slot| {
        slot.occupied
            && (!slot.reserved
                || (slot.owner_gen != owner_gen && !slot.recovery.is_clean()))
    })
}

fn has_other_reserved_gp104_recovery(
    silicon_uuid: [u8; 16],
    boot0: u32,
    owner_gen: u64,
) -> bool {
    if silicon_uuid == [0u8; 16] || owner_gen == 0 || !is_gp10x_pmu_i2c_boot0(boot0) {
        return false;
    }
    let _guard = Gp104RetentionGuard::lock();
    // SAFETY: caller holds `RETAINED_GP104_LOCK` via `Gp104RetentionGuard`.
    let slots = unsafe { &*RETAINED_GP104_RECOVERY.0.get() };
    slots.iter().any(|slot| {
        slot.occupied
            && slot.reserved
            && slot.silicon_uuid == silicon_uuid
            && slot.boot0 == boot0
            && slot.owner_gen != owner_gen
    })
}

/// Decide a warm first-open's same-die recovery action from one locked view
/// of the retained table: defer with `-EBUSY` while another owner still
/// reserves this die, otherwise claim a matching waiting record atomically.
/// A handoff that lands between an earlier reservation probe and this call is
/// therefore observed either as reserved (defer) or as waiting (claim), never
/// skipped using a stale pre-handoff flag.
fn claim_or_defer_same_die_gp104_recovery(
    silicon_uuid: [u8; 16],
    boot0: u32,
    owner_gen: u64,
) -> Result<Option<Gp104PmuI2cRecovery>, i32> {
    if silicon_uuid == [0u8; 16] || owner_gen == 0 || !is_gp10x_pmu_i2c_boot0(boot0) {
        return Ok(None);
    }
    let _guard = Gp104RetentionGuard::lock();
    // SAFETY: caller holds `RETAINED_GP104_LOCK` via `Gp104RetentionGuard`.
    let slots = unsafe { &mut *RETAINED_GP104_RECOVERY.0.get() };
    if slots.iter().any(|slot| {
        slot.occupied
            && slot.reserved
            && slot.silicon_uuid == silicon_uuid
            && slot.boot0 == boot0
            && slot.owner_gen != owner_gen
    }) {
        return Err(-16);
    }
    for slot in slots.iter_mut() {
        if slot.occupied
            && !slot.reserved
            && slot.silicon_uuid == silicon_uuid
            && slot.boot0 == boot0
        {
            if slot.owner_gen > owner_gen {
                break;
            }
            slot.owner_gen = owner_gen;
            slot.reserved = true;
            return Ok(Some(slot.recovery));
        }
    }
    Ok(None)
}

fn update_gp104_recovery_for_owner_locked(owner_gen: u64, rec: Gp104PmuI2cRecovery) -> bool {
    if owner_gen == 0 {
        return false;
    }
    // SAFETY: caller holds `RETAINED_GP104_LOCK` via `Gp104RetentionGuard`.
    let slots = unsafe { &mut *RETAINED_GP104_RECOVERY.0.get() };
    for slot in slots.iter_mut() {
        if slot.occupied && slot.owner_gen == owner_gen {
            if !slot.reserved {
                return false;
            }
            rec.write_into_slot(&mut slot.recovery);
            return true;
        }
    }
    false
}

fn reserve_gp104_recovery_slot_with_hooks(
    silicon_uuid: [u8; 16],
    boot0: u32,
    owner_gen: u64,
    module_get: fn() -> bool,
    module_put: fn(),
) -> (bool, Option<Gp104PmuI2cRecovery>) {
    if silicon_uuid == [0u8; 16] || owner_gen == 0 || !is_gp10x_pmu_i2c_boot0(boot0) {
        return (false, None);
    }
    if !module_get() {
        return (false, None);
    }
    let (result, need_put) = {
        let _guard = Gp104RetentionGuard::lock();
        // SAFETY: caller holds `RETAINED_GP104_LOCK` via `Gp104RetentionGuard`.
        let slots = unsafe { &mut *RETAINED_GP104_RECOVERY.0.get() };
        let mut outcome = None;
        for slot in slots.iter_mut() {
            if slot.occupied && slot.silicon_uuid == silicon_uuid && slot.boot0 == boot0 {
                if slot.owner_gen > owner_gen || (slot.reserved && slot.owner_gen != owner_gen) {
                    outcome = Some(((false, None), true));
                } else {
                    let already_pinned = slot.module_pinned;
                    slot.owner_gen = owner_gen;
                    slot.reserved = true;
                    slot.module_pinned = true;
                    outcome = Some(((true, Some(slot.recovery)), already_pinned));
                }
                break;
            }
        }
        if let Some(res) = outcome {
            res
        } else {
            let mut allocated = false;
            for slot in slots.iter_mut() {
                if !slot.occupied {
                    slot.init_reserved(silicon_uuid, boot0, owner_gen);
                    allocated = true;
                    break;
                }
            }
            if allocated {
                ((true, None), false)
            } else {
                ((false, None), true)
            }
        }
    };
    if need_put {
        module_put();
    }
    result
}

fn reserve_gp104_recovery_slot_for_owner(
    silicon_uuid: [u8; 16],
    boot0: u32,
    owner_gen: u64,
) -> (bool, Option<Gp104PmuI2cRecovery>) {
    reserve_gp104_recovery_slot_with_hooks(
        silicon_uuid,
        boot0,
        owner_gen,
        real_gv100_module_get,
        real_gv100_module_put,
    )
}

fn claim_retained_gp104_recovery_on_probe(
    silicon_uuid: Option<[u8; 16]>,
    boot0: u32,
    owner_gen: u64,
) -> Option<Gp104PmuI2cRecovery> {
    if owner_gen == 0 || !is_gp10x_pmu_i2c_boot0(boot0) {
        return None;
    }
    let uuid = silicon_uuid.filter(|u| *u != [0u8; 16])?;
    let _guard = Gp104RetentionGuard::lock();
    // SAFETY: caller holds `RETAINED_GP104_LOCK` via `Gp104RetentionGuard`.
    let slots = unsafe { &mut *RETAINED_GP104_RECOVERY.0.get() };
    for slot in slots.iter_mut() {
        if slot.occupied && !slot.reserved && slot.silicon_uuid == uuid && slot.boot0 == boot0 {
            if slot.owner_gen > owner_gen {
                break;
            }
            slot.owner_gen = owner_gen;
            slot.reserved = true;
            return Some(slot.recovery);
        }
    }
    None
}

fn release_clean_gp104_slot_locked(owner_gen: u64) -> bool {
    if owner_gen == 0 {
        return false;
    }
    // SAFETY: caller holds `RETAINED_GP104_LOCK` via `Gp104RetentionGuard`.
    let slots = unsafe { &mut *RETAINED_GP104_RECOVERY.0.get() };
    for slot in slots.iter_mut() {
        if slot.occupied && slot.owner_gen == owner_gen {
            if !slot.reserved {
                return false;
            }
            let was_pinned = slot.module_pinned;
            slot.clear();
            return was_pinned;
        }
    }
    false
}

fn handoff_gp104_recovery_at_removal_with_hooks(
    owner_gen: u64,
    rec: Gp104PmuI2cRecovery,
    module_put: fn(),
) {
    if owner_gen == 0 {
        return;
    }
    let need_put = {
        let _guard = Gp104RetentionGuard::lock();
        // SAFETY: caller holds `RETAINED_GP104_LOCK` via `Gp104RetentionGuard`.
        let slots = unsafe { &mut *RETAINED_GP104_RECOVERY.0.get() };
        let mut put = false;
        for slot in slots.iter_mut() {
            if slot.occupied && slot.owner_gen == owner_gen {
                if !slot.reserved {
                    break;
                }
                if rec.is_clean() {
                    put = slot.module_pinned;
                    slot.clear();
                } else {
                    rec.write_into_slot(&mut slot.recovery);
                    slot.reserved = false;
                }
                break;
            }
        }
        put
    };
    if need_put {
        module_put();
    }
}

fn handoff_gp104_recovery_at_removal(owner_gen: u64, rec: Gp104PmuI2cRecovery) {
    handoff_gp104_recovery_at_removal_with_hooks(owner_gen, rec, real_gv100_module_put);
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Gp104VerifiedResetView {
    retired: bool,
    requires_reset_evidence: bool,
    other_reserved: bool,
}

/// Decide retirement for a verified cold-reset observation against one locked
/// view of the retained table. A concurrent handoff can therefore only be seen
/// either as an active reservation (defer) or as a waiting record (retire or
/// keep for evidence), never as a stale mix of both.
fn gp104_verified_reset_view_with_hooks(
    silicon_uuid: Option<[u8; 16]>,
    boot0: u32,
    owner_gen: u64,
    module_put: fn(),
) -> Gp104VerifiedResetView {
    let mut view = Gp104VerifiedResetView::default();
    if owner_gen == 0 || !is_gp10x_pmu_i2c_boot0(boot0) {
        return view;
    }
    let Some(uuid) = silicon_uuid.filter(|u| *u != [0u8; 16]) else {
        return view;
    };
    let (result, need_put) = {
        let _guard = Gp104RetentionGuard::lock();
        // SAFETY: caller holds `RETAINED_GP104_LOCK` via `Gp104RetentionGuard`.
        let slots = unsafe { &mut *RETAINED_GP104_RECOVERY.0.get() };
        let mut need_put = false;
        for slot in slots.iter_mut() {
            if !slot.occupied || slot.silicon_uuid != uuid || slot.boot0 != boot0 {
                continue;
            }
            if slot.reserved {
                if slot.owner_gen != owner_gen {
                    view.other_reserved = true;
                }
                continue;
            }
            if slot.owner_gen > owner_gen {
                continue;
            }
            if slot.recovery.requires_reset_evidence() {
                view.requires_reset_evidence = true;
                continue;
            }
            if !view.retired {
                need_put |= slot.module_pinned;
                slot.clear();
                view.retired = true;
            }
        }
        (view, need_put)
    };
    if need_put {
        module_put();
    }
    result
}

fn gp104_verified_reset_view(
    silicon_uuid: Option<[u8; 16]>,
    boot0: u32,
    owner_gen: u64,
) -> Gp104VerifiedResetView {
    gp104_verified_reset_view_with_hooks(
        silicon_uuid,
        boot0,
        owner_gen,
        real_gv100_module_put,
    )
}

#[cfg(test)]
fn retire_waiting_gp104_recovery_after_verified_reset_with_hooks(
    silicon_uuid: Option<[u8; 16]>,
    boot0: u32,
    owner_gen: u64,
    module_put: fn(),
) -> bool {
    gp104_verified_reset_view_with_hooks(silicon_uuid, boot0, owner_gen, module_put).retired
}

/// Retries restoring any retained GV100 P0 baseline during device teardown while the PCI
/// operation mutex is held and BAR0 is still mapped, then hands off any remaining pending
/// P0 baseline or PMU VOLT rollback once into `RETAINED_GV100_RECOVERY` (consuming the
/// removing owner's local copy so a delayed final `close_resources` can never republish
/// stale state after a re-probe) or frees the reservation when completely clean.
///
/// Returns:
/// - `0` when no GV100 P0, PMU VOLT, or idle PCIe recovery remains pending;
/// - `-5` (`-EIO`) when GV100 P0 restoration remained `Incomplete` or a GV100 PCIe
///   target was handed off to the durable recovery table;
/// - `-11` (`-EAGAIN`) when P0 clocks are restored but a raised PMU VOLT override still
///   awaits a live PMU session to step voltage back down (rollback record handed off);
/// - `-121` (`-EREMOTEIO`) when only a per-GPU idle PCIe link restore remained
///   unconfirmed on a non-GV100 chip; the target is not retained after removal.
/// # Safety
/// `storage` is a live `KernelGpu` whose owner holds the serialized operation lock
/// before `nv_rs_pci_mark_removed` tears down register access.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_retry_gv100_p0_restore(storage: *mut KernelGpu) -> i32 {
    // SAFETY: the caller holds the operation lock for the live GPU and its BAR0 mapping.
    unsafe {
        if !valid(storage) {
            return -22;
        }
        if (*storage).retained_gv100_pmu_volt.get().is_none()
            && let Some(saved_p0) = (*storage).retained_gv100_p0.get()
        {
            let mut io = DirectPciRegIo((*storage).pci.as_ptr());
            if nv_rs_core::gpu::gv100_p0_boost::restore_gv100_p0(
                &mut io,
                saved_p0,
                |us| nv_rs_os_busy_us(us),
            ) == nv_rs_core::gpu::gv100_p0_boost::P0RestoreOutcome::Restored
            {
                (*storage).retained_gv100_p0.set(None);
            }
        }
        let mut pcie_pending = false;
        if let Some(orig_speed) = (*storage).retained_idle_pcie_gen.get() {
            let mut io = DirectPciRegIo((*storage).pci.as_ptr());
            let bif = nv_rs_core::gpu::pcie_bif::PcieBifState::new(
                nv_rs_core::gpu::pcie_bif::PcieSpeed::Gen3,
            );
            let (mut restored, clean_shortfall) = match bif
                .transition_link_speed_with_retrain_tracked(
                    &mut io,
                    orig_speed,
                    orig_speed,
                    (*storage).architecture == 0x13,
                    |us| nv_rs_os_busy_us(us),
                ) {
                Ok((_, after)) => (after >= orig_speed, after < orig_speed),
                Err(_) => (false, false),
            };
            // Retry the same link-change command through the bounded PEX sequence
            // only after a clean config-mirror shortfall. A failed rollback or any
            // other transition error must not start another link change.
            if clean_shortfall && (*storage).architecture == 0x13 {
                restored = matches!(
                    bif.force_link_speed_with_pex(&mut io, orig_speed, |us| nv_rs_os_busy_us(us)),
                    Ok(after) if after >= orig_speed
                );
            }
            if restored {
                (*storage).retained_idle_pcie_gen.set(None);
            } else {
                pcie_pending = true;
            }
        }
        let rem_p0 = (*storage).retained_gv100_p0.take();
        let rem_volt = (*storage).retained_gv100_pmu_volt.take();
        let slot_owned = (*storage).gv100_slot_owned.replace(false);
        // Only a GV100 recovery slot can hand its pending target off to the
        // durable table; a per-GPU target stays on the storage until removal
        // releases it and is reported separately below.
        let rem_pcie = if slot_owned {
            (*storage).retained_idle_pcie_gen.take()
        } else {
            None
        };
        if slot_owned {
            handoff_gv100_recovery_at_removal(
                (*storage).gv100_owner_gen,
                rem_p0,
                rem_volt,
                rem_pcie,
            );
        }
        removal_recovery_status(
            rem_p0.is_some(),
            rem_volt.is_some(),
            rem_pcie.is_some(),
            pcie_pending,
        )
    }
}

/// Retries restoring any retained GP100 HBMPLL stock baseline during device teardown
/// while the PCI operation mutex is held and BAR0 is still mapped.
/// Returns `0` when no restore was pending or restore succeeded, or `-5` (`-EIO`) when
/// restore failed (in which case the stock coefficient is persisted in `RETAINED_GP100_BASELINES`
/// so it outlives `KernelGpu` storage across removal/re-probe).
/// # Safety
/// `storage` is a live `KernelGpu` whose owner holds the serialized operation lock
/// before `nv_rs_pci_mark_removed` tears down register access.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_retry_gp100_hbm_restore(storage: *mut KernelGpu) -> i32 {
    // SAFETY: Caller guarantees `storage` is a live `KernelGpu` under the serialized operation lock; `valid(storage)` checks pointer alignment and non-null.
    unsafe {
        if !valid(storage) {
            return -22;
        }
        let baseline = (&*ptr::addr_of!((*storage).gp100_hbm_baseline)).load(Ordering::Acquire);
        if baseline == 0 {
            return 0;
        }
        let mut io = DirectPciRegIo((*storage).pci.as_ptr());
        if nv_rs_core::gpu::hbm_clock::restore_hbm_for_profile(
            &mut io,
            &nv_rs_core::gpu::hbm_clock::PROFILE_GP100,
            nv_rs_core::gpu::hbm_clock::HbmCoeff(baseline),
            |us| nv_rs_os_busy_us(us),
        ) {
            (&*ptr::addr_of!((*storage).gp100_hbm_baseline)).store(0, Ordering::Release);
            if let Some(id) = (*storage).pci_identity {
                let dsn = (*storage).pci_dsn.load(Ordering::Acquire);
                clear_retained_gp100_baseline(id, dsn, (*storage).boot.boot0);
            }
            0
        } else {
            if let Some(id) = (*storage).pci_identity {
                let dsn = (*storage).pci_dsn.load(Ordering::Acquire);
                let _ = retain_gp100_baseline_for_identity(
                    id,
                    dsn,
                    (*storage).boot.boot0,
                    baseline,
                );
            }
            -5
        }
    }
}

/// Begin S3 (`action = 1`, Standby) or S4 (`action = 0`, Hibernate) suspend.
/// Returns `1` when caller must perform hardware/modeset suspend, `0` when
/// already suspended (nested refcount incremented), or negative errno.
/// # Safety
/// `storage` is a live `KernelGpu` owned by the PCI driver.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_pm_suspend_begin(
    storage: *mut KernelGpu,
    action: u32,
    runtime_was_active: bool,
    out_gpu_id: *mut u32,
) -> i32 {
    unsafe {
        if !valid(storage) {
            return -22;
        }
        let Some(pm_action) = PmAction::from_u32(action) else {
            return -22;
        };
        let state = (&*ptr::addr_of!((*storage).lifetime)).load(Ordering::Acquire);
        if state & (REMOVED | CLOSED) != 0 {
            return -19;
        }
        let gpu_id = (*storage).pci_identity.map_or(0, PciIdentity::gpu_id);
        if !out_gpu_id.is_null() {
            ptr::write(out_gpu_id, gpu_id);
        }
        match (&*ptr::addr_of!((*storage).pm)).begin_suspend(pm_action, runtime_was_active) {
            Ok(SuspendDecision::Nested) => 0,
            Ok(SuspendDecision::Perform) => 1,
            Err(errno) => errno,
        }
    }
}

/// Roll back a failed suspend transition.
/// # Safety
/// `storage` is a live `KernelGpu` owned by the PCI driver.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_pm_suspend_rollback(storage: *mut KernelGpu) {
    unsafe {
        if !valid(storage) {
            return;
        }
        (&*ptr::addr_of!((*storage).pm)).rollback_suspend();
    }
}

/// Begin S3/S4 resume. Returns `1` when caller must restore PCI/hardware and
/// call `nv_rs_gpu_pm_resume_finish`, `0` for no-op / nested remaining, or `< 0`.
/// # Safety
/// `storage` is a live `KernelGpu` owned by the PCI driver.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_pm_resume_begin(
    storage: *mut KernelGpu,
    out_flags: *mut u32,
    out_gpu_id: *mut u32,
) -> i32 {
    unsafe {
        if !valid(storage) {
            return -22;
        }
        let state = (&*ptr::addr_of!((*storage).lifetime)).load(Ordering::Acquire);
        if state & (REMOVED | CLOSED) != 0 {
            return -19;
        }
        if !out_gpu_id.is_null() {
            let gpu_id = (*storage).pci_identity.map_or(0, PciIdentity::gpu_id);
            ptr::write(out_gpu_id, gpu_id);
        }
        match (&*ptr::addr_of!((*storage).pm)).begin_resume() {
            ResumeDecision::AlreadyRunning | ResumeDecision::NestedRemaining => {
                if !out_flags.is_null() {
                    ptr::write(out_flags, 0);
                }
                0
            }
            ResumeDecision::Perform {
                from_hibernate,
                restart_runtime,
            } => {
                if !out_flags.is_null() {
                    let mut flags = 0u32;
                    if from_hibernate {
                        flags |= PM_RESUME_FLAG_FROM_HIBERNATE;
                    }
                    if restart_runtime {
                        flags |= PM_RESUME_FLAG_RESTART_RUNTIME;
                    }
                    ptr::write(out_flags, flags);
                }
                1
            }
        }
    }
}

/// The PM core resumes the GPU from S3/S4 (`.resume`, `.restore`): a P100 that `gp100_cold_post`
/// started may be cold again. Not part of `nv_rs_gpu_pm_resume_begin`, which also brings a GPU
/// back whose suspend failed. Called before it, so that a resume that fails keeps the permission
/// for the retry.
/// # Safety
/// `storage` is a live `KernelGpu` owned by the PCI driver.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_pm_system_slept(storage: *mut KernelGpu) {
    // SAFETY: the caller keeps `storage` live, and its identity does not change after probe.
    unsafe {
        if !valid(storage) {
            return;
        }
        if let Some(identity) = (*storage).pci_identity {
            nv_rs_core::gpu::gp100_cold_post::DeviceLatch::new(identity.domain_bus_device())
                .system_resume();
        }
    }
}

/// Complete S3/S4 resume after hardware & runtime engines are back online.
/// # Safety
/// `storage` is a live `KernelGpu` owned by the PCI driver.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_pm_resume_finish(storage: *mut KernelGpu) {
    unsafe {
        if !valid(storage) {
            return;
        }
        (&*ptr::addr_of!((*storage).pm)).finish_resume();
    }
}

/// Record a failed S3/S4 resume that left the device powered down in D3hot,
/// preserving suspended / `restart_runtime` state so a subsequent system or
/// runtime resume retries power-on cleanly.
/// # Safety
/// `storage` is a live `KernelGpu` owned by the PCI driver.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_pm_resume_fail(storage: *mut KernelGpu) {
    unsafe {
        if !valid(storage) {
            return;
        }
        (&*ptr::addr_of!((*storage).pm)).fail_resume();
    }
}

/// The references that count against a runtime suspend: all but the first-open `GpuLease` of
/// the parked `nvidia_rs_rtN` worker, which the suspend retires. A live GPU has at least its
/// owner's reference, so none is an error.
///
/// The GV100 worker also parks with its `LockedGpuRegisters`. The lease in that guard must
/// count: the guard holds the operation lock, and `nv_rs_gpu_pm_verify_alive` would wait for
/// it before the suspend stops the worker. A GV100 that was opened therefore stays in D0.
#[inline]
const fn effective_runtime_suspend_refs(refs: u32, worker_parked: bool) -> Result<u32, i32> {
    match refs {
        0 => Err(-22),
        2.. if worker_parked => Ok(refs - 1),
        _ => Ok(refs),
    }
}

/// RTD3 dynamic runtime suspend (`nv_pmops_runtime_suspend` -> `rm_transition_dynamic_power`).
/// Returns `1` to perform D3 transition, `0` for no-op, `-11` (`-EAGAIN`) if
/// active leases hold the GPU, or negative errno.
/// # Safety
/// `storage` is a live `KernelGpu` owned by the PCI driver, and `worker_parked` is
/// `nv_rs_gpu_owner_runtime_pm_parked()` of its owner.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_pm_runtime_suspend(
    storage: *mut KernelGpu,
    runtime_was_active: bool,
    worker_parked: *const AtomicBool,
) -> i32 {
    // SAFETY: the caller keeps `storage` and the owner that `worker_parked` points into live, and
    // the worker only accesses that flag atomically.
    unsafe {
        if !valid(storage) {
            return -22;
        }
        let state = (&*ptr::addr_of!((*storage).lifetime)).load(Ordering::Acquire);
        if state & (REMOVED | CLOSED) != 0 {
            return -19;
        }
        // After the references: a retiring worker clears the flag before it drops its lease, so
        // a set flag means that `state` counts that lease.
        let parked = (*worker_parked).load(Ordering::Acquire);
        let effective_refs = match effective_runtime_suspend_refs(state & REFERENCES, parked) {
            Ok(refs) => refs,
            Err(errno) => return errno,
        };
        let pm = &*ptr::addr_of!((*storage).pm);
        let _ = pm.evaluate_rtd3_policy(0, effective_refs);
        match pm.runtime_suspend(effective_refs, runtime_was_active) {
            Ok(RuntimeSuspendDecision::Noop) => 0,
            Ok(RuntimeSuspendDecision::Perform) => 1,
            Err(errno) => errno,
        }
    }
}

/// Begin RTD3 dynamic runtime resume (`nv_pmops_runtime_resume`).
/// Returns `1` when caller must restore D0, recover retained DMA, restart runtime
/// engines if `out_flags & PM_RESUME_FLAG_RESTART_RUNTIME`, and then call
/// `nv_rs_gpu_pm_runtime_resume_finish`; `0` for no-op; or `< 0`.
/// Preserves `PM_FLAG_RUNTIME_SUSPENDED` and `PM_FLAG_RUNTIME_ENGINES_SAVED` until
/// `nv_rs_gpu_pm_runtime_resume_finish` is called so a failed power-on / retained-DMA
/// recovery can be retried on a subsequent runtime resume.
/// # Safety
/// `storage` is a live `KernelGpu` owned by the PCI driver.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_pm_runtime_resume_begin(
    storage: *mut KernelGpu,
    out_flags: *mut u32,
) -> i32 {
    unsafe {
        if !valid(storage) {
            return -22;
        }
        let state = (&*ptr::addr_of!((*storage).lifetime)).load(Ordering::Acquire);
        if state & (REMOVED | CLOSED) != 0 {
            return -19;
        }
        let pm = &*ptr::addr_of!((*storage).pm);
        let from_system = pm.flags() & PM_FLAG_RESUME_FAILED != 0;
        match pm.begin_runtime_resume() {
            RuntimeResumeDecision::Noop => {
                if !out_flags.is_null() {
                    ptr::write(out_flags, 0);
                }
                0
            }
            RuntimeResumeDecision::Perform { restart_runtime } => {
                if !out_flags.is_null() {
                    let mut flags = if restart_runtime {
                        PM_RESUME_FLAG_RESTART_RUNTIME
                    } else {
                        0
                    };
                    if from_system {
                        flags |= PM_RESUME_FLAG_FROM_SYSTEM;
                    }
                    ptr::write(out_flags, flags);
                }
                1
            }
        }
    }
}

/// Complete RTD3 dynamic runtime resume after PCI power-on and retained-DMA recovery succeed.
/// # Safety
/// `storage` is a live `KernelGpu` owned by the PCI driver.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_pm_runtime_resume_finish(storage: *mut KernelGpu) {
    unsafe {
        if !valid(storage) {
            return;
        }
        (&*ptr::addr_of!((*storage).pm)).finish_runtime_resume();
    }
}

/// RTD3 dynamic runtime resume (`nv_pmops_runtime_resume`), committing immediately.
/// Returns `1` when caller must restore D0 and restart runtime engines if
/// `out_flags & PM_RESUME_FLAG_RESTART_RUNTIME`, `0` for no-op, or `< 0`.
/// # Safety
/// `storage` is a live `KernelGpu` owned by the PCI driver.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_pm_runtime_resume(
    storage: *mut KernelGpu,
    out_flags: *mut u32,
) -> i32 {
    unsafe {
        if !valid(storage) {
            return -22;
        }
        let state = (&*ptr::addr_of!((*storage).lifetime)).load(Ordering::Acquire);
        if state & (REMOVED | CLOSED) != 0 {
            return -19;
        }
        match (&*ptr::addr_of!((*storage).pm)).runtime_resume() {
            RuntimeResumeDecision::Noop => {
                if !out_flags.is_null() {
                    ptr::write(out_flags, 0);
                }
                0
            }
            RuntimeResumeDecision::Perform { restart_runtime } => {
                if !out_flags.is_null() {
                    let flags = if restart_runtime {
                        PM_RESUME_FLAG_RESTART_RUNTIME
                    } else {
                        0
                    };
                    ptr::write(out_flags, flags);
                }
                1
            }
        }
    }
}

/// Query whether the GPU is currently in system S3/S4 suspend.
/// # Safety
/// `storage` is a live `KernelGpu` or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_pm_is_suspended(storage: *const KernelGpu) -> bool {
    unsafe {
        if !valid(storage) {
            return false;
        }
        (&*ptr::addr_of!((*storage).pm)).is_suspended()
    }
}

/// Query whether the GPU is currently in RTD3 runtime suspend.
/// # Safety
/// `storage` is a live `KernelGpu` or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_pm_is_runtime_suspended(storage: *const KernelGpu) -> bool {
    unsafe {
        if !valid(storage) {
            return false;
        }
        (&*ptr::addr_of!((*storage).pm)).is_runtime_suspended()
    }
}

/// Query whether a prior system S3/S4 resume failed before restoring hardware to D0
/// (`PM_FLAG_RESUME_FAILED`). Used by `nv_rs_pmops_prepare` with `DPM_FLAG_SMART_PREPARE`
/// to disable `direct_complete` so the next system suspend/resume cycle retries resume.
/// # Safety
/// `storage` is a live `KernelGpu` or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_pm_has_resume_failed(storage: *const KernelGpu) -> bool {
    unsafe {
        if !valid(storage) {
            return false;
        }
        (&*ptr::addr_of!((*storage).pm)).has_resume_failed()
    }
}

/// Read the wrapping count of committed system and runtime resumes.
/// # Safety
/// `storage` is null or a live `KernelGpu` pinned by the PCI device group callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_pm_resume_count(storage: *const KernelGpu) -> u32 {
    if !valid(storage) {
        return 0;
    }
    // SAFETY: The caller pins storage, and transitions() only reads an atomic in pm.
    unsafe { (&*ptr::addr_of!((*storage).pm)).transitions() }
}

/// Read the immutable architecture and implementation packed as in PMC_BOOT_42.
/// # Safety
/// `storage` is null or a live `KernelGpu` pinned by the PCI device group callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_chip_id(storage: *const KernelGpu) -> u32 {
    if !valid(storage) {
        return 0;
    }
    // SAFETY: The caller pins storage, and the boot registers are immutable since probe.
    let boot = unsafe { (*storage).boot };
    nv_rs_core::gpu::chip_arch::BootId::decode(boot.boot0, boot.boot42).chip_id
}

/// Returns true for GPUs bound solely for read-only diagnostics (Kepler GK10x,
/// whose first open refuses with `-EOPNOTSUPP` before enabling PCI Bus Master).
/// PM resume and AER recovery must not enable Bus Master for these devices.
/// # Safety
/// `storage` is a live `KernelGpu` or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_is_diagnostic_only(storage: *const KernelGpu) -> bool {
    unsafe {
        if !valid(storage) {
            return false;
        }
        let (Ok(arch), Ok(impl_id)) = (
            u8::try_from((*storage).architecture),
            u8::try_from((*storage).implementation),
        ) else {
            return false;
        };
        nv_rs_core::gpu::legacy_hal::chip::profile_for_arch_impl(arch, impl_id)
            .is_some_and(|p| p.id.is_kepler())
    }
}

const _: () = assert!(mem::size_of::<ProbeInfo>() == 20);

/// Serialize users of `RETAINED_GP104_RECOVERY` across the PM tests and the DMA fixture.
#[cfg(test)]
pub(crate) fn gp104_recovery_table() -> std::sync::MutexGuard<'static, ()> {
    static TABLE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    TABLE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Serialize users of `RETAINED_LEGACY_PCIE_SLOTS` across the PM tests and adapter fixtures.
#[cfg(test)]
pub(crate) fn legacy_pcie_restore_table() -> std::sync::MutexGuard<'static, ()> {
    static TABLE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    TABLE.lock().unwrap_or_else(|e| e.into_inner())
}

#[inline(never)]
fn empty_pending_legacy_pcie() -> nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore {
    EMPTY_PENDING_LEGACY_PCIE
}

const EMPTY_PENDING_LEGACY_PCIE: nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore =
    nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore {
        xp_dl_mgr_0: None,
        xve_priv_xv_0: None,
        xve_aspm: None,
        xve_lcs2: None,
        xve_dev_ctrl: None,
        upstream_tls: None,
        upstream_port: None,
        recovery_retrain_to: None,
        recovery_cfg0_width: None,
        prereq_cfg0_rate: None,
        generic_retrain_to: None,
        prereq_mask: 0,
        prereq_vals: [0; 9],
        pex_fallback: false,
        pex_hold_written: false,
        hold_only: false,
    };

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UpstreamPortProbe {
    /// Upstream PCIe bridge identity read cleanly.
    Verified(nv_rs_core::gpu::pcie_bif::UpstreamPortId),
    /// Endpoint is verified to have no PCIe upstream bridge (`-ENODEV`).
    Absent,
    /// Upstream bridge identity read failed (`-EIO` on DSN read or removed handle).
    /// Carries the bridge's in-memory BDF key when available so unrelated ports are not blocked.
    ReadFailed { bdf_key: Option<u64> },
}

fn upstream_port_matches_failed_probe(
    port: Option<nv_rs_core::gpu::pcie_bif::UpstreamPortId>,
    failed_bdf: Option<u64>,
) -> bool {
    match (port, failed_bdf) {
        (Some(p), Some(bdf)) => p.bdf_key == bdf,
        _ => true,
    }
}

fn upstream_port_matches_renumbered(
    old: Option<nv_rs_core::gpu::pcie_bif::UpstreamPortId>,
    cur: nv_rs_core::gpu::pcie_bif::UpstreamPortId,
) -> bool {
    let Some(old) = old else {
        return false;
    };
    old.dsn != 0
        && cur.dsn != 0
        && old.dsn == cur.dsn
        && old.vid_did != 0
        && old.vid_did == cur.vid_did
}

fn upstream_port_matches_slot(
    slot: &RetainedLegacyPcieSlot,
    cur: nv_rs_core::gpu::pcie_bif::UpstreamPortId,
    new_owner_gen: u64,
) -> bool {
    if slot.pending.upstream_port == Some(cur) {
        return true;
    }
    (slot.owner_gen == 0 || slot.owner_gen != new_owner_gen)
        && upstream_port_matches_renumbered(slot.pending.upstream_port, cur)
}

fn upstream_port_same_bridge(
    a: Option<nv_rs_core::gpu::pcie_bif::UpstreamPortId>,
    b: Option<nv_rs_core::gpu::pcie_bif::UpstreamPortId>,
) -> bool {
    match (a, b) {
        (Some(pa), Some(pb)) => pa == pb || upstream_port_matches_renumbered(Some(pa), pb),
        (None, None) => true,
        _ => false,
    }
}

fn find_matching_upstream_slot<F>(
    slots: &[RetainedLegacyPcieSlot; RETAINED_LEGACY_PCIE_SLOTS],
    cur: nv_rs_core::gpu::pcie_bif::UpstreamPortId,
    new_owner_gen: u64,
    mut pred: F,
) -> Option<usize>
where
    F: FnMut(usize, &RetainedLegacyPcieSlot) -> bool,
{
    slots
        .iter()
        .enumerate()
        .position(|(i, s)| s.occupied && s.pending.upstream_port == Some(cur) && pred(i, s))
        .or_else(|| {
            slots.iter().enumerate().position(|(i, s)| {
                s.occupied && upstream_port_matches_slot(s, cur, new_owner_gen) && pred(i, s)
            })
        })
}

fn upstream_port_reduced_dsn_uncertain(
    old: Option<nv_rs_core::gpu::pcie_bif::UpstreamPortId>,
    cur: nv_rs_core::gpu::pcie_bif::UpstreamPortId,
) -> bool {
    old.is_some_and(|old_port| {
        old_port.bdf_key != 0
            && old_port.bdf_key == cur.bdf_key
            && old_port.vid_did == cur.vid_did
            && old_port.dsn != 0
            && cur.dsn == 0
    })
}

fn has_reduced_dsn_upstream_slot(
    slots: &[RetainedLegacyPcieSlot; RETAINED_LEGACY_PCIE_SLOTS],
    cur: nv_rs_core::gpu::pcie_bif::UpstreamPortId,
) -> bool {
    slots.iter().any(|s| {
        s.occupied
            && s.pending.upstream_tls.is_some()
            && upstream_port_reduced_dsn_uncertain(s.pending.upstream_port, cur)
    })
}

fn upstream_port_physically_replaced(
    old: Option<nv_rs_core::gpu::pcie_bif::UpstreamPortId>,
    cur: nv_rs_core::gpu::pcie_bif::UpstreamPortId,
) -> bool {
    let Some(old) = old else {
        return false;
    };
    if old.bdf_key == 0 || old.bdf_key != cur.bdf_key {
        return false;
    }
    let dsn_mismatch = old.dsn != 0 && cur.dsn != 0 && old.dsn != cur.dsn;
    let vid_did_mismatch = old.vid_did != 0 && cur.vid_did != 0 && old.vid_did != cur.vid_did;
    dsn_mismatch || vid_did_mismatch
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BridgePresence {
    Present,
    Absent,
    Unverified,
}

fn real_bridge_identity_present(
    port: nv_rs_core::gpu::pcie_bif::UpstreamPortId,
) -> BridgePresence {
    if port.vid_did == 0 || port.vid_did == u32::MAX {
        return BridgePresence::Unverified;
    }
    // SAFETY: Read-only PCI-wide bridge identity check; always called outside `LegacyPcieRetentionGuard`.
    let rc = unsafe { nv_rs_pci_bridge_identity_present(port.vid_did, port.dsn) };
    if rc > 0 {
        BridgePresence::Present
    } else if rc == 0 {
        BridgePresence::Absent
    } else {
        BridgePresence::Unverified
    }
}

#[cfg(test)]
fn test_bridge_absent(_port: nv_rs_core::gpu::pcie_bif::UpstreamPortId) -> BridgePresence {
    BridgePresence::Absent
}

fn upstream_port_proven_replaced(
    old: Option<nv_rs_core::gpu::pcie_bif::UpstreamPortId>,
    cur: nv_rs_core::gpu::pcie_bif::UpstreamPortId,
    absent_ids: &[(u32, u64)],
) -> bool {
    let Some(old_port) = old else {
        return false;
    };
    upstream_port_physically_replaced(Some(old_port), cur)
        && absent_ids
            .iter()
            .any(|&(vid_did, dsn)| vid_did == old_port.vid_did && dsn == old_port.dsn)
}

const MAX_PROVEN_ABSENT_BRIDGES: usize = 8;

/// Checks any retained bridge identities that collide with `cur.bdf_key` via a PCI-wide scan
/// outside `LegacyPcieRetentionGuard`, recording only those proven absent across all BDFs.
#[inline(never)]
fn collect_proven_absent_bridges(
    cur: nv_rs_core::gpu::pcie_bif::UpstreamPortId,
    bridge_present: fn(nv_rs_core::gpu::pcie_bif::UpstreamPortId) -> BridgePresence,
    absent_ids: &mut [(u32, u64); MAX_PROVEN_ABSENT_BRIDGES],
) -> usize {
    let mut checked_slots = 0u64;
    let mut absent_len = 0usize;
    loop {
        let candidate = {
            let _guard = LegacyPcieRetentionGuard::lock();
            // SAFETY: `LegacyPcieRetentionGuard` serializes access to `RETAINED_LEGACY_PCIE_RESTORE`.
            let slots = unsafe { &*RETAINED_LEGACY_PCIE_RESTORE.0.get() };
            let mut found = None;
            for (i, slot) in slots.iter().enumerate() {
                if i >= 64 || (checked_slots & (1u64 << i)) != 0 {
                    continue;
                }
                if slot.occupied
                    && slot.pending.upstream_tls.is_some()
                    && upstream_port_physically_replaced(slot.pending.upstream_port, cur)
                {
                    checked_slots |= 1u64 << i;
                    if let Some(port) = slot.pending.upstream_port
                        && !absent_ids[..absent_len]
                            .iter()
                            .any(|&(v, d)| v == port.vid_did && d == port.dsn)
                    {
                        found = Some(port);
                        break;
                    }
                }
            }
            found
        };
        let Some(port) = candidate else {
            break;
        };
        if bridge_present(port) == BridgePresence::Absent && absent_len < absent_ids.len() {
            absent_ids[absent_len] = (port.vid_did, port.dsn);
            absent_len += 1;
            if absent_len == absent_ids.len() {
                break;
            }
        }
    }
    absent_len
}

fn retire_replaced_bridge_slots(
    slots: &mut [RetainedLegacyPcieSlot; RETAINED_LEGACY_PCIE_SLOTS],
    cur: nv_rs_core::gpu::pcie_bif::UpstreamPortId,
    absent_ids: &[(u32, u64)],
) -> usize {
    let mut puts = 0usize;
    for slot in slots.iter_mut() {
        if slot.occupied
            && slot.owner_gen == 0
            && slot.pending.is_upstream_only()
            && upstream_port_proven_replaced(slot.pending.upstream_port, cur, absent_ids)
        {
            puts += usize::from(retire_retained_legacy_pcie_slot(slot));
        }
    }
    puts
}

/// Probes the upstream PCIe bridge/root port identity for `pci`, distinguishing a verified
/// missing bridge (`-ENODEV` -> `Absent`) from a transient config/DSN read failure (`ReadFailed`).
///
/// # Safety
/// `pci` must be a valid live PCI handle.
unsafe fn probe_upstream_port_id(pci: *mut c_void) -> UpstreamPortProbe {
    let mut bdf_key = 0u64;
    let mut vid_did = 0u32;
    let mut dsn = 0u64;
    // SAFETY: Caller guarantees `pci` is live and all out-pointers are valid stack slots.
    let rc = unsafe { nv_rs_pci_upstream_identity(pci, &mut bdf_key, &mut vid_did, &mut dsn) };
    if rc == 0 && bdf_key != 0 {
        UpstreamPortProbe::Verified(nv_rs_core::gpu::pcie_bif::UpstreamPortId {
            bdf_key,
            vid_did,
            dsn,
        })
    } else if rc == -19 {
        UpstreamPortProbe::Absent
    } else {
        UpstreamPortProbe::ReadFailed {
            bdf_key: (bdf_key != 0).then_some(bdf_key),
        }
    }
}

/// Reads the upstream PCIe bridge/root port identity `(bdf_key, vid_did, dsn)` for `pci`.
///
/// # Safety
/// `pci` must be a valid live PCI handle.
pub(crate) unsafe fn read_upstream_port_id(
    pci: *mut c_void,
) -> Option<nv_rs_core::gpu::pcie_bif::UpstreamPortId> {
    // SAFETY: Caller guarantees `pci` is live.
    match unsafe { probe_upstream_port_id(pci) } {
        UpstreamPortProbe::Verified(id) => Some(id),
        UpstreamPortProbe::Absent | UpstreamPortProbe::ReadFailed { .. } => None,
    }
}

/// Restores Target Link Speed ONLY on the original upstream PCIe port captured in `port`.
/// Fails closed (`-19` / `-ENODEV`) if `port` is missing, there is no PCIe parent, or the
/// current parent does not match the original port's `(bdf_key, vid_did, dsn)`.
/// Note: on bridges that expose no PCIe DSN capability (`dsn == 0`), identity falls back to
/// `(bdf_key, vid_did)` (requiring nonzero DSN would fail closed on all DSN-less bridges,
/// including standard QEMU/host root ports); the write remains bounded by the bridge's `LNKCAP`.
///
/// # Safety
/// `pci` must be a valid live PCI handle.
pub(crate) unsafe fn restore_upstream_target_gen(
    pci: *mut c_void,
    port: Option<nv_rs_core::gpu::pcie_bif::UpstreamPortId>,
    target_gen: u32,
) -> i32 {
    let Some(expected) = port else {
        return -19;
    };
    // SAFETY: Caller guarantees `pci` is live for the duration of this synchronous PCIe write.
    unsafe {
        nv_rs_pci_upstream_restore_target_gen(
            pci,
            target_gen,
            expected.bdf_key,
            expected.vid_did,
            expected.dsn,
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LegacyPcieIdentity {
    pub(crate) dsn: u64,
    pub(crate) silicon_uuid: [u8; 16],
    pub(crate) boot0: u32,
}

impl LegacyPcieIdentity {
    pub(crate) fn is_verifiable(&self) -> bool {
        self.boot0 != 0
            && (self.dsn != 0 || !nv_rs_core::le::idx::eq(&self.silicon_uuid, &[0u8; 16]))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RetainedLegacyPcieMatch {
    /// Verified same physical GPU (matching `PMC_BOOT_0` plus matching nonzero PCIe DSN
    /// and/or matching nonzero 128-bit BAR0 silicon fuse UUID).
    SameVerified,
    /// Verified different physical GPU (mismatched `PMC_BOOT_0`, mismatched nonzero DSN,
    /// or mismatched nonzero silicon fuse UUID).
    DifferentDevice,
    /// Identity cannot be proven (one side lacks a matching verifiable identifier).
    Unverified,
}

/// Compares a retained endpoint identity against the currently probed physical GPU.
pub(crate) fn match_endpoint_identity(
    stored: LegacyPcieIdentity,
    ident: LegacyPcieIdentity,
) -> RetainedLegacyPcieMatch {
    if stored.boot0 != 0 && ident.boot0 != 0 && stored.boot0 != ident.boot0 {
        return RetainedLegacyPcieMatch::DifferentDevice;
    }
    let slot_has_uuid = !nv_rs_core::le::idx::eq(&stored.silicon_uuid, &[0u8; 16]);
    let cur_has_uuid = !nv_rs_core::le::idx::eq(&ident.silicon_uuid, &[0u8; 16]);
    let comparable_dsn = stored.dsn != 0 && ident.dsn != 0;
    let comparable_uuid = slot_has_uuid && cur_has_uuid;
    if !comparable_dsn && !comparable_uuid {
        return RetainedLegacyPcieMatch::Unverified;
    }
    if comparable_dsn && stored.dsn != ident.dsn {
        return RetainedLegacyPcieMatch::DifferentDevice;
    }
    if comparable_uuid && !nv_rs_core::le::idx::eq(&stored.silicon_uuid, &ident.silicon_uuid) {
        return RetainedLegacyPcieMatch::DifferentDevice;
    }
    if stored.boot0 == 0 || ident.boot0 == 0 {
        return RetainedLegacyPcieMatch::Unverified;
    }
    RetainedLegacyPcieMatch::SameVerified
}

#[derive(Clone, Copy)]
struct RetainedLegacyPcieSlot {
    occupied: bool,
    bdf_key: u64,
    dsn: u64,
    silicon_uuid: [u8; 16],
    boot0: u32,
    owner_gen: u64,
    reserved: bool,
    module_pinned: bool,
    pending: nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore,
}

impl RetainedLegacyPcieSlot {
    fn match_identity(&self, ident: LegacyPcieIdentity) -> RetainedLegacyPcieMatch {
        if self.pending.is_upstream_only() {
            // Only the still-installed upstream bridge awaits restoration (no endpoint BAR0
            // state remains). Bridge identity is verified separately via `UpstreamPortId`.
            return RetainedLegacyPcieMatch::SameVerified;
        }
        match_endpoint_identity(
            LegacyPcieIdentity {
                dsn: self.dsn,
                silicon_uuid: self.silicon_uuid,
                boot0: self.boot0,
            },
            ident,
        )
    }

    fn accepts_owner(&self, ident: LegacyPcieIdentity, owner_gen: u64) -> bool {
        owner_gen != 0
            && self.match_identity(ident) == RetainedLegacyPcieMatch::SameVerified
            && (self.owner_gen == 0 || self.owner_gen == owner_gen)
    }

    fn retain_corroborated_identity(&mut self, ident: LegacyPcieIdentity) {
        if self.dsn == 0 && ident.dsn != 0 {
            self.dsn = ident.dsn;
        }
        if nv_rs_core::le::idx::eq(&self.silicon_uuid, &[0u8; 16])
            && !nv_rs_core::le::idx::eq(&ident.silicon_uuid, &[0u8; 16])
        {
            nv_rs_core::le::idx::copy(&mut self.silicon_uuid, &ident.silicon_uuid);
        }
    }
}

const EMPTY_RETAINED_LEGACY_PCIE: RetainedLegacyPcieSlot = RetainedLegacyPcieSlot {
    occupied: false,
    bdf_key: 0,
    dsn: 0,
    silicon_uuid: [0u8; 16],
    boot0: 0,
    owner_gen: 0,
    reserved: false,
    module_pinned: false,
    pending: EMPTY_PENDING_LEGACY_PCIE,
};

const RETAINED_LEGACY_PCIE_SLOTS: usize = 64;

struct RetainedLegacyPcieTable(UnsafeCell<[RetainedLegacyPcieSlot; RETAINED_LEGACY_PCIE_SLOTS]>);

// SAFETY: All accesses to `RetainedLegacyPcieTable` are serialized by `LegacyPcieRetentionGuard`.
unsafe impl Sync for RetainedLegacyPcieTable {}

/// Monotonic per-binding generation for legacy PCIe recovery ownership so a removed/closed
/// binding can never recreate or overwrite a slot already cleared or claimed by a successor.
static NEXT_LEGACY_PCIE_OWNER_GEN: AtomicU64 = AtomicU64::new(1);

/// Serializes access to `RETAINED_LEGACY_PCIE_RESTORE` and per-GPU `legacy_pcie_pending`
/// so module-pin acquisition/release and slot state transitions are atomic across concurrent
/// probes, closes, and retries.
static RETAINED_LEGACY_PCIE_LOCK: AtomicBool = AtomicBool::new(false);

struct LegacyPcieRetentionGuard;

impl LegacyPcieRetentionGuard {
    fn lock() -> Self {
        while RETAINED_LEGACY_PCIE_LOCK
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        Self
    }
}

impl Drop for LegacyPcieRetentionGuard {
    fn drop(&mut self) {
        RETAINED_LEGACY_PCIE_LOCK.store(false, Ordering::Release);
    }
}

/// Module-lifetime table (64 slots = up to 32 simultaneous GPUs with guaranteed 1:1 split
/// headroom for combined endpoint + upstream-bridge records) preserving unrecovered legacy PCIe
/// control baselines across PCI removal/re-probe for the same physical GPU (verified by nonzero
/// PCIe DSN and/or 128-bit BAR0 silicon fuse UUID plus `PMC_BOOT_0`). Every occupied slot holds
/// one balanced recovery-owned module reference released only on verified restoration, unused
/// reservation release, or verified hardware replacement.
static RETAINED_LEGACY_PCIE_RESTORE: RetainedLegacyPcieTable =
    RetainedLegacyPcieTable(UnsafeCell::new(
        [EMPTY_RETAINED_LEGACY_PCIE; RETAINED_LEGACY_PCIE_SLOTS],
    ));

fn legacy_pcie_pending_weight(
    reserved: bool,
    pending: &nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore,
) -> usize {
    if reserved || (!pending.is_upstream_only() && pending.upstream_tls.is_some()) {
        2
    } else {
        1
    }
}

fn legacy_pcie_used_capacity(slots: &[RetainedLegacyPcieSlot; RETAINED_LEGACY_PCIE_SLOTS]) -> usize {
    let mut total = 0usize;
    for slot in slots.iter() {
        if slot.occupied {
            total += legacy_pcie_pending_weight(slot.reserved, &slot.pending);
        }
    }
    total
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PendingLegacyPcieLoadError {
    /// Endpoint identity was verified, but upstream bridge identity or split ownership
    /// remains unverified; PCIe initialization must remain blocked, while memory baseline
    /// restoration may proceed for records matching this verified endpoint.
    UnverifiedBridge(i32),
    /// Endpoint identity or endpoint slot ownership is unverified; both PCIe
    /// initialization and memory baseline restoration must remain blocked.
    UnverifiedEndpoint(i32),
}

impl PendingLegacyPcieLoadError {
    pub(crate) const fn errno(self) -> i32 {
        match self {
            Self::UnverifiedBridge(e) | Self::UnverifiedEndpoint(e) => e,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LegacyPcieIdentityCheck {
    Verified,
    UnverifiedBridge,
    UnverifiedEndpoint,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RetainedLegacyPcieLoad {
    None,
    Verified(nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore),
    UnverifiedBridge,
    UnverifiedIdentity,
}

pub(crate) fn copy_pending_legacy_pcie(
    dst: &mut nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore,
    src: &nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore,
) {
    dst.xp_dl_mgr_0 = src.xp_dl_mgr_0;
    dst.xve_priv_xv_0 = src.xve_priv_xv_0;
    dst.xve_aspm = src.xve_aspm;
    dst.xve_lcs2 = src.xve_lcs2;
    dst.xve_dev_ctrl = src.xve_dev_ctrl;
    dst.upstream_tls = src.upstream_tls;
    dst.upstream_port = src.upstream_port;
    dst.recovery_retrain_to = src.recovery_retrain_to;
    dst.recovery_cfg0_width = src.recovery_cfg0_width;
    dst.prereq_cfg0_rate = src.prereq_cfg0_rate;
    dst.generic_retrain_to = src.generic_retrain_to;
    dst.prereq_mask = src.prereq_mask;
    dst.pex_fallback = src.pex_fallback;
    dst.pex_hold_written = src.pex_hold_written;
    dst.hold_only = src.hold_only;
    let mut i = 0;
    while i < dst.prereq_vals.len() {
        dst.prereq_vals[i] = src.prereq_vals[i];
        i += 1;
    }
}

fn retire_retained_legacy_pcie_slot(slot: &mut RetainedLegacyPcieSlot) -> bool {
    let pinned = slot.module_pinned;
    slot.occupied = false;
    slot.bdf_key = 0;
    slot.dsn = 0;
    nv_rs_core::le::idx::zero(&mut slot.silicon_uuid);
    slot.boot0 = 0;
    slot.owner_gen = 0;
    slot.reserved = false;
    slot.module_pinned = false;
    copy_pending_legacy_pcie(&mut slot.pending, &EMPTY_PENDING_LEGACY_PCIE);
    pinned
}

#[inline(never)]
fn load_gpu_pending_legacy_pcie_restore(
    gpu: &KernelGpu,
) -> nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore {
    let _guard = LegacyPcieRetentionGuard::lock();
    let mut out = EMPTY_PENDING_LEGACY_PCIE;
    // SAFETY: `LegacyPcieRetentionGuard` serializes all accesses to `gpu.legacy_pcie_pending`.
    unsafe { copy_pending_legacy_pcie(&mut out, &*gpu.legacy_pcie_pending.get()) };
    out
}

#[inline(never)]
fn take_gpu_pending_legacy_pcie_restore(
    gpu: &KernelGpu,
) -> nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore {
    let _guard = LegacyPcieRetentionGuard::lock();
    let mut out = EMPTY_PENDING_LEGACY_PCIE;
    // SAFETY: `LegacyPcieRetentionGuard` serializes all accesses to `gpu.legacy_pcie_pending`.
    unsafe {
        let cur = &mut *gpu.legacy_pcie_pending.get();
        copy_pending_legacy_pcie(&mut out, cur);
        copy_pending_legacy_pcie(cur, &EMPTY_PENDING_LEGACY_PCIE);
    }
    out
}

#[inline(never)]
fn store_gpu_pending_legacy_pcie_restore(
    gpu: &KernelGpu,
    pending: &nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore,
) {
    let _guard = LegacyPcieRetentionGuard::lock();
    // SAFETY: `LegacyPcieRetentionGuard` serializes all accesses to `gpu.legacy_pcie_pending`.
    unsafe { copy_pending_legacy_pcie(&mut *gpu.legacy_pcie_pending.get(), pending) };
    gpu.legacy_pcie_identity_unverified
        .store(false, Ordering::Release);
}

#[inline(never)]
fn merge_gpu_pending_legacy_pcie_restore(
    gpu: &KernelGpu,
    newer: &nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore,
) -> nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore {
    let _guard = LegacyPcieRetentionGuard::lock();
    let mut out = EMPTY_PENDING_LEGACY_PCIE;
    // SAFETY: `LegacyPcieRetentionGuard` serializes all accesses to `gpu.legacy_pcie_pending`.
    unsafe {
        let cur = &mut *gpu.legacy_pcie_pending.get();
        cur.merge_from(newer);
        copy_pending_legacy_pcie(&mut out, cur);
    }
    out
}

fn store_gpu_legacy_pcie_silicon_uuid(gpu: &KernelGpu, uuid: [u8; 16]) {
    let _guard = LegacyPcieRetentionGuard::lock();
    // SAFETY: `LegacyPcieRetentionGuard` serializes all accesses to `gpu.legacy_pcie_silicon_uuid`.
    unsafe { nv_rs_core::le::idx::copy(&mut *gpu.legacy_pcie_silicon_uuid.get(), &uuid) };
}

fn load_gpu_legacy_pcie_silicon_uuid(gpu: &KernelGpu) -> [u8; 16] {
    let _guard = LegacyPcieRetentionGuard::lock();
    let mut out = [0u8; 16];
    // SAFETY: `LegacyPcieRetentionGuard` serializes all accesses to `gpu.legacy_pcie_silicon_uuid`.
    unsafe { nv_rs_core::le::idx::copy(&mut out, &*gpu.legacy_pcie_silicon_uuid.get()) };
    out
}

unsafe fn read_silicon_uuid_from_pci(pci: *mut c_void) -> Option<[u8; 16]> {
    nv_rs_core::rmapi::gpu::try_compute_gpu_uuid_from_fuses(|off| {
        let mut v = 0u32;
        // SAFETY: Caller guarantees `pci` is a live PCI handle.
        (unsafe { nv_rs_pci_read32(pci, off, &mut v) } == 0).then_some(v)
    })
    .filter(|u| !nv_rs_core::le::idx::eq(u, &[0u8; 16]))
}

fn latched_legacy_pcie_identity(gpu: &KernelGpu) -> LegacyPcieIdentity {
    LegacyPcieIdentity {
        dsn: gpu.legacy_pcie_dsn.load(Ordering::Acquire),
        silicon_uuid: load_gpu_legacy_pcie_silicon_uuid(gpu),
        boot0: gpu.boot.boot0,
    }
}

unsafe fn refresh_legacy_pcie_identity(gpu: &KernelGpu) -> LegacyPcieIdentity {
    let mut dsn = gpu.legacy_pcie_dsn.load(Ordering::Acquire);
    if dsn == 0 {
        // SAFETY: Caller guarantees `gpu.pci` is live.
        let read = unsafe { nv_rs_pci_dsn(gpu.pci.as_ptr()) };
        if read != 0 {
            gpu.legacy_pcie_dsn.store(read, Ordering::Release);
            dsn = read;
        }
    }
    let mut silicon_uuid = load_gpu_legacy_pcie_silicon_uuid(gpu);
    if nv_rs_core::le::idx::eq(&silicon_uuid, &[0u8; 16]) {
        // SAFETY: Caller guarantees `gpu.pci` is live.
        if let Some(read) = unsafe { read_silicon_uuid_from_pci(gpu.pci.as_ptr()) } {
            store_gpu_legacy_pcie_silicon_uuid(gpu, read);
            silicon_uuid = read;
        }
    }
    LegacyPcieIdentity {
        dsn,
        silicon_uuid,
        boot0: gpu.boot.boot0,
    }
}

#[allow(clippy::too_many_arguments)]
fn revalidate_legacy_pcie_identity_with_bridge_probe(
    id: PciIdentity,
    ident: LegacyPcieIdentity,
    current_upstream: UpstreamPortProbe,
    owner_gen: u64,
    latched_dsn: &AtomicU64,
    latched_uuid: &UnsafeCell<[u8; 16]>,
    pending_cell: &UnsafeCell<nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore>,
    unverified: &AtomicBool,
    module_get: fn() -> bool,
    module_put: fn(),
    bridge_present: fn(nv_rs_core::gpu::pcie_bif::UpstreamPortId) -> BridgePresence,
) -> LegacyPcieIdentityCheck {
    match load_retained_legacy_pcie_restore_verified_with_bridge_probe(
        id,
        ident,
        current_upstream,
        owner_gen,
        module_get,
        module_put,
        bridge_present,
    ) {
        RetainedLegacyPcieLoad::Verified(pending) => {
            if ident.dsn != 0 {
                latched_dsn.store(ident.dsn, Ordering::Release);
            }
            let _guard = LegacyPcieRetentionGuard::lock();
            if !nv_rs_core::le::idx::eq(&ident.silicon_uuid, &[0u8; 16]) {
                // SAFETY: `LegacyPcieRetentionGuard` serializes accesses to `latched_uuid`.
                unsafe { nv_rs_core::le::idx::copy(&mut *latched_uuid.get(), &ident.silicon_uuid) };
            }
            // SAFETY: `LegacyPcieRetentionGuard` serializes all accesses to `pending_cell`.
            unsafe { copy_pending_legacy_pcie(&mut *pending_cell.get(), &pending) };
            unverified.store(false, Ordering::Release);
            LegacyPcieIdentityCheck::Verified
        }
        RetainedLegacyPcieLoad::None => {
            if ident.dsn != 0 {
                latched_dsn.store(ident.dsn, Ordering::Release);
            }
            let _guard = LegacyPcieRetentionGuard::lock();
            if !nv_rs_core::le::idx::eq(&ident.silicon_uuid, &[0u8; 16]) {
                // SAFETY: `LegacyPcieRetentionGuard` serializes accesses to `latched_uuid`.
                unsafe { nv_rs_core::le::idx::copy(&mut *latched_uuid.get(), &ident.silicon_uuid) };
            }
            // SAFETY: `LegacyPcieRetentionGuard` serializes all accesses to `pending_cell`.
            unsafe {
                copy_pending_legacy_pcie(&mut *pending_cell.get(), &EMPTY_PENDING_LEGACY_PCIE);
            }
            unverified.store(false, Ordering::Release);
            LegacyPcieIdentityCheck::Verified
        }
        RetainedLegacyPcieLoad::UnverifiedBridge => {
            if ident.dsn != 0 {
                latched_dsn.store(ident.dsn, Ordering::Release);
            }
            if !nv_rs_core::le::idx::eq(&ident.silicon_uuid, &[0u8; 16]) {
                let _guard = LegacyPcieRetentionGuard::lock();
                // SAFETY: `LegacyPcieRetentionGuard` serializes accesses to `latched_uuid`.
                unsafe { nv_rs_core::le::idx::copy(&mut *latched_uuid.get(), &ident.silicon_uuid) };
            }
            unverified.store(true, Ordering::Release);
            LegacyPcieIdentityCheck::UnverifiedBridge
        }
        RetainedLegacyPcieLoad::UnverifiedIdentity => {
            unverified.store(true, Ordering::Release);
            LegacyPcieIdentityCheck::UnverifiedEndpoint
        }
    }
}

fn legacy_pcie_needs_recheck(
    unverified: bool,
    latched: LegacyPcieIdentity,
    local_pending_empty: bool,
) -> bool {
    unverified
        || (has_any_retained_legacy_pcie_slot()
            && (latched.dsn == 0 || nv_rs_core::le::idx::eq(&latched.silicon_uuid, &[0u8; 16]))
            && local_pending_empty)
}

/// Revalidates an unverified binding's identity against `RETAINED_LEGACY_PCIE_RESTORE` before
/// init, retry, or close. Returns `LegacyPcieIdentityCheck::Verified` when both endpoint and
/// upstream bridge identity are verified, latching any newly read verifiable DSN/silicon UUID
/// and importing any retained baseline, or distinguishes bridge-only uncertainty from endpoint
/// uncertainty.
///
/// # Safety
/// `gpu` must be a live `KernelGpu` with a valid PCI handle.
unsafe fn try_revalidate_legacy_pcie_identity(gpu: &KernelGpu) -> LegacyPcieIdentityCheck {
    let needs_recheck = legacy_pcie_needs_recheck(
        gpu.legacy_pcie_identity_unverified.load(Ordering::Acquire),
        latched_legacy_pcie_identity(gpu),
        load_gpu_pending_legacy_pcie_restore(gpu).is_empty(),
    );
    if !needs_recheck {
        return LegacyPcieIdentityCheck::Verified;
    }
    let Some(id) = gpu.pci_identity else {
        return LegacyPcieIdentityCheck::UnverifiedEndpoint;
    };
    // SAFETY: Caller guarantees `gpu.pci` is live.
    let ident = unsafe { refresh_legacy_pcie_identity(gpu) };
    // SAFETY: Caller guarantees `gpu.pci` is live.
    let current_upstream = unsafe { probe_upstream_port_id(gpu.pci.as_ptr()) };
    revalidate_legacy_pcie_identity_with_bridge_probe(
        id,
        ident,
        current_upstream,
        gpu.legacy_pcie_owner_gen,
        &gpu.legacy_pcie_dsn,
        &gpu.legacy_pcie_silicon_uuid,
        &gpu.legacy_pcie_pending,
        &gpu.legacy_pcie_identity_unverified,
        real_gv100_module_get,
        real_gv100_module_put,
        real_bridge_identity_present,
    )
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn revalidate_legacy_pcie_identity_with_hooks(
    id: PciIdentity,
    ident: LegacyPcieIdentity,
    current_upstream: UpstreamPortProbe,
    owner_gen: u64,
    latched_dsn: &AtomicU64,
    latched_uuid: &UnsafeCell<[u8; 16]>,
    pending_cell: &UnsafeCell<nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore>,
    unverified: &AtomicBool,
    module_get: fn() -> bool,
    module_put: fn(),
) -> LegacyPcieIdentityCheck {
    revalidate_legacy_pcie_identity_with_bridge_probe(
        id,
        ident,
        current_upstream,
        owner_gen,
        latched_dsn,
        latched_uuid,
        pending_cell,
        unverified,
        module_get,
        module_put,
        test_bridge_absent,
    )
}

fn merge_retained_legacy_pcie_slot(
    slot: &mut RetainedLegacyPcieSlot,
    bdf_key: u64,
    ident: LegacyPcieIdentity,
    owner_gen: u64,
    handoff: bool,
    pending: &nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore,
) -> bool {
    let was_upstream_only = slot.pending.is_upstream_only();
    if !slot.accepts_owner(ident, owner_gen) {
        // Refuse mismatched identity or superseded binding generations.
        return false;
    }
    if was_upstream_only
        && slot.owner_gen == 0
        && slot.pending.upstream_port != pending.upstream_port
    {
        return false;
    }
    // An accepted exclusive BAR0 owner already owns the live restoration state for this
    // binding, so its current `pending` state is the authoritative remaining work; replace
    // the snapshot rather than resurrecting already-completed restores.
    if !was_upstream_only {
        slot.retain_corroborated_identity(ident);
    }
    slot.bdf_key = bdf_key;
    copy_pending_legacy_pcie(&mut slot.pending, pending);
    slot.reserved = false;
    slot.owner_gen = if handoff { 0 } else { owner_gen };
    true
}

fn has_unverified_endpoint_recovery(
    slots: &[RetainedLegacyPcieSlot; RETAINED_LEGACY_PCIE_SLOTS],
    ident: LegacyPcieIdentity,
) -> bool {
    slots.iter().any(|s| {
        s.occupied
            && !s.pending.is_empty()
            && !s.pending.is_upstream_only()
            && s.match_identity(ident) == RetainedLegacyPcieMatch::Unverified
    })
}

fn find_legacy_pcie_slot_for_reserve(
    slots: &[RetainedLegacyPcieSlot; RETAINED_LEGACY_PCIE_SLOTS],
    key: u64,
    ident: LegacyPcieIdentity,
    owner_gen: u64,
) -> Option<usize> {
    if let Some(idx) = slots
        .iter()
        .position(|s| s.occupied && s.owner_gen == owner_gen)
    {
        return Some(idx);
    }
    if let Some(idx) = slots.iter().position(|s| {
        s.occupied
            && !s.pending.is_upstream_only()
            && s.match_identity(ident) == RetainedLegacyPcieMatch::SameVerified
    }) {
        return Some(idx);
    }
    slots
        .iter()
        .position(|s| s.occupied && !s.pending.is_upstream_only() && s.bdf_key == key)
}

fn find_legacy_pcie_slot_for_retain(
    slots: &[RetainedLegacyPcieSlot; RETAINED_LEGACY_PCIE_SLOTS],
    key: u64,
    ident: LegacyPcieIdentity,
    owner_gen: u64,
    pending: &nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore,
) -> Option<usize> {
    if let Some(idx) = slots
        .iter()
        .position(|s| s.occupied && s.owner_gen == owner_gen)
    {
        return Some(idx);
    }
    if pending.is_upstream_only() {
        if let Some(port) = pending.upstream_port {
            if let Some(idx) = slots.iter().position(|s| {
                s.occupied
                    && s.pending.is_upstream_only()
                    && s.pending.upstream_port == Some(port)
            }) {
                return Some(idx);
            }
            return slots.iter().position(|s| {
                s.occupied
                    && s.owner_gen == 0
                    && s.pending.is_upstream_only()
                    && upstream_port_matches_renumbered(s.pending.upstream_port, port)
            });
        }
        return slots.iter().position(|s| {
            s.occupied
                && s.pending.is_upstream_only()
                && s.pending.upstream_port == pending.upstream_port
        });
    }
    if let Some(idx) = slots.iter().position(|s| {
        s.occupied
            && !s.pending.is_upstream_only()
            && s.match_identity(ident) == RetainedLegacyPcieMatch::SameVerified
    }) {
        return Some(idx);
    }
    slots
        .iter()
        .position(|s| s.occupied && !s.pending.is_upstream_only() && s.bdf_key == key)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReserveLegacyPcieSlot {
    Reserved,
    Skipped,
    UnresolvedRecovery,
}

fn reserve_legacy_pcie_slot_with_hooks(
    id: PciIdentity,
    ident: LegacyPcieIdentity,
    owner_gen: u64,
    module_get: fn() -> bool,
    module_put: fn(),
) -> ReserveLegacyPcieSlot {
    if !ident.is_verifiable() || owner_gen == 0 {
        return ReserveLegacyPcieSlot::Skipped;
    }
    let key = gp100_bdf_key(id);
    {
        let _guard = LegacyPcieRetentionGuard::lock();
        // SAFETY: `LegacyPcieRetentionGuard` serializes access to `RETAINED_LEGACY_PCIE_RESTORE`.
        let slots = unsafe { &mut *RETAINED_LEGACY_PCIE_RESTORE.0.get() };
        if let Some(idx) = find_legacy_pcie_slot_for_reserve(slots, key, ident, owner_gen) {
            let slot = &mut slots[idx];
            if slot.accepts_owner(ident, owner_gen)
                && (slot.owner_gen == owner_gen || (slot.reserved && slot.pending.is_empty()))
            {
                slot.bdf_key = key;
                slot.owner_gen = owner_gen;
                return ReserveLegacyPcieSlot::Reserved;
            }
            return ReserveLegacyPcieSlot::UnresolvedRecovery;
        }
        if has_unverified_endpoint_recovery(slots, ident) {
            return ReserveLegacyPcieSlot::UnresolvedRecovery;
        }
    }
    if !module_get() {
        return ReserveLegacyPcieSlot::Skipped;
    }
    let (outcome, release_pin) = {
        let _guard = LegacyPcieRetentionGuard::lock();
        // SAFETY: `LegacyPcieRetentionGuard` serializes access to `RETAINED_LEGACY_PCIE_RESTORE`.
        let slots = unsafe { &mut *RETAINED_LEGACY_PCIE_RESTORE.0.get() };
        if let Some(idx) = find_legacy_pcie_slot_for_reserve(slots, key, ident, owner_gen) {
            let slot = &mut slots[idx];
            if slot.accepts_owner(ident, owner_gen)
                && (slot.owner_gen == owner_gen || (slot.reserved && slot.pending.is_empty()))
            {
                slot.bdf_key = key;
                slot.owner_gen = owner_gen;
                (ReserveLegacyPcieSlot::Reserved, true)
            } else {
                (ReserveLegacyPcieSlot::UnresolvedRecovery, true)
            }
        } else if has_unverified_endpoint_recovery(slots, ident) {
            (ReserveLegacyPcieSlot::UnresolvedRecovery, true)
        } else if legacy_pcie_used_capacity(slots) + 2 <= RETAINED_LEGACY_PCIE_SLOTS {
            let mut allocated = false;
            for slot in slots.iter_mut() {
                if !slot.occupied {
                    slot.occupied = true;
                    slot.bdf_key = key;
                    slot.dsn = ident.dsn;
                    nv_rs_core::le::idx::copy(&mut slot.silicon_uuid, &ident.silicon_uuid);
                    slot.boot0 = ident.boot0;
                    slot.owner_gen = owner_gen;
                    slot.reserved = true;
                    slot.module_pinned = true;
                    copy_pending_legacy_pcie(&mut slot.pending, &EMPTY_PENDING_LEGACY_PCIE);
                    allocated = true;
                    break;
                }
            }
            if allocated {
                (ReserveLegacyPcieSlot::Reserved, false)
            } else {
                (ReserveLegacyPcieSlot::Skipped, true)
            }
        } else {
            (ReserveLegacyPcieSlot::Skipped, true)
        }
    };
    if release_pin {
        module_put();
    }
    outcome
}

fn reserve_legacy_pcie_slot_for_binding_with_hooks(
    id: PciIdentity,
    ident: LegacyPcieIdentity,
    owner_gen: u64,
    unverified: &AtomicBool,
    module_get: fn() -> bool,
    module_put: fn(),
) -> Result<bool, i32> {
    match reserve_legacy_pcie_slot_with_hooks(id, ident, owner_gen, module_get, module_put) {
        ReserveLegacyPcieSlot::Reserved => Ok(true),
        ReserveLegacyPcieSlot::Skipped => Ok(false),
        ReserveLegacyPcieSlot::UnresolvedRecovery => {
            unverified.store(true, Ordering::Release);
            Err(-5)
        }
    }
}

fn release_unused_legacy_pcie_slot_with_hooks(
    _id: PciIdentity,
    owner_gen: u64,
    module_put: fn(),
) {
    if owner_gen == 0 {
        return;
    }
    let need_put = {
        let _guard = LegacyPcieRetentionGuard::lock();
        // SAFETY: `LegacyPcieRetentionGuard` serializes access to `RETAINED_LEGACY_PCIE_RESTORE`.
        let slots = unsafe { &mut *RETAINED_LEGACY_PCIE_RESTORE.0.get() };
        let mut pinned = false;
        for slot in slots.iter_mut() {
            if slot.occupied
                && slot.owner_gen == owner_gen
                && slot.reserved
                && slot.pending.is_empty()
            {
                pinned = retire_retained_legacy_pcie_slot(slot);
                break;
            }
        }
        pinned
    };
    if need_put {
        module_put();
    }
}

fn release_unused_legacy_pcie_slot_for_identity(id: PciIdentity, owner_gen: u64) {
    release_unused_legacy_pcie_slot_with_hooks(id, owner_gen, real_gv100_module_put);
}

fn retain_legacy_pcie_restore_with_hooks(
    id: PciIdentity,
    ident: LegacyPcieIdentity,
    owner_gen: u64,
    handoff: bool,
    pending: &nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore,
    module_get: fn() -> bool,
    module_put: fn(),
) -> bool {
    if pending.is_empty() {
        return true;
    }
    if (!ident.is_verifiable() && !pending.is_upstream_only()) || owner_gen == 0 {
        return false;
    }
    let key = gp100_bdf_key(id);

    // Fast path: update an existing occupied/reserved slot owned by this binding generation
    // without taking an extra module reference.
    {
        let _guard = LegacyPcieRetentionGuard::lock();
        // SAFETY: `LegacyPcieRetentionGuard` serializes access to `RETAINED_LEGACY_PCIE_RESTORE`.
        let slots = unsafe { &mut *RETAINED_LEGACY_PCIE_RESTORE.0.get() };
        if let Some(idx) = find_legacy_pcie_slot_for_retain(slots, key, ident, owner_gen, pending) {
            let old_w = legacy_pcie_pending_weight(slots[idx].reserved, &slots[idx].pending);
            let new_w = legacy_pcie_pending_weight(false, pending);
            if new_w > old_w
                && legacy_pcie_used_capacity(slots) + (new_w - old_w) > RETAINED_LEGACY_PCIE_SLOTS
            {
                return false;
            }
            return merge_retained_legacy_pcie_slot(
                &mut slots[idx],
                key,
                ident,
                owner_gen,
                handoff,
                pending,
            );
        }
    }

    // New obligation: acquire a balanced module pin before claiming a table slot so the
    // module cannot unload while this static table is the sole owner of pending restoration.
    if !module_get() {
        return false;
    }
    let (accepted, release_pin) = {
        let _guard = LegacyPcieRetentionGuard::lock();
        // SAFETY: `LegacyPcieRetentionGuard` serializes access to `RETAINED_LEGACY_PCIE_RESTORE`.
        let slots = unsafe { &mut *RETAINED_LEGACY_PCIE_RESTORE.0.get() };
        if let Some(idx) = find_legacy_pcie_slot_for_retain(slots, key, ident, owner_gen, pending) {
            let old_w = legacy_pcie_pending_weight(slots[idx].reserved, &slots[idx].pending);
            let new_w = legacy_pcie_pending_weight(false, pending);
            if new_w > old_w
                && legacy_pcie_used_capacity(slots) + (new_w - old_w) > RETAINED_LEGACY_PCIE_SLOTS
            {
                (false, true)
            } else {
                (
                    merge_retained_legacy_pcie_slot(
                        &mut slots[idx],
                        key,
                        ident,
                        owner_gen,
                        handoff,
                        pending,
                    ),
                    true,
                )
            }
        } else if legacy_pcie_used_capacity(slots) + legacy_pcie_pending_weight(false, pending)
            <= RETAINED_LEGACY_PCIE_SLOTS
        {
            let mut allocated = false;
            for slot in slots.iter_mut() {
                if !slot.occupied {
                    slot.occupied = true;
                    slot.bdf_key = key;
                    slot.dsn = ident.dsn;
                    nv_rs_core::le::idx::copy(&mut slot.silicon_uuid, &ident.silicon_uuid);
                    slot.boot0 = ident.boot0;
                    slot.owner_gen = if handoff { 0 } else { owner_gen };
                    slot.reserved = false;
                    slot.module_pinned = true;
                    copy_pending_legacy_pcie(&mut slot.pending, pending);
                    allocated = true;
                    break;
                }
            }
            if allocated {
                (true, false)
            } else {
                (false, true)
            }
        } else {
            (false, true)
        }
    };
    if release_pin {
        module_put();
    }
    accepted
}

fn retain_legacy_pcie_restore_for_identity(
    id: PciIdentity,
    ident: LegacyPcieIdentity,
    owner_gen: u64,
    handoff: bool,
    pending: &nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore,
) -> bool {
    retain_legacy_pcie_restore_with_hooks(
        id,
        ident,
        owner_gen,
        handoff,
        pending,
        real_gv100_module_get,
        real_gv100_module_put,
    )
}

fn load_retained_legacy_pcie_restore_verified_with_bridge_probe(
    id: PciIdentity,
    ident: LegacyPcieIdentity,
    current_upstream: UpstreamPortProbe,
    new_owner_gen: u64,
    module_get: fn() -> bool,
    module_put: fn(),
    bridge_present: fn(nv_rs_core::gpu::pcie_bif::UpstreamPortId) -> BridgePresence,
) -> RetainedLegacyPcieLoad {
    enum LoadAttempt {
        Done(RetainedLegacyPcieLoad, usize),
        NeedSplitPin(usize),
    }

    fn adopt_matching_bridge_slot(
        slots: &mut [RetainedLegacyPcieSlot; RETAINED_LEGACY_PCIE_SLOTS],
        dst_idx: usize,
        cur_port: nv_rs_core::gpu::pcie_bif::UpstreamPortId,
        new_owner_gen: u64,
    ) -> Result<usize, ()> {
        if let Some(b_idx) = find_matching_upstream_slot(slots, cur_port, new_owner_gen, |_, s| {
            s.pending.is_upstream_only()
        }) {
            if slots[b_idx].owner_gen != 0 && slots[b_idx].owner_gen != new_owner_gen {
                return Err(());
            }
            slots[dst_idx].pending.upstream_tls = slots[b_idx].pending.upstream_tls;
            slots[dst_idx].pending.upstream_port = Some(cur_port);
            return Ok(usize::from(retire_retained_legacy_pcie_slot(
                &mut slots[b_idx],
            )));
        }
        if let Some(c_idx) =
            find_matching_upstream_slot(slots, cur_port, new_owner_gen, |i, s| {
                i != dst_idx && !s.pending.is_upstream_only() && s.pending.upstream_tls.is_some()
            })
        {
            if slots[c_idx].owner_gen != 0 && slots[c_idx].owner_gen != new_owner_gen {
                return Err(());
            }
            slots[dst_idx].pending.upstream_tls = slots[c_idx].pending.upstream_tls;
            slots[dst_idx].pending.upstream_port = Some(cur_port);
            slots[c_idx].pending.upstream_tls = None;
            slots[c_idx].pending.upstream_port = None;
        }
        Ok(0)
    }

    fn try_load_locked(
        key: u64,
        ident: LegacyPcieIdentity,
        current_upstream: UpstreamPortProbe,
        new_owner_gen: u64,
        has_split_pin: bool,
        absent_ids: &[(u32, u64)],
    ) -> LoadAttempt {
        let mut puts = usize::from(has_split_pin);
        let _guard = LegacyPcieRetentionGuard::lock();
        // SAFETY: `LegacyPcieRetentionGuard` serializes access to `RETAINED_LEGACY_PCIE_RESTORE`.
        let slots = unsafe { &mut *RETAINED_LEGACY_PCIE_RESTORE.0.get() };

        // Pass 1: Match our physical GPU's endpoint slot by verified identity across ANY BDF.
        if let Some(idx) = slots.iter().position(|s| {
            s.occupied
                && !s.pending.is_upstream_only()
                && s.match_identity(ident) == RetainedLegacyPcieMatch::SameVerified
        }) {
            if new_owner_gen == 0
                || (slots[idx].owner_gen != 0 && slots[idx].owner_gen != new_owner_gen)
            {
                return LoadAttempt::Done(RetainedLegacyPcieLoad::UnverifiedIdentity, puts);
            }
            if slots[idx].reserved && slots[idx].pending.is_empty() {
                return LoadAttempt::Done(RetainedLegacyPcieLoad::None, puts);
            }
            if slots[idx].pending.upstream_tls.is_some() {
                match current_upstream {
                    UpstreamPortProbe::ReadFailed { .. } => {
                        return LoadAttempt::Done(RetainedLegacyPcieLoad::UnverifiedBridge, puts);
                    }
                    UpstreamPortProbe::Verified(cur)
                        if upstream_port_matches_slot(&slots[idx], cur, new_owner_gen) =>
                    {
                        slots[idx].pending.upstream_port = Some(cur);
                        slots[idx].retain_corroborated_identity(ident);
                        slots[idx].bdf_key = key;
                        slots[idx].owner_gen = new_owner_gen;
                        let mut copy = EMPTY_PENDING_LEGACY_PCIE;
                        copy_pending_legacy_pcie(&mut copy, &slots[idx].pending);
                        return LoadAttempt::Done(RetainedLegacyPcieLoad::Verified(copy), puts);
                    }
                    UpstreamPortProbe::Verified(cur)
                        if upstream_port_reduced_dsn_uncertain(
                            slots[idx].pending.upstream_port,
                            cur,
                        ) =>
                    {
                        return LoadAttempt::Done(RetainedLegacyPcieLoad::UnverifiedBridge, puts);
                    }
                    UpstreamPortProbe::Verified(cur)
                        if upstream_port_proven_replaced(
                            slots[idx].pending.upstream_port,
                            cur,
                            absent_ids,
                        ) =>
                    {
                        // Original bridge at this BDF was proven absent across PCI; drop the
                        // obsolete upstream obligation without creating a zombie bridge slot.
                        slots[idx].pending.upstream_tls = None;
                        slots[idx].pending.upstream_port = None;
                    }
                    UpstreamPortProbe::Verified(_) | UpstreamPortProbe::Absent => {
                        // GPU moved under a verified different or absent upstream port: preserve
                        // the original upstream port's restoration obligation in a separate
                        // unowned bridge-only slot so endpoint recovery proceeds on the new link
                        // without discarding the still-installed bridge's work.
                        let bridge_only = slots[idx].pending.upstream_only();
                        let dup_exists = slots.iter().any(|s| {
                            s.occupied
                                && s.pending.is_upstream_only()
                                && upstream_port_same_bridge(
                                    s.pending.upstream_port,
                                    bridge_only.upstream_port,
                                )
                        });
                        if !dup_exists {
                            let Some(free_idx) = slots.iter().position(|s| !s.occupied) else {
                                return LoadAttempt::Done(
                                    RetainedLegacyPcieLoad::UnverifiedBridge,
                                    puts,
                                );
                            };
                            if !has_split_pin {
                                return LoadAttempt::NeedSplitPin(puts);
                            }
                            let orig_bdf = slots[idx].bdf_key;
                            let bslot = &mut slots[free_idx];
                            bslot.occupied = true;
                            bslot.bdf_key = orig_bdf;
                            bslot.dsn = 0;
                            nv_rs_core::le::idx::zero(&mut bslot.silicon_uuid);
                            bslot.boot0 = 0;
                            bslot.owner_gen = 0;
                            bslot.reserved = false;
                            bslot.module_pinned = true;
                            copy_pending_legacy_pcie(&mut bslot.pending, &bridge_only);
                            puts -= 1;
                        }
                        slots[idx].pending.upstream_tls = None;
                        slots[idx].pending.upstream_port = None;
                    }
                }
            } else if let UpstreamPortProbe::ReadFailed { bdf_key } = current_upstream {
                if slots.iter().any(|s| {
                    s.occupied
                        && s.pending.upstream_tls.is_some()
                        && (s.owner_gen == 0
                            || s.owner_gen == new_owner_gen
                            || (bdf_key.is_some() && s.pending.upstream_port.is_some()))
                        && upstream_port_matches_failed_probe(s.pending.upstream_port, bdf_key)
                }) {
                    return LoadAttempt::Done(RetainedLegacyPcieLoad::UnverifiedBridge, puts);
                }
            }
            if let UpstreamPortProbe::Verified(cur) = current_upstream {
                match adopt_matching_bridge_slot(slots, idx, cur, new_owner_gen) {
                    Ok(extra_puts) => puts += extra_puts,
                    Err(()) => {
                        return LoadAttempt::Done(RetainedLegacyPcieLoad::UnverifiedBridge, puts);
                    }
                }
                if slots[idx].pending.upstream_tls.is_none()
                    && has_reduced_dsn_upstream_slot(slots, cur)
                {
                    return LoadAttempt::Done(RetainedLegacyPcieLoad::UnverifiedBridge, puts);
                }
                puts += retire_replaced_bridge_slots(slots, cur, absent_ids);
            }
            slots[idx].retain_corroborated_identity(ident);
            slots[idx].bdf_key = key;
            slots[idx].owner_gen = new_owner_gen;
            let mut copy = EMPTY_PENDING_LEGACY_PCIE;
            copy_pending_legacy_pcie(&mut copy, &slots[idx].pending);
            return LoadAttempt::Done(RetainedLegacyPcieLoad::Verified(copy), puts);
        }

        // Pass 2: Handle any non-bridge-only slot at this same BDF (unverified identity or
        // verified hot-swap replacement GPU).
        if let Some(idx) = slots
            .iter()
            .position(|s| s.occupied && !s.pending.is_upstream_only() && s.bdf_key == key)
        {
            if !(slots[idx].reserved && slots[idx].pending.is_empty()) {
                if new_owner_gen == 0
                    || (slots[idx].owner_gen != 0 && slots[idx].owner_gen != new_owner_gen)
                {
                    return LoadAttempt::Done(RetainedLegacyPcieLoad::UnverifiedIdentity, puts);
                }
                match slots[idx].match_identity(ident) {
                    RetainedLegacyPcieMatch::Unverified => {
                        return LoadAttempt::Done(
                            RetainedLegacyPcieLoad::UnverifiedIdentity,
                            puts,
                        );
                    }
                    RetainedLegacyPcieMatch::DifferentDevice => {
                        if has_unverified_endpoint_recovery(slots, ident) {
                            return LoadAttempt::Done(
                                RetainedLegacyPcieLoad::UnverifiedIdentity,
                                puts,
                            );
                        }
                        if slots[idx].pending.upstream_tls.is_some() {
                            match current_upstream {
                                UpstreamPortProbe::ReadFailed { .. } => {
                                    return LoadAttempt::Done(
                                        RetainedLegacyPcieLoad::UnverifiedBridge,
                                        puts,
                                    );
                                }
                                UpstreamPortProbe::Verified(cur)
                                    if upstream_port_matches_slot(
                                        &slots[idx],
                                        cur,
                                        new_owner_gen,
                                    ) =>
                                {
                                    let mut bridge_only = slots[idx].pending.upstream_only();
                                    bridge_only.upstream_port = Some(cur);
                                    copy_pending_legacy_pcie(
                                        &mut slots[idx].pending,
                                        &bridge_only,
                                    );
                                    slots[idx].dsn = 0;
                                    nv_rs_core::le::idx::zero(&mut slots[idx].silicon_uuid);
                                    slots[idx].boot0 = 0;
                                    slots[idx].owner_gen = new_owner_gen;
                                    slots[idx].reserved = false;
                                    return LoadAttempt::Done(
                                        RetainedLegacyPcieLoad::Verified(bridge_only),
                                        puts,
                                    );
                                }
                                UpstreamPortProbe::Verified(cur)
                                    if upstream_port_reduced_dsn_uncertain(
                                        slots[idx].pending.upstream_port,
                                        cur,
                                    ) =>
                                {
                                    return LoadAttempt::Done(
                                        RetainedLegacyPcieLoad::UnverifiedBridge,
                                        puts,
                                    );
                                }
                                UpstreamPortProbe::Verified(cur)
                                    if upstream_port_proven_replaced(
                                        slots[idx].pending.upstream_port,
                                        cur,
                                        absent_ids,
                                    ) =>
                                {
                                    // Original bridge at this BDF was proven absent across PCI and
                                    // the endpoint belongs to a different GPU; retire the whole
                                    // slot so the replacement GPU can reserve cleanly on first open.
                                    puts += usize::from(retire_retained_legacy_pcie_slot(
                                        &mut slots[idx],
                                    ));
                                }
                                UpstreamPortProbe::Verified(_) | UpstreamPortProbe::Absent => {
                                    // Verified replacement GPU under a different/absent bridge:
                                    // retire the old endpoint's BAR0 baselines, but keep the
                                    // original upstream port's bridge-only obligation unowned so
                                    // it remains recoverable when that port is probed again.
                                    let bridge_only = slots[idx].pending.upstream_only();
                                    let dup_exists = slots.iter().enumerate().any(|(i, s)| {
                                        i != idx
                                            && s.occupied
                                            && s.pending.is_upstream_only()
                                            && upstream_port_same_bridge(
                                                s.pending.upstream_port,
                                                bridge_only.upstream_port,
                                            )
                                    });
                                    if dup_exists {
                                        puts += usize::from(retire_retained_legacy_pcie_slot(
                                            &mut slots[idx],
                                        ));
                                    } else {
                                        copy_pending_legacy_pcie(
                                            &mut slots[idx].pending,
                                            &bridge_only,
                                        );
                                        slots[idx].dsn = 0;
                                        nv_rs_core::le::idx::zero(&mut slots[idx].silicon_uuid);
                                        slots[idx].boot0 = 0;
                                        slots[idx].owner_gen = 0;
                                        slots[idx].reserved = false;
                                    }
                                }
                            }
                        } else {
                            puts += usize::from(retire_retained_legacy_pcie_slot(&mut slots[idx]));
                        }
                    }
                    RetainedLegacyPcieMatch::SameVerified => {}
                }
            } else if slots[idx].owner_gen != 0 && slots[idx].owner_gen != new_owner_gen {
                return LoadAttempt::Done(RetainedLegacyPcieLoad::UnverifiedIdentity, puts);
            }
        }

        // Cross-BDF fail-closed guard: if any occupied non-empty endpoint record remains a
        // possible identity match without comparable identifiers (e.g., stored UUID-only and
        // reprobed DSN-only at a new BDF), never proceed as None or split out bridge-only work.
        if has_unverified_endpoint_recovery(slots, ident) {
            return LoadAttempt::Done(RetainedLegacyPcieLoad::UnverifiedIdentity, puts);
        }

        // Pass 3: Match any pending upstream bridge obligation for the current upstream port
        // (independent of GPU BDF). Unrelated bridge records remain intact without blocking
        // initialization on other ports.
        match current_upstream {
            UpstreamPortProbe::ReadFailed { bdf_key } => {
                if slots.iter().any(|s| {
                    s.occupied
                        && s.pending.upstream_tls.is_some()
                        && (s.owner_gen == 0
                            || s.owner_gen == new_owner_gen
                            || (bdf_key.is_some() && s.pending.upstream_port.is_some()))
                        && upstream_port_matches_failed_probe(s.pending.upstream_port, bdf_key)
                }) {
                    return LoadAttempt::Done(RetainedLegacyPcieLoad::UnverifiedBridge, puts);
                }
            }
            UpstreamPortProbe::Verified(cur) => {
                if let Some(b_idx) =
                    find_matching_upstream_slot(slots, cur, new_owner_gen, |_, s| {
                        s.pending.is_upstream_only()
                    })
                {
                    if new_owner_gen == 0 {
                        return LoadAttempt::Done(RetainedLegacyPcieLoad::UnverifiedIdentity, puts);
                    }
                    if slots[b_idx].owner_gen != 0 && slots[b_idx].owner_gen != new_owner_gen {
                        return LoadAttempt::Done(RetainedLegacyPcieLoad::UnverifiedBridge, puts);
                    }
                    slots[b_idx].bdf_key = key;
                    slots[b_idx].owner_gen = new_owner_gen;
                    slots[b_idx].pending.upstream_port = Some(cur);
                    puts += retire_replaced_bridge_slots(slots, cur, absent_ids);
                    let mut copy = EMPTY_PENDING_LEGACY_PCIE;
                    copy_pending_legacy_pcie(&mut copy, &slots[b_idx].pending);
                    return LoadAttempt::Done(RetainedLegacyPcieLoad::Verified(copy), puts);
                }
                // A different GPU at a different endpoint BDF under the verified original port
                // can still claim an unowned combined slot's upstream bridge obligation without
                // adopting or discarding the absent GPU's BAR0 work.
                if let Some(c_idx) =
                    find_matching_upstream_slot(slots, cur, new_owner_gen, |_, s| {
                        !s.pending.is_upstream_only() && s.pending.upstream_tls.is_some()
                    })
                {
                    if new_owner_gen == 0 {
                        return LoadAttempt::Done(RetainedLegacyPcieLoad::UnverifiedIdentity, puts);
                    }
                    if slots[c_idx].owner_gen != 0 && slots[c_idx].owner_gen != new_owner_gen {
                        return LoadAttempt::Done(RetainedLegacyPcieLoad::UnverifiedBridge, puts);
                    }
                    let Some(free_idx) = slots.iter().position(|s| !s.occupied) else {
                        return LoadAttempt::Done(RetainedLegacyPcieLoad::UnverifiedBridge, puts);
                    };
                    if !has_split_pin {
                        return LoadAttempt::NeedSplitPin(puts);
                    }
                    let mut bridge_only = slots[c_idx].pending.upstream_only();
                    bridge_only.upstream_port = Some(cur);
                    let bslot = &mut slots[free_idx];
                    bslot.occupied = true;
                    bslot.bdf_key = key;
                    bslot.dsn = 0;
                    nv_rs_core::le::idx::zero(&mut bslot.silicon_uuid);
                    bslot.boot0 = 0;
                    bslot.owner_gen = new_owner_gen;
                    bslot.reserved = false;
                    bslot.module_pinned = true;
                    copy_pending_legacy_pcie(&mut bslot.pending, &bridge_only);
                    puts -= 1;
                    slots[c_idx].pending.upstream_tls = None;
                    slots[c_idx].pending.upstream_port = None;
                    puts += retire_replaced_bridge_slots(slots, cur, absent_ids);
                    return LoadAttempt::Done(RetainedLegacyPcieLoad::Verified(bridge_only), puts);
                }
                if has_reduced_dsn_upstream_slot(slots, cur) {
                    return LoadAttempt::Done(RetainedLegacyPcieLoad::UnverifiedBridge, puts);
                }
                if new_owner_gen != 0 {
                    puts += retire_replaced_bridge_slots(slots, cur, absent_ids);
                }
            }
            UpstreamPortProbe::Absent => {}
        }

        LoadAttempt::Done(RetainedLegacyPcieLoad::None, puts)
    }

    let mut absent_buf = [(0u32, 0u64); MAX_PROVEN_ABSENT_BRIDGES];
    let absent_len = match current_upstream {
        UpstreamPortProbe::Verified(cur) => {
            collect_proven_absent_bridges(cur, bridge_present, &mut absent_buf)
        }
        UpstreamPortProbe::ReadFailed { .. } | UpstreamPortProbe::Absent => 0,
    };
    let absent_ids = &absent_buf[..absent_len];
    let key = gp100_bdf_key(id);
    let (loaded, puts) = match try_load_locked(
        key,
        ident,
        current_upstream,
        new_owner_gen,
        false,
        absent_ids,
    ) {
        LoadAttempt::Done(res, puts) => (res, puts),
        LoadAttempt::NeedSplitPin(pre_puts) => {
            for _ in 0..pre_puts {
                module_put();
            }
            if !module_get() {
                return RetainedLegacyPcieLoad::UnverifiedBridge;
            }
            match try_load_locked(
                key,
                ident,
                current_upstream,
                new_owner_gen,
                true,
                absent_ids,
            ) {
                LoadAttempt::Done(res, puts) => (res, puts),
                LoadAttempt::NeedSplitPin(retry_puts) => {
                    (RetainedLegacyPcieLoad::UnverifiedBridge, retry_puts)
                }
            }
        }
    };
    for _ in 0..puts {
        module_put();
    }
    loaded
}

#[cfg(test)]
fn load_retained_legacy_pcie_restore_verified_with_hooks(
    id: PciIdentity,
    ident: LegacyPcieIdentity,
    current_upstream: UpstreamPortProbe,
    new_owner_gen: u64,
    module_get: fn() -> bool,
    module_put: fn(),
) -> RetainedLegacyPcieLoad {
    load_retained_legacy_pcie_restore_verified_with_bridge_probe(
        id,
        ident,
        current_upstream,
        new_owner_gen,
        module_get,
        module_put,
        test_bridge_absent,
    )
}

fn has_any_retained_legacy_pcie_slot() -> bool {
    let _guard = LegacyPcieRetentionGuard::lock();
    // SAFETY: `LegacyPcieRetentionGuard` serializes access to `RETAINED_LEGACY_PCIE_RESTORE`.
    let slots = unsafe { &*RETAINED_LEGACY_PCIE_RESTORE.0.get() };
    slots.iter().any(|slot| slot.occupied)
}

fn load_retained_legacy_pcie_restore_verified(
    id: PciIdentity,
    ident: LegacyPcieIdentity,
    current_upstream: UpstreamPortProbe,
    new_owner_gen: u64,
) -> RetainedLegacyPcieLoad {
    load_retained_legacy_pcie_restore_verified_with_bridge_probe(
        id,
        ident,
        current_upstream,
        new_owner_gen,
        real_gv100_module_get,
        real_gv100_module_put,
        real_bridge_identity_present,
    )
}

fn clear_retained_legacy_pcie_restore_with_hooks(
    _id: PciIdentity,
    owner_gen: u64,
    module_put: fn(),
) {
    if owner_gen == 0 {
        return;
    }
    let need_put = {
        let _guard = LegacyPcieRetentionGuard::lock();
        // SAFETY: `LegacyPcieRetentionGuard` serializes access to `RETAINED_LEGACY_PCIE_RESTORE`.
        let slots = unsafe { &mut *RETAINED_LEGACY_PCIE_RESTORE.0.get() };
        let mut pinned = false;
        for slot in slots.iter_mut() {
            if slot.occupied && slot.owner_gen == owner_gen {
                pinned = retire_retained_legacy_pcie_slot(slot);
                break;
            }
        }
        pinned
    };
    if need_put {
        module_put();
    }
}

fn clear_retained_legacy_pcie_restore(id: PciIdentity, owner_gen: u64) {
    clear_retained_legacy_pcie_restore_with_hooks(id, owner_gen, real_gv100_module_put);
}

/// Retries any pending legacy PCIe control baseline restoration before PCI access is retired
/// during device removal. If restoration still fails, retains the pending baseline for the
/// same physical GPU in `RETAINED_LEGACY_PCIE_RESTORE` so unbind never discards the only copy.
/// # Safety
/// `storage` is a live `KernelGpu` whose owner holds the serialized operation lock
/// before `nv_rs_pci_mark_removed` tears down register access.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_retry_legacy_pcie_restore(storage: *mut KernelGpu) -> i32 {
    // SAFETY: Caller guarantees `storage` is a live `KernelGpu` under the serialized operation lock.
    unsafe {
        if !valid(storage) {
            return -22;
        }
        let gpu = &*storage;
        if gpu.legacy_pcie_handed_off.load(Ordering::Acquire) {
            return 0;
        }
        if try_revalidate_legacy_pcie_identity(gpu) != LegacyPcieIdentityCheck::Verified {
            return -5;
        }
        let mut pending = load_gpu_pending_legacy_pcie_restore(gpu);
        if pending.is_empty() {
            if !gpu.legacy_pcie_handed_off.swap(true, Ordering::AcqRel) {
                if let Some(id) = gpu.pci_identity {
                    release_unused_legacy_pcie_slot_for_identity(id, gpu.legacy_pcie_owner_gen);
                }
            }
            return 0;
        }
        let expected_port = pending.upstream_port;
        let current_port = read_upstream_port_id(gpu.pci.as_ptr());
        let mut io = DirectPciRegIo(gpu.pci.as_ptr());
        let res = pending.try_restore_with_upstream(
            &mut io,
            current_port,
            |target_gen| restore_upstream_target_gen(gpu.pci.as_ptr(), expected_port, target_gen),
            |us| nv_rs_os_busy_us(us),
        );
        // One-way handoff at removal: consume the local pending copy so a deferred final
        // `close_resources` can never recreate or overwrite a slot already cleared or claimed
        // by a verified successor binding.
        if res.is_ok() && pending.is_empty() {
            store_gpu_pending_legacy_pcie_restore(gpu, &EMPTY_PENDING_LEGACY_PCIE);
            gpu.legacy_pcie_handed_off.store(true, Ordering::Release);
            if let Some(id) = gpu.pci_identity {
                clear_retained_legacy_pcie_restore(id, gpu.legacy_pcie_owner_gen);
            }
            0
        } else {
            let retained = if let Some(id) = gpu.pci_identity {
                retain_legacy_pcie_restore_for_identity(
                    id,
                    latched_legacy_pcie_identity(gpu),
                    gpu.legacy_pcie_owner_gen,
                    true,
                    &pending,
                )
            } else {
                false
            };
            if retained {
                store_gpu_pending_legacy_pcie_restore(gpu, &EMPTY_PENDING_LEGACY_PCIE);
                gpu.legacy_pcie_handed_off.store(true, Ordering::Release);
                -5
            } else {
                store_gpu_pending_legacy_pcie_restore(gpu, &pending);
                -12
            }
        }
    }
}


#[cfg(test)]
mod pm_tests {
    use super::*;

    #[test]
    fn removal_status_preserves_gv100_handoff_and_reserves_121_for_per_gpu_pcie() {
        assert_eq!(removal_recovery_status(true, false, false, false), -5);
        assert_eq!(removal_recovery_status(false, false, true, true), -5);
        assert_eq!(removal_recovery_status(false, true, true, true), -5);
        assert_eq!(removal_recovery_status(false, true, false, false), -11);
        assert_eq!(removal_recovery_status(false, false, false, true), -121);
        assert_eq!(removal_recovery_status(false, false, false, false), 0);
    }

    #[cfg(feature = "host")]
    #[test]
    fn gp102_removal_keeps_the_idle_pcie_target_until_restore_is_confirmed() {
        unsafe extern "C" {
            fn fixture_pci_create() -> *mut core::ffi::c_void;
            fn fixture_pci_close(pci: *mut core::ffi::c_void) -> i32;
            fn fixture_mmio_enable();
            fn fixture_mmio_disable();
            fn fixture_mmio_set(offset: u64, value: u32);
        }
        // SAFETY: the fixture owns a fresh PCI object and this test owns the
        // pinned GPU storage, enabling and disabling its isolated MMIO map
        // around the fixture GPU preparation/close lifecycle.
        unsafe {
            let pci = fixture_pci_create();
            assert!(!pci.is_null());
            fixture_mmio_enable();
            fixture_mmio_set(
                u64::from(nv_rs_core::gpu::pcie_bif::NV_XVE_LINK_CONTROL_STATUS),
                (16 << 20) | (1 << 16),
            );
            fixture_mmio_set(
                u64::from(nv_rs_core::gpu::pcie_bif::NV_XVE_LINK_SPEED_CONTROL),
                0x0064_0003,
            );
            let info = ProbeInfo {
                vendor: 0x10de,
                device: 0x1b06,
                subvendor: 0x10de,
                subdevice: 0,
                boot0: 0x1340_00a1,
                boot1: 0,
                boot42: 0x1340_0000,
            };
            let storage = Box::into_raw(Box::new(core::mem::MaybeUninit::<KernelGpu>::uninit()));
            assert_eq!(nv_rs_gpu_prepare(pci, &info, storage.cast()), 0);
            let raw = storage.cast::<KernelGpu>();
            (*raw)
                .retained_idle_pcie_gen
                .set(Some(nv_rs_core::gpu::pcie_bif::PcieSpeed::Gen3));

            assert_eq!(nv_rs_gpu_retry_gv100_p0_restore(raw), PCIE_RESTORE_INCOMPLETE);
            assert_eq!(
                (*raw).retained_idle_pcie_gen.get(),
                Some(nv_rs_core::gpu::pcie_bif::PcieSpeed::Gen3),
                "an unconfirmed restore keeps the per-GPU target for a retry"
            );
            assert_eq!(nv_rs_gpu_retry_gv100_p0_restore(raw), PCIE_RESTORE_INCOMPLETE);

            // Once the link reads back at the saved target and the PEX command
            // has completed, the retry clears it.
            fixture_mmio_set(
                u64::from(nv_rs_core::gpu::pcie_bif::NV_XVE_LINK_CONTROL_STATUS),
                (16 << 20) | (3 << 16),
            );
            fixture_mmio_set(
                u64::from(nv_rs_core::gpu::pcie_bif::NV_XVE_PEX_LINK_CONTROL),
                0,
            );
            assert_eq!(nv_rs_gpu_retry_gv100_p0_restore(raw), 0);
            assert_eq!((*raw).retained_idle_pcie_gen.get(), None);

            assert_eq!(nv_rs_gpu_close(raw), 0);
            drop(Box::from_raw(storage));
            fixture_mmio_disable();
            assert_eq!(fixture_pci_close(pci), 0);
        }
    }

    #[test]
    fn s3_standby_resume_and_nested_count() {
        let pm = PmState::new();
        assert!(!pm.is_suspended());
        assert_eq!(pm.begin_resume(), ResumeDecision::AlreadyRunning);
        assert_eq!(pm.begin_suspend(PmAction::Resume, false), Err(-22));

        assert_eq!(
            pm.begin_suspend(PmAction::Standby, true),
            Ok(SuspendDecision::Perform)
        );
        assert!(pm.is_suspended());
        assert_eq!(pm.suspend_count(), 0);

        // Nested suspend increments suspend_count without repeating hardware teardown.
        assert_eq!(
            pm.begin_suspend(PmAction::Standby, false),
            Ok(SuspendDecision::Nested)
        );
        assert_eq!(pm.suspend_count(), 1);

        // First resume decrements nested depth and stays suspended.
        assert_eq!(pm.begin_resume(), ResumeDecision::NestedRemaining);
        assert!(pm.is_suspended());
        assert_eq!(pm.suspend_count(), 0);

        // Final resume performs hardware restore with saved runtime flag.
        assert_eq!(
            pm.begin_resume(),
            ResumeDecision::Perform {
                from_hibernate: false,
                restart_runtime: true,
            }
        );
        pm.finish_resume();
        assert!(!pm.is_suspended());
        assert_eq!(pm.transitions(), 1);
    }

    #[test]
    fn s4_hibernate_restore_and_rollback() {
        let pm = PmState::new();
        assert_eq!(
            pm.begin_suspend(PmAction::Hibernate, false),
            Ok(SuspendDecision::Perform)
        );
        assert_eq!(
            pm.begin_resume(),
            ResumeDecision::Perform {
                from_hibernate: true,
                restart_runtime: false,
            }
        );
        pm.finish_resume();
        assert!(!pm.is_suspended());
        assert_eq!(pm.transitions(), 1);

        // Rollback clears suspended state cleanly.
        assert_eq!(
            pm.begin_suspend(PmAction::Standby, true),
            Ok(SuspendDecision::Perform)
        );
        pm.rollback_suspend();
        assert!(!pm.is_suspended());
        assert_eq!(pm.begin_resume(), ResumeDecision::AlreadyRunning);
    }

    #[test]
    fn rtd3_runtime_suspend_busy_eagain_and_resume() {
        let pm = PmState::new();
        // Active lease (refs > 1) returns -EAGAIN (-11), matching rm_transition_dynamic_power bTryAgain.
        assert_eq!(pm.runtime_suspend(2, true), Err(-11));
        assert!(!pm.is_runtime_suspended());

        // Idle (refs == 1) enters runtime suspend.
        assert_eq!(
            pm.runtime_suspend(1, true),
            Ok(RuntimeSuspendDecision::Perform)
        );
        assert!(pm.is_runtime_suspended());
        assert_eq!(
            pm.runtime_suspend(1, true),
            Ok(RuntimeSuspendDecision::Noop)
        );

        // Runtime resume returns saved runtime_engines state.
        assert_eq!(
            pm.runtime_resume(),
            RuntimeResumeDecision::Perform {
                restart_runtime: true
            }
        );
        assert!(!pm.is_runtime_suspended());
        assert_eq!(pm.runtime_resume(), RuntimeResumeDecision::Noop);
        assert_eq!(pm.transitions(), 1);
    }

    #[test]
    fn system_suspend_overrides_rtd3_runtime_suspend() {
        let pm = PmState::new();
        assert_eq!(
            pm.runtime_suspend(1, true),
            Ok(RuntimeSuspendDecision::Perform)
        );
        // Entering S3 while runtime-suspended preserves saved runtime_engines flag.
        assert_eq!(
            pm.begin_suspend(PmAction::Standby, false),
            Ok(SuspendDecision::Perform)
        );
        // While system-suspended, runtime PM is a no-op (matches rm_transition_dynamic_power flag check).
        assert_eq!(
            pm.runtime_suspend(1, false),
            Ok(RuntimeSuspendDecision::Noop)
        );
        assert_eq!(pm.runtime_resume(), RuntimeResumeDecision::Noop);
        assert_eq!(
            pm.begin_resume(),
            ResumeDecision::Perform {
                from_hibernate: false,
                restart_runtime: true,
            }
        );
        pm.finish_resume();
        assert!(!pm.is_suspended());
        assert!(!pm.is_runtime_suspended());
    }

    #[test]
    fn idle_gpu_suspend_resume_does_not_spuriously_boot_runtime() {
        let pm = PmState::new();
        // Laptop dGPU never opened before S3/s2idle (`runtime_was_active = false`).
        assert_eq!(
            pm.begin_suspend(PmAction::Standby, false),
            Ok(SuspendDecision::Perform)
        );
        assert_eq!(
            pm.begin_resume(),
            ResumeDecision::Perform {
                from_hibernate: false,
                restart_runtime: false,
            }
        );
        pm.finish_resume();
        assert!(!pm.is_suspended());

        // Same for RTD3 when dGPU runtime was never started.
        assert_eq!(
            pm.runtime_suspend(1, false),
            Ok(RuntimeSuspendDecision::Perform)
        );
        assert_eq!(
            pm.runtime_resume(),
            RuntimeResumeDecision::Perform {
                restart_runtime: false,
            }
        );
        assert!(!pm.is_runtime_suspended());
    }

    #[test]
    fn repeated_active_s3_cycles_preserve_restart_runtime() {
        let pm = PmState::new();
        for cycle in 1u32..=4 {
            assert_eq!(
                pm.begin_suspend(PmAction::Standby, true),
                Ok(SuspendDecision::Perform)
            );
            assert!(pm.is_suspended());
            assert_eq!(
                pm.begin_resume(),
                ResumeDecision::Perform {
                    from_hibernate: false,
                    restart_runtime: true,
                }
            );
            pm.finish_resume();
            assert!(!pm.is_suspended());
            assert_eq!(pm.transitions(), cycle);
        }
    }

    #[test]
    fn rtd3_runtime_resume_preserves_state_and_restart_intent_across_failed_recovery() {
        let pm = PmState::new();
        assert_eq!(
            pm.runtime_suspend(1, true),
            Ok(RuntimeSuspendDecision::Perform)
        );
        assert!(pm.is_runtime_suspended());
        assert_eq!(pm.transitions(), 0);

        // First runtime resume attempt begins, then fails retained-DMA recovery before commit.
        assert_eq!(
            pm.begin_runtime_resume(),
            RuntimeResumeDecision::Perform {
                restart_runtime: true,
            }
        );
        assert!(pm.is_runtime_suspended());
        assert_eq!(pm.transitions(), 0);

        // Retry runtime resume must still observe runtime-suspended state AND restart_runtime.
        assert_eq!(
            pm.begin_runtime_resume(),
            RuntimeResumeDecision::Perform {
                restart_runtime: true,
            }
        );
        assert!(pm.is_runtime_suspended());
        assert_eq!(pm.transitions(), 0);

        // Once recovery succeeds, finish_runtime_resume commits the transition once.
        pm.finish_runtime_resume();
        assert!(!pm.is_runtime_suspended());
        assert_eq!(pm.transitions(), 1);
        assert_eq!(pm.begin_runtime_resume(), RuntimeResumeDecision::Noop);
        assert_eq!(pm.runtime_resume(), RuntimeResumeDecision::Noop);

        // Extra finish call is a no-op and does not double-count transitions.
        pm.finish_runtime_resume();
        assert_eq!(pm.transitions(), 1);
    }

    #[test]
    fn rtd3_failed_runtime_resume_preserves_restart_intent_for_system_suspend_and_idle_retry() {
        // Case 1: System suspend after a failed runtime resume keeps saved restart_runtime intent.
        let pm = PmState::new();
        assert_eq!(
            pm.runtime_suspend(1, true),
            Ok(RuntimeSuspendDecision::Perform)
        );
        assert_eq!(
            pm.begin_runtime_resume(),
            RuntimeResumeDecision::Perform {
                restart_runtime: true,
            }
        );
        // Recovery failed (no finish_runtime_resume). Entering S3 with runtime_was_active=false
        // still preserves PM_FLAG_RUNTIME_ENGINES_SAVED.
        assert_eq!(
            pm.begin_suspend(PmAction::Standby, false),
            Ok(SuspendDecision::Perform)
        );
        // While system-suspended, finish_runtime_resume must NOT clear PM_FLAG_SUSPENDED.
        pm.finish_runtime_resume();
        assert!(pm.is_suspended());
        assert_eq!(pm.transitions(), 0);
        assert_eq!(
            pm.begin_resume(),
            ResumeDecision::Perform {
                from_hibernate: false,
                restart_runtime: true,
            }
        );
        pm.finish_resume();
        assert!(!pm.is_suspended());
        assert!(!pm.is_runtime_suspended());
        assert_eq!(pm.transitions(), 1);

        // Case 2: Idle GPU (runtime_was_active=false) failed runtime resume preserves restart=false.
        let idle_pm = PmState::new();
        assert_eq!(
            idle_pm.runtime_suspend(1, false),
            Ok(RuntimeSuspendDecision::Perform)
        );
        assert_eq!(
            idle_pm.begin_runtime_resume(),
            RuntimeResumeDecision::Perform {
                restart_runtime: false,
            }
        );
        assert!(idle_pm.is_runtime_suspended());
        assert_eq!(
            idle_pm.begin_runtime_resume(),
            RuntimeResumeDecision::Perform {
                restart_runtime: false,
            }
        );
        idle_pm.finish_runtime_resume();
        assert!(!idle_pm.is_runtime_suspended());
        assert_eq!(idle_pm.transitions(), 1);
    }

    #[test]
    fn failed_system_resume_retries_on_system_resume_next_s3_cycle_or_runtime_resume() {
        // 1. Direct system-resume retry after PCI enable failure (quarantine == NONE).
        let pm = PmState::new();
        assert_eq!(
            pm.begin_suspend(PmAction::Hibernate, true),
            Ok(SuspendDecision::Perform)
        );
        assert_eq!(
            pm.begin_resume(),
            ResumeDecision::Perform {
                from_hibernate: true,
                restart_runtime: true,
            }
        );
        // PCI power-on failed -> fail_resume() instead of finish_resume().
        pm.fail_resume();
        assert!(pm.is_suspended());
        assert_eq!(pm.transitions(), 0);
        // Immediate system-resume retry still performs power-on with saved flags.
        assert_eq!(
            pm.begin_resume(),
            ResumeDecision::Perform {
                from_hibernate: true,
                restart_runtime: true,
            }
        );
        pm.finish_resume();
        assert!(!pm.is_suspended());
        assert_eq!(pm.transitions(), 1);

        // 2. Failed system resume followed by another S3 suspend + resume cycle does NOT
        //    leak suspend_count into NestedRemaining; the next resume retries power-on.
        let pm2 = PmState::new();
        assert_eq!(
            pm2.begin_suspend(PmAction::Standby, true),
            Ok(SuspendDecision::Perform)
        );
        assert_eq!(
            pm2.begin_resume(),
            ResumeDecision::Perform {
                from_hibernate: false,
                restart_runtime: true,
            }
        );
        pm2.fail_resume();
        assert_eq!(pm2.suspend_count(), 0);
        // Next system suspend treats already-D3hot GPU as Nested without incrementing depth.
        assert_eq!(
            pm2.begin_suspend(PmAction::Standby, false),
            Ok(SuspendDecision::Nested)
        );
        assert_eq!(pm2.suspend_count(), 0);
        assert!(pm2.is_suspended());
        // Next system resume performs power-on and preserves restart_runtime.
        assert_eq!(
            pm2.begin_resume(),
            ResumeDecision::Perform {
                from_hibernate: false,
                restart_runtime: true,
            }
        );
        pm2.finish_resume();
        assert!(!pm2.is_suspended());
        assert_eq!(pm2.transitions(), 1);

        // 3. Failed system resume followed by runtime PM wakeup retries power-on cleanly
        //    via begin_runtime_resume() + finish_runtime_resume().
        let pm3 = PmState::new();
        assert_eq!(
            pm3.begin_suspend(PmAction::Standby, true),
            Ok(SuspendDecision::Perform)
        );
        // While cleanly system-suspended (before resume failure), runtime resume is a Noop.
        assert_eq!(pm3.begin_runtime_resume(), RuntimeResumeDecision::Noop);
        assert_eq!(
            pm3.begin_resume(),
            ResumeDecision::Perform {
                from_hibernate: false,
                restart_runtime: true,
            }
        );
        pm3.fail_resume();
        // Runtime suspend stays Noop (device is already powered down in D3hot).
        assert_eq!(pm3.runtime_suspend(1, false), Ok(RuntimeSuspendDecision::Noop));
        // Runtime resume now retries power-on and preserves restart_runtime.
        assert_eq!(
            pm3.begin_runtime_resume(),
            RuntimeResumeDecision::Perform {
                restart_runtime: true,
            }
        );
        // If runtime resume also fails before commit, state remains retryable.
        assert!(pm3.is_suspended());
        assert_eq!(pm3.transitions(), 0);
        assert_eq!(
            pm3.begin_runtime_resume(),
            RuntimeResumeDecision::Perform {
                restart_runtime: true,
            }
        );
        pm3.finish_runtime_resume();
        assert!(!pm3.is_suspended());
        assert!(!pm3.is_runtime_suspended());
        assert_eq!(pm3.transitions(), 1);
        assert_eq!(pm3.begin_resume(), ResumeDecision::AlreadyRunning);
        assert_eq!(pm3.begin_runtime_resume(), RuntimeResumeDecision::Noop);
    }

    #[test]
    fn has_resume_failed_tracks_failed_resume_until_recovery() {
        let pm = PmState::new();
        assert!(!pm.has_resume_failed());

        assert_eq!(
            pm.begin_suspend(PmAction::Standby, true),
            Ok(SuspendDecision::Perform)
        );
        assert!(!pm.has_resume_failed());

        assert_eq!(
            pm.begin_resume(),
            ResumeDecision::Perform {
                from_hibernate: false,
                restart_runtime: true,
            }
        );
        pm.fail_resume();
        assert!(pm.has_resume_failed());

        // Subsequent system resume recovery clears PM_FLAG_RESUME_FAILED.
        assert_eq!(
            pm.begin_resume(),
            ResumeDecision::Perform {
                from_hibernate: false,
                restart_runtime: true,
            }
        );
        assert!(pm.has_resume_failed());
        pm.finish_resume();
        assert!(!pm.has_resume_failed());

        // Runtime PM wakeup recovery after a failed system resume also clears it.
        assert_eq!(
            pm.begin_suspend(PmAction::Standby, true),
            Ok(SuspendDecision::Perform)
        );
        assert_eq!(
            pm.begin_resume(),
            ResumeDecision::Perform {
                from_hibernate: false,
                restart_runtime: true,
            }
        );
        pm.fail_resume();
        assert!(pm.has_resume_failed());
        assert_eq!(
            pm.begin_runtime_resume(),
            RuntimeResumeDecision::Perform {
                restart_runtime: true,
            }
        );
        assert!(pm.has_resume_failed());
        pm.finish_runtime_resume();
        assert!(!pm.has_resume_failed());
    }

    #[test]
    fn pm_failed_resume_preserves_retryable_restart_intent_across_worker_restart_rollback() {
        let pm = PmState::new();
        assert_eq!(
            pm.begin_suspend(PmAction::Standby, true),
            Ok(SuspendDecision::Perform)
        );
        // Simulate resume from a revoked suspend where power-on succeeded, worker restart failed,
        // revocation was re-asserted, PCI rolled back to D3hot, and fail_resume() ran.
        assert_eq!(
            pm.begin_resume(),
            ResumeDecision::Perform {
                from_hibernate: false,
                restart_runtime: true,
            }
        );
        pm.fail_resume();
        assert!(pm.is_suspended());
        assert!(pm.has_resume_failed());
        assert_eq!(pm.transitions(), 0);

        // Subsequent runtime-PM retry still sees restart_runtime=true and commits only on finish.
        assert_eq!(
            pm.begin_runtime_resume(),
            RuntimeResumeDecision::Perform {
                restart_runtime: true,
            }
        );
        assert!(pm.is_suspended());
        pm.finish_runtime_resume();
        assert!(!pm.is_suspended());
        assert!(!pm.has_resume_failed());
        assert_eq!(pm.transitions(), 1);
    }

    #[test]
    fn gv100_durable_recovery_enforces_identity_owner_gen_and_capacity() {
        static TEST_MODULE_PINS: AtomicU32 = AtomicU32::new(0);
        static TEST_MODULE_UNLOADING: AtomicBool = AtomicBool::new(false);
        fn test_module_get() -> bool {
            if TEST_MODULE_UNLOADING.load(Ordering::Acquire) {
                return false;
            }
            TEST_MODULE_PINS.fetch_add(1, Ordering::AcqRel);
            true
        }
        fn test_module_put() {
            let prev = TEST_MODULE_PINS.fetch_sub(1, Ordering::AcqRel);
            assert!(prev > 0, "unbalanced GV100 recovery module_put");
        }
        fn waiting_for_uuid(uuid: [u8; 16]) -> bool {
            let _guard = ClockRetentionGuard::lock();
            let slots = unsafe { &*RETAINED_GV100_RECOVERY.0.get() };
            slots
                .iter()
                .any(|slot| slot.occupied && !slot.reserved && slot.silicon_uuid == uuid)
        }
        TEST_MODULE_PINS.store(0, Ordering::Release);
        TEST_MODULE_UNLOADING.store(false, Ordering::Release);

        let uuid_a = [
            0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee,
            0xff, 0x01,
        ];
        let uuid_b = [
            0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee,
            0xff, 0x02,
        ];
        let boot0 = nv_rs_core::gpu::gv100_p0_boost::BOOT0_GV100;
        let saved_p0_a = nv_rs_core::gpu::gv100_p0_boost::SavedP0State {
            vid_pwm0: nv_rs_core::gpu::gv100_p0_boost::P0_VID_PERIOD,
            vid_pwm1: 0x50,
            ldiv0: 0x8710_0001,
            ldiv1: 0x8710_0001,
            orig_ndiv: [74; 4],
            max_gpc_ndiv: 190,
            cur_gpc_ndiv: 190,
            cur_vid_duty: 0x50,
            fabric_cap: u16::MAX,
            tier: nv_rs_core::gpu::gv100_p0_boost::ThermalTier::Full,
            fabric_pending: false,
            fabric_retry_lower_only: false,
        };
        let saved_p0_b = nv_rs_core::gpu::gv100_p0_boost::SavedP0State {
            vid_pwm1: 0x48,
            orig_ndiv: [81; 4],
            cur_vid_duty: 0x48,
            ..saved_p0_a
        };
        let pending_volt_a = PendingPmuVoltRestore {
            cur_uv: 950_000,
            target_uv: 830_000,
        };
        let pending_volt_b = PendingPmuVoltRestore {
            cur_uv: 975_000,
            target_uv: 845_000,
        };

        // 0) Refuse reservation when the module is already unloading or init is uncommitted.
        TEST_MODULE_UNLOADING.store(true, Ordering::Release);
        assert_eq!(
            reserve_gv100_recovery_slot_with_hooks(
                uuid_a,
                boot0,
                9,
                test_module_get,
                test_module_put,
            ),
            (false, None, None)
        );
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 0);
        TEST_MODULE_UNLOADING.store(false, Ordering::Release);

        // 1) Zero/unverifiable UUID, zero owner_gen, and non-GV100/PRI-error boot0 are rejected.
        for (bad_uuid, bad_boot0, bad_gen) in [
            ([0u8; 16], boot0, 10u64),
            (uuid_a, boot0, 0),
            (uuid_a, 0x1320_00a1, 10),
            (uuid_a, 0xbadf_0000, 10),
            (uuid_a, u32::MAX, 10),
        ] {
            assert_eq!(
                reserve_gv100_recovery_slot_with_hooks(
                    bad_uuid,
                    bad_boot0,
                    bad_gen,
                    test_module_get,
                    test_module_put,
                ),
                (false, None, None)
            );
        }
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 0);

        // 2) Owner 10 reserves slot (pinning module), records P0 + PMU VOLT, and hands off
        //    at removal; module remains pinned while recovery is pending so rmmod fails -EBUSY.
        assert_eq!(
            reserve_gv100_recovery_slot_with_hooks(
                uuid_a,
                boot0,
                10,
                test_module_get,
                test_module_put,
            ),
            (true, None, None)
        );
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 1);
        assert!(update_gv100_recovery_for_owner(
            10,
            Some(saved_p0_a),
            Some(pending_volt_a),
        ));
        handoff_gv100_recovery_at_removal_with_hooks(
            10,
            Some(saved_p0_a),
            Some(pending_volt_a),
            test_module_put,
        );
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 1);
        assert!(waiting_for_uuid(uuid_a));
        assert!(has_any_waiting_gv100_recovery());
        // Post-handoff mutations and duplicate handoffs from Owner 10 are no-ops.
        assert!(!update_gv100_recovery_for_owner(10, None, None));
        handoff_gv100_recovery_at_removal_with_hooks(10, None, None, test_module_put);
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 1);
        assert!(waiting_for_uuid(uuid_a));

        // 3) Unverifiable re-probe (None / zero UUID) and non-GV100/PRI-error boot0 block
        //    replay AND preserve the waiting record and its module pin.
        for (probe_uuid, probe_boot0) in [
            (None, boot0),
            (Some([0u8; 16]), boot0),
            (Some(uuid_a), 0x1320_00a1),
            (Some(uuid_a), 0xbadf_0000),
            (Some(uuid_a), u32::MAX),
        ] {
            assert_eq!(
                claim_retained_gv100_recovery_on_probe(probe_uuid, probe_boot0, 11),
                (None, None, false)
            );
        }
        handoff_gv100_recovery_at_removal_with_hooks(11, None, None, test_module_put);
        assert!(waiting_for_uuid(uuid_a));
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 1);

        // 4) Matching re-probe (Owner 12) claims ownership without double-pinning and imports
        //    both P0 and PMU VOLT; concurrent duplicate-UUID reserve is refused without hijacking.
        let (got_p0, got_volt, claimed) =
            claim_retained_gv100_recovery_on_probe(Some(uuid_a), boot0, 12);
        assert!(claimed);
        assert!(!waiting_for_uuid(uuid_a));
        assert!(is_gv100_slot_owned_by(12));
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 1);
        assert_eq!(got_p0, Some(saved_p0_a));
        assert_eq!(got_volt, Some(pending_volt_a));
        // Duplicate live owner cannot steal Owner 12's reserved slot; idempotent call keeps pin=1.
        assert_eq!(
            reserve_gv100_recovery_slot_with_hooks(
                uuid_a,
                boot0,
                120,
                test_module_get,
                test_module_put,
            ),
            (false, None, None)
        );
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 1);
        assert!(is_gv100_slot_owned_by(12));
        assert_eq!(
            reserve_gv100_recovery_slot_with_hooks(
                uuid_a,
                boot0,
                12,
                test_module_get,
                test_module_put,
            ),
            (true, Some(saved_p0_a), Some(pending_volt_a))
        );
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 1);
        assert!(update_gv100_recovery_for_owner(
            12,
            None,
            Some(pending_volt_a)
        ));

        // 5) Superseded old owner (Owner 10) can NEVER republish stale P0, clear Owner 12's
        //    slot, or drop its module pin.
        assert!(!update_gv100_recovery_for_owner(10, Some(saved_p0_a), None));
        handoff_gv100_recovery_at_removal_with_hooks(
            10,
            Some(saved_p0_a),
            Some(pending_volt_a),
            test_module_put,
        );
        assert!(is_gv100_slot_owned_by(12));
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 1);

        // Owner 12 finishes rollback cleanly and frees the slot + module pin at removal.
        handoff_gv100_recovery_at_removal_with_hooks(12, None, None, test_module_put);
        assert!(!has_any_waiting_gv100_recovery());
        assert!(!is_gv100_slot_owned_by(12));
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 0);
        // Even AFTER Owner 12 freed the slot, a delayed close from Owner 10 cannot republish.
        handoff_gv100_recovery_at_removal_with_hooks(
            10,
            Some(saved_p0_a),
            Some(pending_volt_a),
            test_module_put,
        );
        assert!(!has_any_waiting_gv100_recovery());
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 0);

        // 6) Replacement card (uuid_b) probing or reserving while displaced uuid_a waits NEVER
        //    inherits uuid_a's baseline and NEVER deletes uuid_a's waiting record or pin.
        assert_eq!(
            reserve_gv100_recovery_slot_with_hooks(
                uuid_a,
                boot0,
                13,
                test_module_get,
                test_module_put,
            ),
            (true, None, None)
        );
        handoff_gv100_recovery_at_removal_with_hooks(
            13,
            Some(saved_p0_a),
            None,
            test_module_put,
        );
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 1);
        assert_eq!(
            claim_retained_gv100_recovery_on_probe(Some(uuid_b), boot0, 14),
            (None, None, false)
        );
        assert!(waiting_for_uuid(uuid_a));
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 1);
        assert_eq!(
            reserve_gv100_recovery_slot_with_hooks(
                uuid_b,
                boot0,
                14,
                test_module_get,
                test_module_put,
            ),
            (true, None, None)
        );
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 2);
        assert!(waiting_for_uuid(uuid_a));
        handoff_gv100_recovery_at_removal_with_hooks(14, None, None, test_module_put);
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 1);
        assert!(waiting_for_uuid(uuid_a));
        // Displaced uuid_a reconciles later (at any PCI BDF) and frees its slot cleanly.
        let (reclaimed_p0, reclaimed_volt, reclaimed) =
            claim_retained_gv100_recovery_on_probe(Some(uuid_a), boot0, 15);
        assert!(reclaimed);
        assert_eq!(reclaimed_p0, Some(saved_p0_a));
        assert_eq!(reclaimed_volt, None);
        handoff_gv100_recovery_at_removal_with_hooks(15, None, None, test_module_put);
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 0);

        // 6b) Two waiting GV100 dies swapping PCI BDFs reconcile cleanly in BOTH probe orders
        //     without deleting or clobbering each other's waiting record.
        for claim_b_first in [false, true] {
            let base = if claim_b_first { 40 } else { 20 };
            assert_eq!(
                reserve_gv100_recovery_slot_with_hooks(
                    uuid_a,
                    boot0,
                    base,
                    test_module_get,
                    test_module_put,
                ),
                (true, None, None)
            );
            assert_eq!(
                reserve_gv100_recovery_slot_with_hooks(
                    uuid_b,
                    boot0,
                    base + 1,
                    test_module_get,
                    test_module_put,
                ),
                (true, None, None)
            );
            handoff_gv100_recovery_at_removal_with_hooks(
                base,
                Some(saved_p0_a),
                Some(pending_volt_a),
                test_module_put,
            );
            handoff_gv100_recovery_at_removal_with_hooks(
                base + 1,
                Some(saved_p0_b),
                Some(pending_volt_b),
                test_module_put,
            );
            assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 2);
            assert!(waiting_for_uuid(uuid_a));
            assert!(waiting_for_uuid(uuid_b));

            let order = if claim_b_first {
                [
                    (uuid_b, saved_p0_b, pending_volt_b, base + 2),
                    (uuid_a, saved_p0_a, pending_volt_a, base + 3),
                ]
            } else {
                [
                    (uuid_a, saved_p0_a, pending_volt_a, base + 2),
                    (uuid_b, saved_p0_b, pending_volt_b, base + 3),
                ]
            };
            for (u, expected_p0, expected_volt, owner_gen) in order {
                let (p0, volt, ok) =
                    claim_retained_gv100_recovery_on_probe(Some(u), boot0, owner_gen);
                assert!(ok);
                assert_eq!(p0, Some(expected_p0));
                assert_eq!(volt, Some(expected_volt));
            }
            assert!(!has_any_waiting_gv100_recovery());
            assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 2);
            handoff_gv100_recovery_at_removal_with_hooks(base + 2, None, None, test_module_put);
            assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 1);
            handoff_gv100_recovery_at_removal_with_hooks(base + 3, None, None, test_module_put);
            assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 0);
        }

        // 6c) Verified hardware cold reset (`REG_DEVINIT_COMPLETED` bit 1 clear) retires ONLY
        //     the matching waiting die's superseded pre-reset recovery record and releases its
        //     pin, while rejecting bus/PRI errors, unverifiable UUIDs, active slots, and
        //     leaving any other die's waiting record untouched.
        assert!(is_verified_cold_reset_word(0));
        assert!(!is_verified_cold_reset_word(
            nv_rs_core::gpu::vbios_devinit::DEVINIT_COMPLETED_BIT
        ));
        assert!(!is_verified_cold_reset_word(0xbadf_5040));
        assert!(!is_verified_cold_reset_word(0xbad0_0000));
        assert!(!is_verified_cold_reset_word(u32::MAX));

        assert_eq!(
            reserve_gv100_recovery_slot_with_hooks(
                uuid_a,
                boot0,
                60,
                test_module_get,
                test_module_put,
            ),
            (true, None, None)
        );
        assert_eq!(
            reserve_gv100_recovery_slot_with_hooks(
                uuid_b,
                boot0,
                61,
                test_module_get,
                test_module_put,
            ),
            (true, None, None)
        );
        // Active (`reserved`) slot for uuid_a cannot be retired as waiting.
        assert!(!retire_waiting_gv100_recovery_after_verified_reset_with_hooks(
            Some(uuid_a),
            boot0,
            62,
            test_module_put,
        ));
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 2);
        handoff_gv100_recovery_at_removal_with_hooks(
            60,
            Some(saved_p0_a),
            Some(pending_volt_a),
            test_module_put,
        );
        handoff_gv100_recovery_at_removal_with_hooks(
            61,
            Some(saved_p0_b),
            Some(pending_volt_b),
            test_module_put,
        );
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 2);
        // Unverifiable UUID, zero gen, non-GV100 boot0, and superseded gen are rejected.
        for (u, b, g) in [
            (None, boot0, 62u64),
            (Some([0u8; 16]), boot0, 62),
            (Some(uuid_a), boot0, 0),
            (Some(uuid_a), 0x1320_00a1, 62),
            (Some(uuid_a), 0xbadf_5040, 62),
            (Some(uuid_a), boot0, 59),
        ] {
            assert!(!retire_waiting_gv100_recovery_after_verified_reset_with_hooks(
                u,
                b,
                g,
                test_module_put,
            ));
        }
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 2);
        assert!(waiting_for_uuid(uuid_a));
        assert!(waiting_for_uuid(uuid_b));
        // Verified cold reset of uuid_a retires ONLY uuid_a and leaves uuid_b intact.
        assert!(retire_waiting_gv100_recovery_after_verified_reset_with_hooks(
            Some(uuid_a),
            boot0,
            62,
            test_module_put,
        ));
        assert!(!waiting_for_uuid(uuid_a));
        assert!(waiting_for_uuid(uuid_b));
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 1);
        // Clean up uuid_b via normal claim + handoff.
        let (b_p0, b_volt, b_ok) = claim_retained_gv100_recovery_on_probe(Some(uuid_b), boot0, 63);
        assert!(b_ok);
        assert_eq!(b_p0, Some(saved_p0_b));
        assert_eq!(b_volt, Some(pending_volt_b));
        handoff_gv100_recovery_at_removal_with_hooks(63, None, None, test_module_put);
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 0);

        // 6d) Same-binding UUID resolution after a verified reset retires the matching
        //     waiting payload before either runtime reservation or PMU retry can import it.
        assert_eq!(
            reserve_gv100_recovery_slot_with_hooks(
                uuid_a,
                boot0,
                70,
                test_module_get,
                test_module_put,
            ),
            (true, None, None)
        );
        handoff_gv100_recovery_at_removal_with_hooks(
            70,
            Some(saved_p0_a),
            Some(pending_volt_a),
            test_module_put,
        );
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 1);
        assert!(retire_waiting_after_late_uuid_if_verified_reset(
            true,
            false,
            Some(uuid_a),
            boot0,
            71,
            test_module_put,
        ));
        assert!(!fixture_waiting_gv100_recovery(uuid_a), "verified-reset reservation must retire the superseded waiting record");
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 0, "verified-reset retirement must release the old record pin");
        assert_eq!(
            reserve_gv100_recovery_slot_with_hooks(
                uuid_a,
                boot0,
                71,
                test_module_get,
                test_module_put,
            ),
            (true, None, None),
            "verified-reset reservation must not import the superseded payload"
        );
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 1, "fresh reservation must balance the retired pin");
        handoff_gv100_recovery_at_removal_with_hooks(71, None, None, test_module_put);
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 0);

        // PMU retry uses the same pre-import retirement rule, then observes no claimable slot.
        assert_eq!(
            reserve_gv100_recovery_slot_with_hooks(
                uuid_a,
                boot0,
                72,
                test_module_get,
                test_module_put,
            ),
            (true, None, None)
        );
        handoff_gv100_recovery_at_removal_with_hooks(
            72,
            Some(saved_p0_a),
            Some(pending_volt_a),
            test_module_put,
        );
        assert!(retire_waiting_after_late_uuid_if_verified_reset(
            true,
            false,
            Some(uuid_a),
            boot0,
            73,
            test_module_put,
        ));
        assert_eq!(
            claim_retained_gv100_recovery_on_probe(Some(uuid_a), boot0, 73),
            (None, None, false),
            "verified-reset PMU retry must not import the superseded payload"
        );
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 0, "PMU retry retirement must release exactly one old pin");

        // Without verified-reset evidence, legitimate waiting recovery remains claimable.
        assert_eq!(
            reserve_gv100_recovery_slot_with_hooks(
                uuid_a,
                boot0,
                74,
                test_module_get,
                test_module_put,
            ),
            (true, None, None)
        );
        handoff_gv100_recovery_at_removal_with_hooks(
            74,
            Some(saved_p0_a),
            Some(pending_volt_a),
            test_module_put,
        );
        assert!(!retire_waiting_after_late_uuid_if_verified_reset(
            false,
            false,
            Some(uuid_a),
            boot0,
            75,
            test_module_put,
        ));
        let (unverified_p0, unverified_volt, unverified_claimed) =
            claim_retained_gv100_recovery_on_probe(Some(uuid_a), boot0, 75);
        assert!(unverified_claimed, "unverified reset must preserve legitimate recovery import");
        assert_eq!(unverified_p0, Some(saved_p0_a));
        assert_eq!(unverified_volt, Some(pending_volt_a));
        handoff_gv100_recovery_at_removal_with_hooks(75, None, None, test_module_put);
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 0);

        // Late resolution for one die cannot retire a different die's waiting record.
        assert_eq!(
            reserve_gv100_recovery_slot_with_hooks(
                uuid_b,
                boot0,
                76,
                test_module_get,
                test_module_put,
            ),
            (true, None, None)
        );
        handoff_gv100_recovery_at_removal_with_hooks(76, Some(saved_p0_b), None, test_module_put);
        assert!(!retire_waiting_after_late_uuid_if_verified_reset(
            true,
            false,
            Some(uuid_a),
            boot0,
            77,
            test_module_put,
        ));
        assert!(fixture_waiting_gv100_recovery(uuid_b), "verified reset for another die must leave its record untouched");
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 1, "unrelated waiting record must retain its module pin");
        let (_, _, unrelated_claimed) = claim_retained_gv100_recovery_on_probe(Some(uuid_b), boot0, 77);
        assert!(unrelated_claimed);
        handoff_gv100_recovery_at_removal_with_hooks(77, None, None, test_module_put);
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 0);

        // 7) Full 32-slot recovery table holds 32 pins, rejects a 33rd unique UUID without
        //    leaking a pin, and releases all 32 pins on clean handoff.
        for i in 0u8..32 {
            let mut slot_uuid = uuid_a;
            slot_uuid[15] = i + 1;
            assert_eq!(
                reserve_gv100_recovery_slot_with_hooks(
                    slot_uuid,
                    boot0,
                    100 + u64::from(i),
                    test_module_get,
                    test_module_put,
                ),
                (true, None, None)
            );
        }
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 32);
        let mut overflow_uuid = uuid_a;
        overflow_uuid[15] = 33;
        assert_eq!(
            reserve_gv100_recovery_slot_with_hooks(
                overflow_uuid,
                boot0,
                200,
                test_module_get,
                test_module_put,
            ),
            (false, None, None)
        );
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 32);
        for i in 0u8..32 {
            handoff_gv100_recovery_at_removal_with_hooks(
                100 + u64::from(i),
                None,
                None,
                test_module_put,
            );
        }
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 0);
        assert!(!has_any_waiting_gv100_recovery());
    }
    #[test]
    fn runtime_suspend_accounts_for_parked_worker_internal_lease() {
        let pm = PmState::new();
        let suspend = |refs, runtime_was_active, worker_parked| {
            effective_runtime_suspend_refs(refs, worker_parked)
                .and_then(|refs| pm.runtime_suspend(refs, runtime_was_active))
        };
        // No reference at all is an accounting error, with or without a parked worker.
        assert_eq!(suspend(0, true, true), Err(-22));
        assert_eq!(suspend(0, false, false), Err(-22));
        // The owner's own reference is never discounted.
        assert_eq!(effective_runtime_suspend_refs(1, true), Ok(1));
        // Without a runtime worker, refs == 2 means an external lease -> -EAGAIN (-11).
        assert_eq!(suspend(2, false, false), Err(-11));
        // A worker that starts, or stopped and is not joined yet, holds no lease to discount:
        // the second reference is an external lease.
        assert_eq!(suspend(2, true, false), Err(-11));
        // Owner (1) + parked worker (1) + live external lease, or the register guard that the
        // GV100 worker parks with (1) = refs 3 -> -EAGAIN (-11).
        assert_eq!(suspend(3, true, true), Err(-11));
        // Owner (1) + parked runtime worker internal GpuLease (1) = refs 2 -> Perform.
        assert_eq!(suspend(2, true, true), Ok(RuntimeSuspendDecision::Perform));
        assert_eq!(
            pm.runtime_resume(),
            RuntimeResumeDecision::Perform {
                restart_runtime: true
            }
        );
    }

    #[test]
    fn gp104_recovery_survives_halt_timeout_removal_and_rebind() {
        let _table = gp104_recovery_table();
        static TEST_GP104_PINS: AtomicU32 = AtomicU32::new(0);
        fn pin_get() -> bool {
            TEST_GP104_PINS.fetch_add(1, Ordering::AcqRel);
            true
        }
        fn pin_put() {
            let prev = TEST_GP104_PINS.fetch_sub(1, Ordering::AcqRel);
            assert!(prev > 0, "unbalanced GP104 module pin put");
        }

        let uuid_a = [0x42u8; 16];
        let uuid_b = [0x99u8; 16];
        let boot0 = 0x1340_00a1;

        let mut timed_out_sec2 = nv_rs_core::gpu::gp106_sec2_run::State::new();
        timed_out_sec2.submitted = true;
        timed_out_sec2.resources.running = true;
        timed_out_sec2.resources.mapped = true;
        timed_out_sec2.resources.pinned = true;
        timed_out_sec2.resources.space = true;
        timed_out_sec2.resources.instance = true;
        timed_out_sec2.saved_irq = Some(0x200);

        let mut rec = Gp104PmuI2cRecovery::default();
        rec.set_sec2_state(Some(&timed_out_sec2));
        rec.sec2_root = 0x1_ffe0_0000;
        rec.set_wpr_obligation(true);
        rec.set_pramin_restore(Some(0x0010_0000));

        let (ok, prev) =
            reserve_gp104_recovery_slot_with_hooks(uuid_a, boot0, 1, pin_get, pin_put);
        assert!(ok && prev.is_none());
        assert_eq!(TEST_GP104_PINS.load(Ordering::Acquire), 1);

        // Simulate PCI removal while SEC2 halt timeout + PRAMIN restore remain unresolved.
        handoff_gp104_recovery_at_removal_with_hooks(1, rec, pin_put);
        assert!(has_any_waiting_gp104_recovery());
        assert_eq!(TEST_GP104_PINS.load(Ordering::Acquire), 1);

        // Another card (uuid_b) cannot claim uuid_a's unresolved state.
        assert!(claim_retained_gp104_recovery_on_probe(Some(uuid_b), boot0, 2).is_none());

        // Rebind of uuid_a claims the exact retained SEC2 + PRAMIN + WPR recovery state.
        let claimed = claim_retained_gp104_recovery_on_probe(Some(uuid_a), boot0, 3).unwrap();
        let decoded = claimed.sec2_state().unwrap();
        assert_eq!(decoded.submitted, timed_out_sec2.submitted);
        assert_eq!(decoded.resources, timed_out_sec2.resources);
        assert_eq!(decoded.saved_irq, timed_out_sec2.saved_irq);
        assert_eq!(decoded.irq_restored, timed_out_sec2.irq_restored);
        assert_eq!(claimed.sec2_root, 0x1_ffe0_0000);
        assert!(claimed.wpr_unresolved());
        assert!(claimed.wpr_owned());
        assert_eq!(claimed.pramin_restore(), Some(0x0010_0000));
        assert!(!has_any_waiting_gp104_recovery());

        // Once reconciled cleanly, removal frees the slot and drops the module pin.
        handoff_gp104_recovery_at_removal_with_hooks(3, Gp104PmuI2cRecovery::default(), pin_put);
        assert_eq!(TEST_GP104_PINS.load(Ordering::Acquire), 0);

        // Verified hardware cold reset retires waiting GP104 recovery cleanly.
        let (ok, prev) =
            reserve_gp104_recovery_slot_with_hooks(uuid_a, boot0, 4, pin_get, pin_put);
        assert!(ok && prev.is_none());
        handoff_gp104_recovery_at_removal_with_hooks(4, rec, pin_put);
        assert!(retire_waiting_gp104_recovery_after_verified_reset_with_hooks(
            Some(uuid_a),
            boot0,
            5,
            pin_put,
        ));
        assert_eq!(TEST_GP104_PINS.load(Ordering::Acquire), 0);
        assert!(!has_any_waiting_gp104_recovery());
    }

    #[test]
    fn gp104_open_claim_or_defer_decides_from_one_same_die_view() {
        let _table = gp104_recovery_table();
        static PINS: AtomicU32 = AtomicU32::new(0);
        fn pin_get() -> bool {
            PINS.fetch_add(1, Ordering::AcqRel);
            true
        }
        fn pin_put() {
            let prev = PINS.fetch_sub(1, Ordering::AcqRel);
            assert!(prev > 0, "unbalanced GP104 same-die view pin put");
        }

        let uuid = [0x6du8; 16];
        let boot0 = 0x1360_00a1;
        let mut rec = Gp104PmuI2cRecovery::default();
        rec.set_pramin_restore(Some(0x0010_0000));

        // A waiting same-die record is claimed atomically for the successor.
        let (ok, prev) =
            reserve_gp104_recovery_slot_with_hooks(uuid, boot0, 1, pin_get, pin_put);
        assert!(ok && prev.is_none());
        handoff_gp104_recovery_at_removal_with_hooks(1, rec, pin_put);
        let claimed = claim_or_defer_same_die_gp104_recovery(uuid, boot0, 2)
            .unwrap()
            .expect("waiting same-die record must be claimed");
        assert_eq!(claimed.pramin_restore(), Some(0x0010_0000));
        assert!(!has_any_waiting_gp104_recovery());
        handoff_gp104_recovery_at_removal_with_hooks(2, Gp104PmuI2cRecovery::default(), pin_put);
        assert_eq!(PINS.load(Ordering::Acquire), 0);

        // A still-reserved same-die owner defers instead of claiming.
        let (ok, prev) =
            reserve_gp104_recovery_slot_with_hooks(uuid, boot0, 3, pin_get, pin_put);
        assert!(ok && prev.is_none());
        assert_eq!(
            claim_or_defer_same_die_gp104_recovery(uuid, boot0, 4).err(),
            Some(-16)
        );
        handoff_gp104_recovery_at_removal_with_hooks(3, Gp104PmuI2cRecovery::default(), pin_put);
        assert_eq!(PINS.load(Ordering::Acquire), 0);

        // A waiting record for another die is neither deferred nor claimed.
        let other_uuid = [0x7eu8; 16];
        let (ok, prev) =
            reserve_gp104_recovery_slot_with_hooks(other_uuid, boot0, 5, pin_get, pin_put);
        assert!(ok && prev.is_none());
        handoff_gp104_recovery_at_removal_with_hooks(5, rec, pin_put);
        assert!(claim_or_defer_same_die_gp104_recovery(uuid, boot0, 6)
            .unwrap()
            .is_none());
        let other_claimed = claim_or_defer_same_die_gp104_recovery(other_uuid, boot0, 7)
            .unwrap()
            .expect("waiting record for another die must be claimable by its own die");
        assert_eq!(other_claimed.pramin_restore(), Some(0x0010_0000));
        handoff_gp104_recovery_at_removal_with_hooks(7, Gp104PmuI2cRecovery::default(), pin_put);
        assert_eq!(PINS.load(Ordering::Acquire), 0);
    }

    #[test]
    fn gp104_verified_reset_view_decides_retire_defer_and_reserve_atomically() {
        let _table = gp104_recovery_table();
        static PINS: AtomicU32 = AtomicU32::new(0);
        fn pin_get() -> bool {
            PINS.fetch_add(1, Ordering::AcqRel);
            true
        }
        fn pin_put() {
            let prev = PINS.fetch_sub(1, Ordering::AcqRel);
            assert!(prev > 0, "unbalanced GP104 verified-reset pin put");
        }

        let uuid = [0xa7u8; 16];
        let boot0 = 0x1360_00a1;
        let mut rec = Gp104PmuI2cRecovery::default();
        rec.set_pramin_restore(Some(0x0010_0000));

        // A waiting record with a posted baseline is retired atomically.
        let (ok, prev) =
            reserve_gp104_recovery_slot_with_hooks(uuid, boot0, 1, pin_get, pin_put);
        assert!(ok && prev.is_none());
        handoff_gp104_recovery_at_removal_with_hooks(1, rec, pin_put);
        let view = gp104_verified_reset_view_with_hooks(Some(uuid), boot0, 2, pin_put);
        assert!(view.retired);
        assert!(!view.requires_reset_evidence);
        assert!(!view.other_reserved);
        assert_eq!(PINS.load(Ordering::Acquire), 0);
        assert!(!has_any_waiting_gp104_recovery());

        // A waiting record lacking reset evidence is kept for cleanup.
        let mut unproven = rec;
        unproven.set_reset_evidence_required(true);
        let (ok, prev) =
            reserve_gp104_recovery_slot_with_hooks(uuid, boot0, 3, pin_get, pin_put);
        assert!(ok && prev.is_none());
        handoff_gp104_recovery_at_removal_with_hooks(3, unproven, pin_put);
        let view = gp104_verified_reset_view_with_hooks(Some(uuid), boot0, 4, pin_put);
        assert!(!view.retired);
        assert!(view.requires_reset_evidence);
        assert!(!view.other_reserved);
        assert!(has_any_waiting_gp104_recovery());
        assert_eq!(PINS.load(Ordering::Acquire), 1);
        // Reclaim and clear the unproven record before the reservation case.
        let (ok, prev) =
            reserve_gp104_recovery_slot_with_hooks(uuid, boot0, 5, pin_get, pin_put);
        assert!(ok && prev.is_some());
        handoff_gp104_recovery_at_removal_with_hooks(5, Gp104PmuI2cRecovery::default(), pin_put);
        assert_eq!(PINS.load(Ordering::Acquire), 0);

        // A still-reserved record from another owner is observed as busy in
        // the same locked view, not retired or treated as waiting.
        let (ok, prev) =
            reserve_gp104_recovery_slot_with_hooks(uuid, boot0, 6, pin_get, pin_put);
        assert!(ok && prev.is_none());
        {
            let _guard = Gp104RetentionGuard::lock();
            // SAFETY: test holds the retention lock while updating the slot.
            let slots = unsafe { &mut *RETAINED_GP104_RECOVERY.0.get() };
            let slot = slots
                .iter_mut()
                .find(|slot| slot.occupied && slot.owner_gen == 6)
                .unwrap();
            rec.write_into_slot(&mut slot.recovery);
        }
        let view = gp104_verified_reset_view_with_hooks(Some(uuid), boot0, 7, pin_put);
        assert!(!view.retired);
        assert!(!view.requires_reset_evidence);
        assert!(view.other_reserved);
        assert_eq!(PINS.load(Ordering::Acquire), 1);
        handoff_gp104_recovery_at_removal_with_hooks(6, Gp104PmuI2cRecovery::default(), pin_put);
        assert_eq!(PINS.load(Ordering::Acquire), 0);
    }

    #[test]
    fn pmu_i2c_recovery_slot_accepts_gp104_and_gp106_boot0_only() {
        let _table = gp104_recovery_table();
        static PINS: AtomicU32 = AtomicU32::new(0);
        fn pin_get() -> bool {
            PINS.fetch_add(1, Ordering::AcqRel);
            true
        }
        fn pin_put() {
            let prev = PINS.fetch_sub(1, Ordering::AcqRel);
            assert!(prev > 0, "unbalanced PMU I2C module pin put");
        }

        // GP104 (0x134) and GP106 (0x136) share the LS PMU I2C recovery slots.
        for boot0 in [0x1340_00a1u32, 0x1360_00a1] {
            let (ok, prev) =
                reserve_gp104_recovery_slot_with_hooks([0x5a; 16], boot0, 1, pin_get, pin_put);
            assert!(ok && prev.is_none(), "{boot0:#x}");
            handoff_gp104_recovery_at_removal_with_hooks(1, Gp104PmuI2cRecovery::default(), pin_put);
            assert_eq!(PINS.load(Ordering::Acquire), 0);
        }
        // Every other Pascal/Maxwell chip field keeps the slot closed.
        for boot0 in [0x1300_00a1u32, 0x1320_00a1, 0x1370_00a1, 0x1280_00a1, u32::MAX] {
            let (ok, prev) =
                reserve_gp104_recovery_slot_with_hooks([0x5a; 16], boot0, 2, pin_get, pin_put);
            assert!(!ok && prev.is_none(), "{boot0:#x}");
        }
        assert_eq!(PINS.load(Ordering::Acquire), 0);
    }

    #[test]
    fn gp100_replacements_keep_independent_baselines_at_the_same_bdf() {
        let id = PciIdentity { domain: 0, bus: 0x3b, slot: 1, function: 0, is_virtfn: false };
        let (dsn, boot0, baseline) = (0x1234_5678_9abc_def0, 0x1320_00a1, 0x0001_3c01);
        assert!(reserve_gp100_baseline_slot(id, dsn, boot0));
        assert!(retain_gp100_baseline_for_identity(id, dsn, boot0, baseline));
        for (changed_dsn, changed_boot0) in [(dsn + 1, boot0), (dsn, boot0 + 1)] {
            assert_eq!(load_retained_gp100_baseline_verified(id, changed_dsn, changed_boot0), Ok(0));
            assert!(reserve_gp100_baseline_slot(id, changed_dsn, changed_boot0));
            assert!(retain_gp100_baseline_for_identity(id, changed_dsn, changed_boot0, baseline + 1));
            assert_eq!(load_retained_gp100_baseline_verified(id, changed_dsn, changed_boot0), Ok(baseline + 1));
            assert_eq!(load_retained_gp100_baseline_verified(id, dsn, boot0), Ok(baseline));
        }
        clear_retained_gp100_baseline(id, dsn + 1, boot0);
        clear_retained_gp100_baseline(id, dsn, boot0 + 1);
        assert_eq!(load_retained_gp100_baseline_verified(id, dsn, boot0), Ok(baseline));
        clear_retained_gp100_baseline(id, dsn, boot0);
    }

    #[test]
    fn gp100_reprobe_retries_unavailable_dsn_before_importing_baseline() {
        let id = PciIdentity { domain: 0, bus: 0x3b, slot: 0, function: 0, is_virtfn: false };
        let (dsn, boot0, baseline) = (0x1234_5678_9abc_def0, 0x1320_00a1, 0x0001_3c01);
        assert!(retain_gp100_baseline_for_identity(id, dsn, boot0, baseline));
        for invalid in [0, u64::MAX, 0xffff_ffff_9abc_def0, 0x1234_5678_ffff_ffff] {
            assert_eq!(normalize_dsn(invalid), 0);
            assert_eq!(load_retained_gp100_baseline_verified(id, invalid, boot0), Err(-11));
            assert_eq!(load_retained_gp100_baseline_verified(id, dsn, boot0), Ok(baseline));
        }
        assert_eq!(load_retained_gp100_baseline_verified(id, dsn + 1, boot0), Ok(0));
        assert_eq!(load_retained_gp100_baseline_verified(id, dsn, boot0), Ok(baseline));
        clear_retained_gp100_baseline(id, dsn, boot0);
    }

    #[test]
    fn retained_legacy_pcie_restore_pins_module_and_preserves_unverified_identity() {
        let _legacy_pcie = legacy_pcie_restore_table();
        static PINS: AtomicU32 = AtomicU32::new(0);
        fn pin_get() -> bool {
            PINS.fetch_add(1, Ordering::AcqRel);
            true
        }
        fn pin_put() {
            let prev = PINS.fetch_sub(1, Ordering::AcqRel);
            assert!(prev > 0, "unbalanced legacy PCIe restore module pin put");
        }
        fn pin_get_fail() -> bool {
            false
        }

        let id = PciIdentity {
            domain: 0,
            bus: 0x42,
            slot: 0,
            function: 0,
            is_virtfn: false,
        };
        let dsn = 0x1122_3344_5566_7788u64;
        let uuid_a = [0x11u8; 16];
        let uuid_b = [0x22u8; 16];
        let boot0 = 0x1340_00a1u32;
        let id_dsn = LegacyPcieIdentity {
            dsn,
            silicon_uuid: [0u8; 16],
            boot0,
        };
        let id_none = LegacyPcieIdentity {
            dsn: 0,
            silicon_uuid: [0u8; 16],
            boot0,
        };
        let id_vfio_a = LegacyPcieIdentity {
            dsn: 0,
            silicon_uuid: uuid_a,
            boot0,
        };
        let id_vfio_b = LegacyPcieIdentity {
            dsn: 0,
            silicon_uuid: uuid_b,
            boot0,
        };
        let pending = nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore {
            xp_dl_mgr_0: Some(0x0064_0003),
            xve_priv_xv_0: Some(0x0000_0180),
            xve_aspm: Some(0x3),
            recovery_retrain_to: Some(nv_rs_core::gpu::pcie_bif::PcieSpeed::Gen1),
            ..EMPTY_PENDING_LEGACY_PCIE
        };

        // Unverifiable identity (dsn == 0 && silicon_uuid == 0) is refused BEFORE mutation so
        // it can never pin an unadoptable slot.
        assert_eq!(
            reserve_legacy_pcie_slot_with_hooks(id, id_none, 1, pin_get, pin_put),
            ReserveLegacyPcieSlot::Skipped
        );
        assert_eq!(PINS.load(Ordering::Acquire), 0);

        // Pre-mutation reservation succeeds for both DSN-bearing and DSN-less silicon-UUID GPUs.
        assert_eq!(
            reserve_legacy_pcie_slot_with_hooks(id, id_vfio_a, 1, pin_get, pin_put),
            ReserveLegacyPcieSlot::Reserved
        );
        assert_eq!(PINS.load(Ordering::Acquire), 1);
        release_unused_legacy_pcie_slot_with_hooks(id, 1, pin_put);
        assert_eq!(PINS.load(Ordering::Acquire), 0);
        assert_eq!(
            reserve_legacy_pcie_slot_with_hooks(id, id_dsn, 2, pin_get_fail, pin_put),
            ReserveLegacyPcieSlot::Skipped
        );
        assert_eq!(PINS.load(Ordering::Acquire), 0);
        assert_eq!(
            reserve_legacy_pcie_slot_with_hooks(id, id_dsn, 2, pin_get, pin_put),
            ReserveLegacyPcieSlot::Reserved
        );
        assert_eq!(PINS.load(Ordering::Acquire), 1);
        release_unused_legacy_pcie_slot_with_hooks(id, 2, pin_put);
        assert_eq!(PINS.load(Ordering::Acquire), 0);

        // Failed module pin refuses retention.
        assert!(!retain_legacy_pcie_restore_with_hooks(
            id,
            id_dsn,
            3,
            true,
            &pending,
            pin_get_fail,
            pin_put,
        ));
        assert_eq!(PINS.load(Ordering::Acquire), 0);

        // Retaining with handoff=true acquires one pin and leaves slot waiting (owner_gen=0).
        assert!(retain_legacy_pcie_restore_with_hooks(
            id, id_dsn, 3, true, &pending, pin_get, pin_put,
        ));
        assert_eq!(PINS.load(Ordering::Acquire), 1);

        // Re-probe with unreadable identity (`id_none`) must NOT discard the slot, must NOT leak
        // the saved baseline, and must report `UnverifiedIdentity`.
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id,
                id_none,
                UpstreamPortProbe::Absent,
                4,
                pin_get,
                pin_put,
            ),
            RetainedLegacyPcieLoad::UnverifiedIdentity
        );
        assert_eq!(PINS.load(Ordering::Acquire), 1);

        // Late revalidation after a transient probe read failure latches the verified DSN
        // and claims owner_gen=4.
        let late_dsn = AtomicU64::new(0);
        let late_uuid = UnsafeCell::new([0u8; 16]);
        let late_pending = UnsafeCell::new(EMPTY_PENDING_LEGACY_PCIE);
        let late_unverified = AtomicBool::new(true);
        assert_eq!(
            revalidate_legacy_pcie_identity_with_hooks(
                id,
                id_none,
                UpstreamPortProbe::Absent,
                4,
                &late_dsn,
                &late_uuid,
                &late_pending,
                &late_unverified,
                pin_get,
                pin_put,
            ),
            LegacyPcieIdentityCheck::UnverifiedEndpoint
        );
        assert!(late_unverified.load(Ordering::Acquire));
        assert_eq!(
            revalidate_legacy_pcie_identity_with_hooks(
                id,
                id_dsn,
                UpstreamPortProbe::Absent,
                4,
                &late_dsn,
                &late_uuid,
                &late_pending,
                &late_unverified,
                pin_get,
                pin_put,
            ),
            LegacyPcieIdentityCheck::Verified
        );
        assert_eq!(late_dsn.load(Ordering::Acquire), dsn);
        assert!(!late_unverified.load(Ordering::Acquire));
        // SAFETY: Test owns `late_pending` exclusively after revalidation returns.
        assert_eq!(unsafe { *late_pending.get() }, pending);
        assert_eq!(PINS.load(Ordering::Acquire), 1);

        // Superseded owner_gen=3 cannot steal, overwrite, or clear owner_gen=4's claimed slot!
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id,
                id_dsn,
                UpstreamPortProbe::Absent,
                3,
                pin_get,
                pin_put,
            ),
            RetainedLegacyPcieLoad::UnverifiedIdentity
        );
        assert!(!retain_legacy_pcie_restore_with_hooks(
            id, id_dsn, 3, true, &pending, pin_get, pin_put,
        ));
        clear_retained_legacy_pcie_restore_with_hooks(id, 3, pin_put);
        assert_eq!(PINS.load(Ordering::Acquire), 1);

        // Owner_gen=4 publishes partial progress and hands off; owner_gen=5 adopts & clears it.
        let partial = nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore {
            xve_priv_xv_0: pending.xve_priv_xv_0,
            ..EMPTY_PENDING_LEGACY_PCIE
        };
        assert!(retain_legacy_pcie_restore_with_hooks(
            id, id_dsn, 4, true, &partial, pin_get, pin_put,
        ));
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id,
                id_dsn,
                UpstreamPortProbe::Absent,
                5,
                pin_get,
                pin_put,
            ),
            RetainedLegacyPcieLoad::Verified(partial)
        );
        clear_retained_legacy_pcie_restore_with_hooks(id, 5, pin_put);
        assert_eq!(PINS.load(Ordering::Acquire), 0);

        // DSN-less VFIO GPU with silicon fuse UUID: survives remove/reprobe for the SAME die,
        // refuses unverifiable probe, and retires cleanly on a DIFFERENT die's silicon UUID
        // after handoff.
        assert!(retain_legacy_pcie_restore_with_hooks(
            id, id_vfio_a, 6, true, &pending, pin_get, pin_put,
        ));
        assert_eq!(PINS.load(Ordering::Acquire), 1);
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id,
                id_none,
                UpstreamPortProbe::Absent,
                7,
                pin_get,
                pin_put,
            ),
            RetainedLegacyPcieLoad::UnverifiedIdentity
        );
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id,
                id_vfio_a,
                UpstreamPortProbe::Absent,
                7,
                pin_get,
                pin_put,
            ),
            RetainedLegacyPcieLoad::Verified(pending)
        );
        assert_eq!(PINS.load(Ordering::Acquire), 1);
        assert!(retain_legacy_pcie_restore_with_hooks(
            id, id_vfio_a, 7, true, &pending, pin_get, pin_put,
        ));
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id,
                id_vfio_b,
                UpstreamPortProbe::Absent,
                8,
                pin_get,
                pin_put,
            ),
            RetainedLegacyPcieLoad::None
        );
        assert_eq!(PINS.load(Ordering::Acquire), 0);

        // Verified different GPU (different nonzero DSN) retires the slot and releases its pin.
        assert!(retain_legacy_pcie_restore_with_hooks(
            id, id_dsn, 9, true, &pending, pin_get, pin_put,
        ));
        assert_eq!(PINS.load(Ordering::Acquire), 1);
        let replaced = load_retained_legacy_pcie_restore_verified_with_hooks(
            id,
            LegacyPcieIdentity {
                dsn: dsn ^ 1,
                silicon_uuid: [0u8; 16],
                boot0,
            },
            UpstreamPortProbe::Absent,
            10,
            pin_get,
            pin_put,
        );
        assert_eq!(replaced, RetainedLegacyPcieLoad::None);
        assert_eq!(PINS.load(Ordering::Acquire), 0);

        // Verified different chip (`boot0` mismatch) retires the slot even when the replacement
        // has `dsn == 0` and an unreadable silicon fuse UUID (must not stall as UnverifiedIdentity).
        assert!(retain_legacy_pcie_restore_with_hooks(
            id, id_vfio_a, 11, true, &pending, pin_get, pin_put,
        ));
        assert_eq!(PINS.load(Ordering::Acquire), 1);
        let diff_chip = load_retained_legacy_pcie_restore_verified_with_hooks(
            id,
            LegacyPcieIdentity {
                dsn: 0,
                silicon_uuid: [0u8; 16],
                boot0: 0x1360_00a1,
            },
            UpstreamPortProbe::Absent,
            12,
            pin_get,
            pin_put,
        );
        assert_eq!(diff_chip, RetainedLegacyPcieLoad::None);
        assert_eq!(PINS.load(Ordering::Acquire), 0);

        // Same GPU returning at a DIFFERENT BDF recovers its retained endpoint baseline by
        // verified identity (DSN or silicon UUID), preserves owner-gen fencing while live, and
        // releases the module pin when cleared at the new BDF.
        let id_other_bdf = PciIdentity {
            domain: 0,
            bus: 0x05,
            slot: 0x00,
            function: 0,
            is_virtfn: false,
        };
        assert!(retain_legacy_pcie_restore_with_hooks(
            id, id_vfio_a, 120, true, &pending, pin_get, pin_put,
        ));
        assert_eq!(PINS.load(Ordering::Acquire), 1);
        assert!(has_any_retained_legacy_pcie_slot());
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id_other_bdf,
                id_vfio_a,
                UpstreamPortProbe::Absent,
                121,
                pin_get,
                pin_put,
            ),
            RetainedLegacyPcieLoad::Verified(pending)
        );
        // While live under owner_gen=121 at id_other_bdf, another binding cannot steal it.
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id,
                id_vfio_a,
                UpstreamPortProbe::Absent,
                122,
                pin_get,
                pin_put,
            ),
            RetainedLegacyPcieLoad::UnverifiedIdentity
        );
        clear_retained_legacy_pcie_restore_with_hooks(id_other_bdf, 121, pin_put);
        assert_eq!(PINS.load(Ordering::Acquire), 0);
        assert!(!has_any_retained_legacy_pcie_slot());

        // Replacement GPU under the same upstream bridge must retire the old endpoint's BAR0
        // baselines while preserving the still-installed bridge's pending restoration and
        // module pin across re-probe and removal handoff (even for a DSN-less replacement).
        // A transient bridge DSN read failure (`ReadFailed`) must preserve the slot instead of
        // retiring it.
        let bridge_port = nv_rs_core::gpu::pcie_bif::UpstreamPortId {
            bdf_key: 0x0000_0001_0000,
            vid_did: 0x8086_2030,
            dsn: 0,
        };
        let other_bridge_port = nv_rs_core::gpu::pcie_bif::UpstreamPortId {
            bdf_key: 0x0000_0002_0000,
            vid_did: 0x8086_2031,
            dsn: 0,
        };
        let endpoint_and_bridge = nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore {
            xp_dl_mgr_0: Some(0x1111_2222),
            xve_lcs2: Some(0x0000_0001),
            upstream_tls: Some(1),
            upstream_port: Some(bridge_port),
            ..EMPTY_PENDING_LEGACY_PCIE
        };
        let bridge_only = endpoint_and_bridge.upstream_only();
        assert!(bridge_only.is_upstream_only());
        assert!(retain_legacy_pcie_restore_with_hooks(
            id,
            id_vfio_a,
            13,
            true,
            &endpoint_and_bridge,
            pin_get,
            pin_put,
        ));
        assert_eq!(PINS.load(Ordering::Acquire), 1);
        let dsnless_replacement = LegacyPcieIdentity {
            dsn: 0,
            silicon_uuid: [0u8; 16],
            boot0: 0x1360_00a1,
        };
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id,
                dsnless_replacement,
                UpstreamPortProbe::ReadFailed {
                    bdf_key: Some(bridge_port.bdf_key),
                },
                14,
                pin_get,
                pin_put,
            ),
            RetainedLegacyPcieLoad::UnverifiedBridge
        );
        assert_eq!(PINS.load(Ordering::Acquire), 1);
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id,
                dsnless_replacement,
                UpstreamPortProbe::Verified(bridge_port),
                14,
                pin_get,
                pin_put,
            ),
            RetainedLegacyPcieLoad::Verified(bridge_only)
        );
        assert_eq!(PINS.load(Ordering::Acquire), 1);
        // If bridge restore still fails on removal of the DSN-less replacement, handoff keeps
        // the bridge-only obligation and module pin; a transient bridge identity read failure
        // must NOT retire it, and a probe under a different upstream bridge initializes cleanly
        // WITHOUT discarding `bridge_port`'s pending obligation until `bridge_port` is probed.
        assert!(retain_legacy_pcie_restore_with_hooks(
            id,
            dsnless_replacement,
            14,
            true,
            &bridge_only,
            pin_get,
            pin_put,
        ));
        assert_eq!(PINS.load(Ordering::Acquire), 1);
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id,
                id_dsn,
                UpstreamPortProbe::ReadFailed {
                    bdf_key: Some(bridge_port.bdf_key),
                },
                15,
                pin_get,
                pin_put,
            ),
            RetainedLegacyPcieLoad::UnverifiedBridge
        );
        assert_eq!(PINS.load(Ordering::Acquire), 1);
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id,
                id_dsn,
                UpstreamPortProbe::Verified(bridge_port),
                15,
                pin_get,
                pin_put,
            ),
            RetainedLegacyPcieLoad::Verified(bridge_only)
        );
        assert!(retain_legacy_pcie_restore_with_hooks(
            id,
            id_dsn,
            15,
            true,
            &bridge_only,
            pin_get,
            pin_put,
        ));
        assert_eq!(PINS.load(Ordering::Acquire), 1);
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id,
                id_dsn,
                UpstreamPortProbe::Verified(other_bridge_port),
                16,
                pin_get,
                pin_put,
            ),
            RetainedLegacyPcieLoad::None
        );
        // Unrelated bridge-only obligation remains pinned and is later recovered under `bridge_port`
        // (even at a different BDF).
        assert_eq!(PINS.load(Ordering::Acquire), 1);
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id_other_bdf,
                id_dsn,
                UpstreamPortProbe::Verified(bridge_port),
                160,
                pin_get,
                pin_put,
            ),
            RetainedLegacyPcieLoad::Verified(bridge_only)
        );
        clear_retained_legacy_pcie_restore_with_hooks(id_other_bdf, 160, pin_put);
        assert_eq!(PINS.load(Ordering::Acquire), 0);

        // Replacement GPU directly under a different upstream bridge retires the old endpoint
        // baselines while keeping `bridge_port`'s bridge-only obligation alive and unowned,
        // allowing the replacement GPU to initialize cleanly on `other_bridge_port`.
        assert!(retain_legacy_pcie_restore_with_hooks(
            id,
            id_vfio_a,
            17,
            true,
            &endpoint_and_bridge,
            pin_get,
            pin_put,
        ));
        assert_eq!(PINS.load(Ordering::Acquire), 1);
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id,
                dsnless_replacement,
                UpstreamPortProbe::Verified(other_bridge_port),
                18,
                pin_get,
                pin_put,
            ),
            RetainedLegacyPcieLoad::None
        );
        assert_eq!(PINS.load(Ordering::Acquire), 1);
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id_other_bdf,
                dsnless_replacement,
                UpstreamPortProbe::Verified(bridge_port),
                180,
                pin_get,
                pin_put,
            ),
            RetainedLegacyPcieLoad::Verified(bridge_only)
        );
        clear_retained_legacy_pcie_restore_with_hooks(id_other_bdf, 180, pin_put);
        assert_eq!(PINS.load(Ordering::Acquire), 0);

        // Original GPU re-probed under a verified different upstream bridge (even at another BDF)
        // splits `bridge_port` into a separate unowned bridge-only record so endpoint BAR0 recovery
        // proceeds immediately on the new link without discarding `bridge_port`'s obligation.
        let endpoint_only = nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore {
            xp_dl_mgr_0: endpoint_and_bridge.xp_dl_mgr_0,
            xve_lcs2: endpoint_and_bridge.xve_lcs2,
            ..EMPTY_PENDING_LEGACY_PCIE
        };
        assert!(retain_legacy_pcie_restore_with_hooks(
            id,
            id_vfio_a,
            19,
            true,
            &endpoint_and_bridge,
            pin_get,
            pin_put,
        ));
        assert_eq!(PINS.load(Ordering::Acquire), 1);
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id_other_bdf,
                id_vfio_a,
                UpstreamPortProbe::Verified(other_bridge_port),
                20,
                pin_get,
                pin_put,
            ),
            RetainedLegacyPcieLoad::Verified(endpoint_only)
        );
        assert_eq!(PINS.load(Ordering::Acquire), 2);
        clear_retained_legacy_pcie_restore_with_hooks(id_other_bdf, 20, pin_put);
        assert_eq!(PINS.load(Ordering::Acquire), 1);
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id,
                dsnless_replacement,
                UpstreamPortProbe::Verified(bridge_port),
                200,
                pin_get,
                pin_put,
            ),
            RetainedLegacyPcieLoad::Verified(bridge_only)
        );
        clear_retained_legacy_pcie_restore_with_hooks(id, 200, pin_put);
        assert_eq!(PINS.load(Ordering::Acquire), 0);

        // Same GPU re-probed when checked DSN read fails (`dsn == 0`) still matches via its
        // silicon UUID and preserves its pending endpoint rollback baselines.
        let id_both = LegacyPcieIdentity {
            dsn,
            silicon_uuid: [0x11; 16],
            boot0,
        };
        assert!(retain_legacy_pcie_restore_with_hooks(
            id,
            id_both,
            21,
            true,
            &pending,
            pin_get,
            pin_put,
        ));
        assert_eq!(PINS.load(Ordering::Acquire), 1);
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id,
                id_vfio_a,
                UpstreamPortProbe::Verified(bridge_port),
                22,
                pin_get,
                pin_put,
            ),
            RetainedLegacyPcieLoad::Verified(pending)
        );
        clear_retained_legacy_pcie_restore_with_hooks(id, 22, pin_put);
        assert_eq!(PINS.load(Ordering::Acquire), 0);

        // Unrelated bridge DSN read failure (different bridge BDF) does not block another GPU
        // when a detached bridge-only obligation exists for `bridge_port`.
        assert!(retain_legacy_pcie_restore_with_hooks(
            id,
            id_vfio_a,
            23,
            true,
            &bridge_only,
            pin_get,
            pin_put,
        ));
        assert_eq!(PINS.load(Ordering::Acquire), 1);
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id_other_bdf,
                id_vfio_b,
                UpstreamPortProbe::ReadFailed {
                    bdf_key: Some(other_bridge_port.bdf_key),
                },
                24,
                pin_get,
                pin_put,
            ),
            RetainedLegacyPcieLoad::None
        );
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id_other_bdf,
                id_vfio_b,
                UpstreamPortProbe::ReadFailed {
                    bdf_key: Some(bridge_port.bdf_key),
                },
                24,
                pin_get,
                pin_put,
            ),
            RetainedLegacyPcieLoad::UnverifiedBridge
        );
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id_other_bdf,
                id_vfio_b,
                UpstreamPortProbe::Verified(bridge_port),
                24,
                pin_get,
                pin_put,
            ),
            RetainedLegacyPcieLoad::Verified(bridge_only)
        );
        clear_retained_legacy_pcie_restore_with_hooks(id_other_bdf, 24, pin_put);
        assert_eq!(PINS.load(Ordering::Acquire), 0);

        // Successor GPU at a different endpoint BDF under verified `bridge_port` claims the
        // bridge obligation out of an unowned combined slot while preserving the absent GPU's
        // BAR0 work intact; reservation also refuses to steal an unowned nonempty slot.
        assert!(retain_legacy_pcie_restore_with_hooks(
            id,
            id_vfio_a,
            25,
            true,
            &endpoint_and_bridge,
            pin_get,
            pin_put,
        ));
        assert_eq!(PINS.load(Ordering::Acquire), 1);
        assert_eq!(
            reserve_legacy_pcie_slot_with_hooks(id_other_bdf, id_vfio_a, 26, pin_get, pin_put),
            ReserveLegacyPcieSlot::UnresolvedRecovery
        );
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id_other_bdf,
                id_vfio_b,
                UpstreamPortProbe::Verified(bridge_port),
                27,
                pin_get,
                pin_put,
            ),
            RetainedLegacyPcieLoad::Verified(bridge_only)
        );
        assert_eq!(PINS.load(Ordering::Acquire), 2);
        clear_retained_legacy_pcie_restore_with_hooks(id_other_bdf, 27, pin_put);
        assert_eq!(PINS.load(Ordering::Acquire), 1);
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id_other_bdf,
                id_vfio_a,
                UpstreamPortProbe::Verified(other_bridge_port),
                28,
                pin_get,
                pin_put,
            ),
            RetainedLegacyPcieLoad::Verified(endpoint_only)
        );
        clear_retained_legacy_pcie_restore_with_hooks(id_other_bdf, 28, pin_put);
        assert_eq!(PINS.load(Ordering::Acquire), 0);

        // Successor GPU with its own verified endpoint-only rollback probing under `bridge_port`
        // also adopts `bridge_port`'s pending rollback out of an unowned combined slot without
        // disturbing the absent GPU's BAR0 work or allocating an extra pin.
        assert!(retain_legacy_pcie_restore_with_hooks(
            id,
            id_vfio_a,
            29,
            true,
            &endpoint_and_bridge,
            pin_get,
            pin_put,
        ));
        assert!(retain_legacy_pcie_restore_with_hooks(
            id_other_bdf,
            id_vfio_b,
            30,
            true,
            &endpoint_only,
            pin_get,
            pin_put,
        ));
        assert_eq!(PINS.load(Ordering::Acquire), 2);
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id_other_bdf,
                id_vfio_b,
                UpstreamPortProbe::Verified(bridge_port),
                31,
                pin_get,
                pin_put,
            ),
            RetainedLegacyPcieLoad::Verified(endpoint_and_bridge)
        );
        assert_eq!(PINS.load(Ordering::Acquire), 2);
        clear_retained_legacy_pcie_restore_with_hooks(id_other_bdf, 31, pin_put);
        assert_eq!(PINS.load(Ordering::Acquire), 1);
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id,
                id_vfio_a,
                UpstreamPortProbe::Verified(other_bridge_port),
                32,
                pin_get,
                pin_put,
            ),
            RetainedLegacyPcieLoad::Verified(endpoint_only)
        );
        clear_retained_legacy_pcie_restore_with_hooks(id, 32, pin_put);
        assert_eq!(PINS.load(Ordering::Acquire), 0);

        // Pre-reserved split headroom ensures unrelated pinned records cannot block splitting
        // a combined slot when the original GPU moves away OR when a successor claims the port.
        assert!(retain_legacy_pcie_restore_with_hooks(
            id,
            id_vfio_a,
            40,
            true,
            &endpoint_and_bridge,
            pin_get,
            pin_put,
        ));
        let mut filler_count = 0usize;
        for i in 0..RETAINED_LEGACY_PCIE_SLOTS {
            let filler_bdf = PciIdentity {
                domain: 1,
                bus: (i + 1) as u8,
                slot: 0,
                function: 0,
                is_virtfn: false,
            };
            let mut filler_uuid = [0x77u8; 16];
            filler_uuid[15] = (i + 1) as u8;
            let filler_ident = LegacyPcieIdentity {
                dsn: 0x0001_0000_0000_0000 + (i as u64) + 1,
                silicon_uuid: filler_uuid,
                boot0,
            };
            if retain_legacy_pcie_restore_with_hooks(
                filler_bdf,
                filler_ident,
                100 + (i as u64),
                true,
                &endpoint_only,
                pin_get,
                pin_put,
            ) {
                filler_count += 1;
            } else {
                break;
            }
        }
        // Combined slot consumes 2 units of capacity (1 slot + 1 split headroom), so 62 single-
        // unit fillers fit and any further fresh reservation fails closed.
        assert_eq!(filler_count, RETAINED_LEGACY_PCIE_SLOTS - 2);
        assert_eq!(
            reserve_legacy_pcie_slot_with_hooks(id_other_bdf, id_vfio_b, 200, pin_get, pin_put),
            ReserveLegacyPcieSlot::Skipped
        );
        // Original GPU moving under `other_bridge_port` still splits its combined slot cleanly.
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id_other_bdf,
                id_vfio_a,
                UpstreamPortProbe::Verified(other_bridge_port),
                201,
                pin_get,
                pin_put,
            ),
            RetainedLegacyPcieLoad::Verified(endpoint_only)
        );
        clear_retained_legacy_pcie_restore_with_hooks(id_other_bdf, 201, pin_put);
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id_other_bdf,
                id_vfio_b,
                UpstreamPortProbe::Verified(bridge_port),
                202,
                pin_get,
                pin_put,
            ),
            RetainedLegacyPcieLoad::Verified(bridge_only)
        );
        clear_retained_legacy_pcie_restore_with_hooks(id_other_bdf, 202, pin_put);
        // Re-retain combined slot at full capacity and verify successor port split also succeeds.
        assert!(retain_legacy_pcie_restore_with_hooks(
            id,
            id_vfio_a,
            203,
            true,
            &endpoint_and_bridge,
            pin_get,
            pin_put,
        ));
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id_other_bdf,
                id_vfio_b,
                UpstreamPortProbe::Verified(bridge_port),
                204,
                pin_get,
                pin_put,
            ),
            RetainedLegacyPcieLoad::Verified(bridge_only)
        );
        clear_retained_legacy_pcie_restore_with_hooks(id_other_bdf, 204, pin_put);
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id,
                id_vfio_a,
                UpstreamPortProbe::Absent,
                205,
                pin_get,
                pin_put,
            ),
            RetainedLegacyPcieLoad::Verified(endpoint_only)
        );
        clear_retained_legacy_pcie_restore_with_hooks(id, 205, pin_put);
        for i in 0..filler_count {
            let filler_bdf = PciIdentity {
                domain: 1,
                bus: (i + 1) as u8,
                slot: 0,
                function: 0,
                is_virtfn: false,
            };
            let mut filler_uuid = [0x77u8; 16];
            filler_uuid[15] = (i + 1) as u8;
            let filler_ident = LegacyPcieIdentity {
                dsn: 0x0001_0000_0000_0000 + (i as u64) + 1,
                silicon_uuid: filler_uuid,
                boot0,
            };
            let owner_gen = 300 + (i as u64);
            assert_eq!(
                load_retained_legacy_pcie_restore_verified_with_hooks(
                    filler_bdf,
                    filler_ident,
                    UpstreamPortProbe::Absent,
                    owner_gen,
                    pin_get,
                    pin_put,
                ),
                RetainedLegacyPcieLoad::Verified(endpoint_only)
            );
            clear_retained_legacy_pcie_restore_with_hooks(filler_bdf, owner_gen, pin_put);
        }
        assert_eq!(PINS.load(Ordering::Acquire), 0);

        // Failed late revalidation (`UnverifiedIdentity`, e.g. upstream DSN read failure after
        // endpoint identity refreshes) must persist `unverified = true` so subsequent retries still
        // trigger recheck and import the retained baseline once the upstream port is readable.
        assert!(retain_legacy_pcie_restore_with_hooks(
            id,
            id_vfio_a,
            400,
            true,
            &endpoint_and_bridge,
            pin_get,
            pin_put,
        ));
        // Partial identity (DSN latched, silicon UUID still unset — or vice versa) must keep
        // `legacy_pcie_needs_recheck` true while a retained slot exists and local pending is empty.
        let dsn_only_ident = LegacyPcieIdentity {
            dsn: 0x0011_2233_4455_6677,
            silicon_uuid: [0u8; 16],
            boot0,
        };
        assert!(legacy_pcie_needs_recheck(false, dsn_only_ident, true));
        assert!(legacy_pcie_needs_recheck(false, id_vfio_a, true));
        let full_ident = LegacyPcieIdentity {
            dsn: 0x0011_2233_4455_6677,
            silicon_uuid: uuid_a,
            boot0,
        };
        assert!(!legacy_pcie_needs_recheck(false, full_ident, true));
        let reval_dsn = AtomicU64::new(full_ident.dsn);
        let reval_uuid = UnsafeCell::new(full_ident.silicon_uuid);
        let reval_pending = UnsafeCell::new(EMPTY_PENDING_LEGACY_PCIE);
        let reval_unverified = AtomicBool::new(false);
        assert_eq!(
            revalidate_legacy_pcie_identity_with_hooks(
                id_other_bdf,
                full_ident,
                UpstreamPortProbe::ReadFailed {
                    bdf_key: Some(other_bridge_port.bdf_key),
                },
                401,
                &reval_dsn,
                &reval_uuid,
                &reval_pending,
                &reval_unverified,
                pin_get,
                pin_put,
            ),
            LegacyPcieIdentityCheck::UnverifiedBridge
        );
        assert!(reval_unverified.load(Ordering::Acquire));
        assert!(legacy_pcie_needs_recheck(
            reval_unverified.load(Ordering::Acquire),
            full_ident,
            true,
        ));
        assert_eq!(
            revalidate_legacy_pcie_identity_with_hooks(
                id_other_bdf,
                full_ident,
                UpstreamPortProbe::Verified(other_bridge_port),
                401,
                &reval_dsn,
                &reval_uuid,
                &reval_pending,
                &reval_unverified,
                pin_get,
                pin_put,
            ),
            LegacyPcieIdentityCheck::Verified
        );
        assert!(!reval_unverified.load(Ordering::Acquire));
        // SAFETY: Test-local UnsafeCell with exclusive access.
        assert_eq!(unsafe { *reval_pending.get() }, endpoint_only);
        clear_retained_legacy_pcie_restore_with_hooks(id_other_bdf, 401, pin_put);
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id,
                id_vfio_b,
                UpstreamPortProbe::Verified(bridge_port),
                402,
                pin_get,
                pin_put,
            ),
            RetainedLegacyPcieLoad::Verified(bridge_only)
        );
        clear_retained_legacy_pcie_restore_with_hooks(id, 402, pin_put);
        assert!(!legacy_pcie_needs_recheck(false, dsn_only_ident, true));
        assert_eq!(PINS.load(Ordering::Acquire), 0);

        // Reservation discovering an unowned UUID-only recovery record at a former BDF after
        // identity refresh must fail closed with `Err(-5)` and set `unverified = true` so the
        // next open rechecks and imports the retained baseline instead of skipping the override.
        assert!(retain_legacy_pcie_restore_with_hooks(
            id,
            id_vfio_a,
            410,
            true,
            &endpoint_only,
            pin_get,
            pin_put,
        ));
        let late_dsn = AtomicU64::new(0);
        let late_uuid = UnsafeCell::new([0u8; 16]);
        let late_pending = UnsafeCell::new(EMPTY_PENDING_LEGACY_PCIE);
        let late_unverified = AtomicBool::new(false);
        // Cross-BDF revalidation with DSN-only against a retained UUID-only obligation must
        // fail closed (`UnverifiedEndpoint`, `unverified = true`), and reservation with either
        // DSN-only or refreshed `full_ident` before importing recovery must return `Err(-5)`.
        assert_eq!(
            revalidate_legacy_pcie_identity_with_hooks(
                id_other_bdf,
                dsn_only_ident,
                UpstreamPortProbe::Absent,
                411,
                &late_dsn,
                &late_uuid,
                &late_pending,
                &late_unverified,
                pin_get,
                pin_put,
            ),
            LegacyPcieIdentityCheck::UnverifiedEndpoint
        );
        assert!(late_unverified.load(Ordering::Acquire));
        assert_eq!(
            reserve_legacy_pcie_slot_for_binding_with_hooks(
                id_other_bdf,
                dsn_only_ident,
                411,
                &late_unverified,
                pin_get,
                pin_put,
            ),
            Err(-5)
        );
        assert_eq!(
            reserve_legacy_pcie_slot_for_binding_with_hooks(
                id_other_bdf,
                full_ident,
                411,
                &late_unverified,
                pin_get,
                pin_put,
            ),
            Err(-5)
        );
        assert!(late_unverified.load(Ordering::Acquire));
        assert!(legacy_pcie_needs_recheck(
            late_unverified.load(Ordering::Acquire),
            full_ident,
            true,
        ));
        assert_eq!(
            revalidate_legacy_pcie_identity_with_hooks(
                id_other_bdf,
                full_ident,
                UpstreamPortProbe::Absent,
                411,
                &late_dsn,
                &late_uuid,
                &late_pending,
                &late_unverified,
                pin_get,
                pin_put,
            ),
            LegacyPcieIdentityCheck::Verified
        );
        assert!(!late_unverified.load(Ordering::Acquire));
        // SAFETY: Test-local UnsafeCell with exclusive access.
        assert_eq!(unsafe { *late_pending.get() }, endpoint_only);
        clear_retained_legacy_pcie_restore_with_hooks(id_other_bdf, 411, pin_put);
        assert_eq!(PINS.load(Ordering::Acquire), 0);

        // Pass 2 retiring a pinned same-BDF endpoint slot followed by Pass 3 returning
        // `NeedSplitPin` must discharge the retired slot's pin before acquiring (or failing to
        // acquire) the split pin so module refcounts stay balanced.
        let id_dsn_c = LegacyPcieIdentity {
            silicon_uuid: [0xcc; 16],
            ..id_dsn
        };
        assert!(retain_legacy_pcie_restore_with_hooks(
            id,
            id_vfio_a,
            420,
            true,
            &endpoint_only,
            pin_get,
            pin_put,
        ));
        assert!(retain_legacy_pcie_restore_with_hooks(
            id_other_bdf,
            id_dsn_c,
            421,
            true,
            &endpoint_and_bridge,
            pin_get,
            pin_put,
        ));
        assert_eq!(PINS.load(Ordering::Acquire), 2);
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id,
                id_vfio_b,
                UpstreamPortProbe::Verified(bridge_port),
                422,
                pin_get_fail,
                pin_put,
            ),
            RetainedLegacyPcieLoad::UnverifiedBridge
        );
        assert_eq!(PINS.load(Ordering::Acquire), 1);
        assert!(retain_legacy_pcie_restore_with_hooks(
            id,
            id_vfio_a,
            423,
            true,
            &endpoint_only,
            pin_get,
            pin_put,
        ));
        assert_eq!(PINS.load(Ordering::Acquire), 2);
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id,
                id_vfio_b,
                UpstreamPortProbe::Verified(bridge_port),
                424,
                pin_get,
                pin_put,
            ),
            RetainedLegacyPcieLoad::Verified(bridge_only)
        );
        assert_eq!(PINS.load(Ordering::Acquire), 2);
        clear_retained_legacy_pcie_restore_with_hooks(id, 424, pin_put);
        assert_eq!(PINS.load(Ordering::Acquire), 1);
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id_other_bdf,
                id_dsn_c,
                UpstreamPortProbe::Verified(other_bridge_port),
                425,
                pin_get,
                pin_put,
            ),
            RetainedLegacyPcieLoad::Verified(endpoint_only)
        );
        clear_retained_legacy_pcie_restore_with_hooks(id_other_bdf, 425, pin_put);
        assert_eq!(PINS.load(Ordering::Acquire), 0);

        // Cross-BDF fail-closed: retained UUID-only endpoint obligation at `id` must block both
        // load and reservation when reprobed at `id_other_bdf` with DSN-only (no comparable IDs),
        // then recover cleanly once the UUID is readable again.
        let id_dsn_only = LegacyPcieIdentity {
            dsn: 0x0102_0304_0506_0708,
            silicon_uuid: [0u8; 16],
            boot0: id_vfio_a.boot0,
        };
        let id_both = LegacyPcieIdentity {
            dsn: id_dsn_only.dsn,
            silicon_uuid: id_vfio_a.silicon_uuid,
            boot0: id_vfio_a.boot0,
        };
        assert!(retain_legacy_pcie_restore_with_hooks(
            id,
            id_vfio_a,
            430,
            true,
            &endpoint_only,
            pin_get,
            pin_put,
        ));
        assert_eq!(PINS.load(Ordering::Acquire), 1);
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id_other_bdf,
                id_dsn_only,
                UpstreamPortProbe::Verified(other_bridge_port),
                431,
                pin_get,
                pin_put,
            ),
            RetainedLegacyPcieLoad::UnverifiedIdentity
        );
        assert_eq!(
            reserve_legacy_pcie_slot_with_hooks(id_other_bdf, id_dsn_only, 431, pin_get, pin_put),
            ReserveLegacyPcieSlot::UnresolvedRecovery
        );
        assert_eq!(PINS.load(Ordering::Acquire), 1);
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id_other_bdf,
                id_both,
                UpstreamPortProbe::Verified(other_bridge_port),
                432,
                pin_get,
                pin_put,
            ),
            RetainedLegacyPcieLoad::Verified(endpoint_only)
        );
        // Handing off after `id_both` corroborated the missing DSN preserves that DSN so a
        // subsequent DSN-only rebind can still recover the pending endpoint work.
        assert!(retain_legacy_pcie_restore_with_hooks(
            id_other_bdf,
            id_both,
            432,
            true,
            &endpoint_only,
            pin_get,
            pin_put,
        ));
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id,
                id_dsn_only,
                UpstreamPortProbe::Verified(other_bridge_port),
                433,
                pin_get,
                pin_put,
            ),
            RetainedLegacyPcieLoad::Verified(endpoint_only)
        );
        clear_retained_legacy_pcie_restore_with_hooks(id, 433, pin_put);
        assert_eq!(PINS.load(Ordering::Acquire), 0);

        // Reverse direction: DSN-only record corroborated by `id_both` retains UUID across handoff.
        assert!(retain_legacy_pcie_restore_with_hooks(
            id,
            id_dsn_only,
            434,
            true,
            &endpoint_only,
            pin_get,
            pin_put,
        ));
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id,
                id_both,
                UpstreamPortProbe::Verified(other_bridge_port),
                435,
                pin_get,
                pin_put,
            ),
            RetainedLegacyPcieLoad::Verified(endpoint_only)
        );
        assert!(retain_legacy_pcie_restore_with_hooks(
            id,
            id_both,
            435,
            true,
            &endpoint_only,
            pin_get,
            pin_put,
        ));
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id_other_bdf,
                id_vfio_a,
                UpstreamPortProbe::Verified(other_bridge_port),
                436,
                pin_get,
                pin_put,
            ),
            RetainedLegacyPcieLoad::Verified(endpoint_only)
        );
        clear_retained_legacy_pcie_restore_with_hooks(id_other_bdf, 436, pin_put);
        assert_eq!(PINS.load(Ordering::Acquire), 0);

        // Direct handoff merge without an intervening load must also enrich corroborated identity
        // in both directions (`merge_retained_legacy_pcie_slot` path, independent of `try_load_locked`).
        for (initial_id, follow_up_id, base_gen) in [
            (id_dsn_only, id_vfio_a, 437u64),
            (id_vfio_a, id_dsn_only, 440u64),
        ] {
            assert!(retain_legacy_pcie_restore_with_hooks(
                id,
                initial_id,
                base_gen,
                true,
                &endpoint_only,
                pin_get,
                pin_put,
            ));
            assert!(retain_legacy_pcie_restore_with_hooks(
                id,
                id_both,
                base_gen + 1,
                true,
                &endpoint_only,
                pin_get,
                pin_put,
            ));
            assert_eq!(
                load_retained_legacy_pcie_restore_verified_with_hooks(
                    id_other_bdf,
                    follow_up_id,
                    UpstreamPortProbe::Verified(other_bridge_port),
                    base_gen + 2,
                    pin_get,
                    pin_put,
                ),
                RetainedLegacyPcieLoad::Verified(endpoint_only)
            );
            clear_retained_legacy_pcie_restore_with_hooks(id_other_bdf, base_gen + 2, pin_put);
            assert_eq!(PINS.load(Ordering::Acquire), 0);
        }

        // Pass 2 upstream-match fail-closed: when a GPU with DSN-only identity differing from
        // the combined endpoint+bridge slot at `id` rebinds under that same bridge while another
        // UUID-only endpoint slot remains unverified for it, Pass 2 must return
        // `UnverifiedIdentity` and leave both retained slots unchanged.
        let id_dsn_a = LegacyPcieIdentity {
            dsn: 0xaaaa_1111_2222_3333,
            silicon_uuid: [0u8; 16],
            boot0: id_vfio_a.boot0,
        };
        assert!(retain_legacy_pcie_restore_with_hooks(
            id,
            id_dsn_a,
            445,
            true,
            &endpoint_and_bridge,
            pin_get,
            pin_put,
        ));
        assert!(retain_legacy_pcie_restore_with_hooks(
            id_other_bdf,
            id_vfio_a,
            446,
            true,
            &endpoint_only,
            pin_get,
            pin_put,
        ));
        assert_eq!(PINS.load(Ordering::Acquire), 2);
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id,
                id_dsn_only,
                UpstreamPortProbe::Verified(bridge_port),
                447,
                pin_get,
                pin_put,
            ),
            RetainedLegacyPcieLoad::UnverifiedIdentity
        );
        assert_eq!(PINS.load(Ordering::Acquire), 2);
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id,
                id_dsn_a,
                UpstreamPortProbe::Verified(bridge_port),
                448,
                pin_get,
                pin_put,
            ),
            RetainedLegacyPcieLoad::Verified(endpoint_and_bridge)
        );
        clear_retained_legacy_pcie_restore_with_hooks(id, 448, pin_put);
        assert_eq!(PINS.load(Ordering::Acquire), 1);
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id_other_bdf,
                id_vfio_a,
                UpstreamPortProbe::Verified(other_bridge_port),
                449,
                pin_get,
                pin_put,
            ),
            RetainedLegacyPcieLoad::Verified(endpoint_only)
        );
        clear_retained_legacy_pcie_restore_with_hooks(id_other_bdf, 449, pin_put);
        assert_eq!(PINS.load(Ordering::Acquire), 0);
    }

    #[test]
    fn match_endpoint_identity_treats_missing_boot0_as_unverified() {
        let _legacy_pcie = legacy_pcie_restore_table();
        let uuid_a = [0x11u8; 16];
        let uuid_b = [0x22u8; 16];
        let stored = LegacyPcieIdentity {
            dsn: 0x1122_3344_5566_7788,
            silicon_uuid: uuid_a,
            boot0: 0x1340_00a1,
        };
        let same_missing_boot0 = LegacyPcieIdentity {
            dsn: stored.dsn,
            silicon_uuid: uuid_a,
            boot0: 0,
        };
        let other_dsn_missing_boot0 = LegacyPcieIdentity {
            dsn: 0x8877_6655_4433_2211,
            silicon_uuid: uuid_a,
            boot0: 0,
        };
        let other_uuid_missing_boot0 = LegacyPcieIdentity {
            dsn: stored.dsn,
            silicon_uuid: uuid_b,
            boot0: 0,
        };
        assert_eq!(
            match_endpoint_identity(stored, same_missing_boot0),
            RetainedLegacyPcieMatch::Unverified
        );
        assert_eq!(
            match_endpoint_identity(same_missing_boot0, stored),
            RetainedLegacyPcieMatch::Unverified
        );
        assert_eq!(
            match_endpoint_identity(stored, other_dsn_missing_boot0),
            RetainedLegacyPcieMatch::DifferentDevice
        );
        assert_eq!(
            match_endpoint_identity(stored, other_uuid_missing_boot0),
            RetainedLegacyPcieMatch::DifferentDevice
        );
        let other_boot0 = LegacyPcieIdentity {
            boot0: 0x1360_00a1,
            ..stored
        };
        assert_eq!(
            match_endpoint_identity(stored, other_boot0),
            RetainedLegacyPcieMatch::DifferentDevice
        );
        assert_eq!(
            match_endpoint_identity(stored, stored),
            RetainedLegacyPcieMatch::SameVerified
        );

        // Zero `boot0` is never verifiable for endpoint reservation or retention (matching
        // `match_endpoint_identity`), while upstream-only bridge retention stays allowed.
        static ZERO_BOOT_PINS: core::sync::atomic::AtomicUsize =
            core::sync::atomic::AtomicUsize::new(0);
        fn zb_get() -> bool {
            ZERO_BOOT_PINS.fetch_add(1, Ordering::AcqRel);
            true
        }
        fn zb_put() {
            let prev = ZERO_BOOT_PINS.fetch_sub(1, Ordering::AcqRel);
            assert!(prev > 0);
        }
        let id = PciIdentity {
            domain: 0,
            bus: 0x62,
            slot: 0,
            function: 0,
            is_virtfn: false,
        };
        let port = nv_rs_core::gpu::pcie_bif::UpstreamPortId {
            bdf_key: (1u64 << 63) | 0x6100,
            vid_did: 0x8086_2030,
            dsn: 0,
        };
        struct BridgeSlotGuard(nv_rs_core::gpu::pcie_bif::UpstreamPortId);
        impl Drop for BridgeSlotGuard {
            fn drop(&mut self) {
                let _guard = LegacyPcieRetentionGuard::lock();
                // SAFETY: serialized by `LegacyPcieRetentionGuard`; clean up only this test's slot.
                let slots = unsafe { &mut *RETAINED_LEGACY_PCIE_RESTORE.0.get() };
                for slot in slots.iter_mut() {
                    if slot.occupied
                        && upstream_port_same_bridge(slot.pending.upstream_port, Some(self.0))
                    {
                        if retire_retained_legacy_pcie_slot(slot) {
                            zb_put();
                        }
                    }
                }
            }
        }
        let endpoint_pending = nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore {
            xve_aspm: Some(0x3),
            ..EMPTY_PENDING_LEGACY_PCIE
        };
        let bridge_pending = nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore {
            upstream_tls: Some(2),
            upstream_port: Some(port),
            ..EMPTY_PENDING_LEGACY_PCIE
        };
        let _cleanup = BridgeSlotGuard(port);
        assert!(!same_missing_boot0.is_verifiable());
        assert_eq!(
            reserve_legacy_pcie_slot_with_hooks(id, same_missing_boot0, 501, zb_get, zb_put),
            ReserveLegacyPcieSlot::Skipped
        );
        assert!(!retain_legacy_pcie_restore_with_hooks(
            id,
            same_missing_boot0,
            501,
            true,
            &endpoint_pending,
            zb_get,
            zb_put,
        ));
        assert_eq!(ZERO_BOOT_PINS.load(Ordering::Acquire), 0);
        assert!(retain_legacy_pcie_restore_with_hooks(
            id,
            same_missing_boot0,
            501,
            true,
            &bridge_pending,
            zb_get,
            zb_put,
        ));
        assert_eq!(ZERO_BOOT_PINS.load(Ordering::Acquire), 1);
        drop(_cleanup);
        assert_eq!(ZERO_BOOT_PINS.load(Ordering::Acquire), 0);

        // Verified physical bridge replacement retires an unowned bridge-only record and
        // releases exactly one module pin; verified bridge renumbering (different BDF, same
        // nonzero DSN + VID/DID) recovers unowned bridge-only and combined records with an
        // updated `UpstreamPortId`, while ReadFailed, missing DSN, mismatched VID/DID, and
        // active owners remain guarded.
        let bridge_orig = nv_rs_core::gpu::pcie_bif::UpstreamPortId {
            bdf_key: (1u64 << 63) | 0x6200,
            vid_did: 0x8086_2030,
            dsn: 11,
        };
        let bridge_renumbered = nv_rs_core::gpu::pcie_bif::UpstreamPortId {
            bdf_key: (1u64 << 63) | 0x6300,
            vid_did: 0x8086_2030,
            dsn: 11,
        };
        let bridge_renumbered_other_vid = nv_rs_core::gpu::pcie_bif::UpstreamPortId {
            bdf_key: (1u64 << 63) | 0x6400,
            vid_did: 0x8086_2031,
            dsn: 11,
        };
        let bridge_missing_dsn = nv_rs_core::gpu::pcie_bif::UpstreamPortId {
            bdf_key: (1u64 << 63) | 0x6200,
            vid_did: 0x8086_2030,
            dsn: 0,
        };
        let bridge_replaced_dsn = nv_rs_core::gpu::pcie_bif::UpstreamPortId {
            bdf_key: (1u64 << 63) | 0x6200,
            vid_did: 0x8086_2030,
            dsn: 12,
        };
        let bridge_replaced_vid = nv_rs_core::gpu::pcie_bif::UpstreamPortId {
            bdf_key: (1u64 << 63) | 0x6200,
            vid_did: 0x8086_2031,
            dsn: 0,
        };
        let orig_pending = nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore {
            upstream_tls: Some(1),
            upstream_port: Some(bridge_orig),
            ..EMPTY_PENDING_LEGACY_PCIE
        };
        let renumbered_pending = nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore {
            upstream_tls: Some(1),
            upstream_port: Some(bridge_renumbered),
            ..EMPTY_PENDING_LEGACY_PCIE
        };
        let gpu_id = LegacyPcieIdentity {
            dsn: 0x7777_8888,
            silicon_uuid: [0u8; 16],
            boot0: 0x1340_00a1,
        };
        let _guard_orig = BridgeSlotGuard(bridge_orig);
        assert!(retain_legacy_pcie_restore_with_hooks(
            id,
            gpu_id,
            601,
            true,
            &orig_pending,
            zb_get,
            zb_put,
        ));
        assert_eq!(ZERO_BOOT_PINS.load(Ordering::Acquire), 1);
        // Failed read preserves record and fails closed.
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id,
                gpu_id,
                UpstreamPortProbe::ReadFailed {
                    bdf_key: Some(bridge_orig.bdf_key),
                },
                602,
                zb_get,
                zb_put,
            ),
            RetainedLegacyPcieLoad::UnverifiedBridge
        );
        assert_eq!(ZERO_BOOT_PINS.load(Ordering::Acquire), 1);
        // Mismatched VID/DID at another BDF preserves the record without blocking; missing DSN
        // (`dsn == 0`) at the same BDF and VID/DID as a saved nonzero DSN fails closed as
        // `UnverifiedBridge` (reduced 256-byte config space after transient extended-cap error).
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id,
                gpu_id,
                UpstreamPortProbe::Verified(bridge_renumbered_other_vid),
                603,
                zb_get,
                zb_put,
            ),
            RetainedLegacyPcieLoad::None
        );
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id,
                gpu_id,
                UpstreamPortProbe::Verified(bridge_missing_dsn),
                604,
                zb_get,
                zb_put,
            ),
            RetainedLegacyPcieLoad::UnverifiedBridge
        );
        assert_eq!(ZERO_BOOT_PINS.load(Ordering::Acquire), 1);
        // Verified bridge renumbering (different BDF, same nonzero DSN + VID/DID) claims the
        // unowned record and updates `upstream_port` to the new BDF so C restoration succeeds.
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id,
                gpu_id,
                UpstreamPortProbe::Verified(bridge_renumbered),
                605,
                zb_get,
                zb_put,
            ),
            RetainedLegacyPcieLoad::Verified(renumbered_pending)
        );
        assert_eq!(ZERO_BOOT_PINS.load(Ordering::Acquire), 1);
        // Active-owner guard still blocks another owner across exact or renumbered probes.
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id,
                gpu_id,
                UpstreamPortProbe::Verified(bridge_orig),
                606,
                zb_get,
                zb_put,
            ),
            RetainedLegacyPcieLoad::UnverifiedBridge
        );
        // Clearing releases the module pin cleanly; re-retaining at `bridge_orig` tests replacement.
        clear_retained_legacy_pcie_restore_with_hooks(id, 605, zb_put);
        assert_eq!(ZERO_BOOT_PINS.load(Ordering::Acquire), 0);
        assert!(retain_legacy_pcie_restore_with_hooks(
            id,
            gpu_id,
            606,
            true,
            &orig_pending,
            zb_get,
            zb_put,
        ));
        assert_eq!(ZERO_BOOT_PINS.load(Ordering::Acquire), 1);
        // Exact match still claims record.
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id,
                gpu_id,
                UpstreamPortProbe::Verified(bridge_orig),
                607,
                zb_get,
                zb_put,
            ),
            RetainedLegacyPcieLoad::Verified(orig_pending)
        );
        assert_eq!(ZERO_BOOT_PINS.load(Ordering::Acquire), 1);
        // Hand off back to unowned (`owner_gen = 0`), then verify physical replacement (DSN 12)
        // retires the record and releases exactly one pin.
        assert!(retain_legacy_pcie_restore_with_hooks(
            id,
            gpu_id,
            607,
            true,
            &orig_pending,
            zb_get,
            zb_put,
        ));
        assert_eq!(ZERO_BOOT_PINS.load(Ordering::Acquire), 1);
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id,
                gpu_id,
                UpstreamPortProbe::Verified(bridge_replaced_dsn),
                608,
                zb_get,
                zb_put,
            ),
            RetainedLegacyPcieLoad::None
        );
        assert_eq!(ZERO_BOOT_PINS.load(Ordering::Acquire), 0);
        // Physical replacement via different vendor/device ID at same BDF also retires & unpins.
        assert!(retain_legacy_pcie_restore_with_hooks(
            id,
            gpu_id,
            609,
            true,
            &orig_pending,
            zb_get,
            zb_put,
        ));
        assert_eq!(ZERO_BOOT_PINS.load(Ordering::Acquire), 1);
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id,
                gpu_id,
                UpstreamPortProbe::Verified(bridge_replaced_vid),
                610,
                zb_get,
                zb_put,
            ),
            RetainedLegacyPcieLoad::None
        );
        assert_eq!(ZERO_BOOT_PINS.load(Ordering::Acquire), 0);
        // Combined endpoint+bridge recovery under verified bridge renumbering updates
        // `upstream_port` in place (same GPU), converts cleanly (different GPU at same BDF),
        // or splits cleanly (different GPU at another BDF) and releases all pins on clear.
        let endpoint_and_bridge_pending = nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore {
            xve_aspm: Some(0x3),
            upstream_tls: Some(1),
            upstream_port: Some(bridge_orig),
            ..EMPTY_PENDING_LEGACY_PCIE
        };
        let endpoint_and_bridge_renumbered =
            nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore {
                upstream_port: Some(bridge_renumbered),
                ..endpoint_and_bridge_pending
            };
        let gpu_id_orig = LegacyPcieIdentity {
            dsn: 0x7777_8888,
            silicon_uuid: [0x11; 16],
            boot0: 0x1340_00a1,
        };
        let gpu_id_replaced = LegacyPcieIdentity {
            dsn: 0x9999_aaaa,
            silicon_uuid: [0x22; 16],
            boot0: 0x1340_00a1,
        };
        let id_other = PciIdentity {
            bus: 0x64,
            ..id
        };
        assert!(retain_legacy_pcie_restore_with_hooks(
            id,
            gpu_id_orig,
            611,
            true,
            &endpoint_and_bridge_pending,
            zb_get,
            zb_put,
        ));
        assert_eq!(ZERO_BOOT_PINS.load(Ordering::Acquire), 1);
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id,
                gpu_id_orig,
                UpstreamPortProbe::Verified(bridge_renumbered),
                612,
                zb_get,
                zb_put,
            ),
            RetainedLegacyPcieLoad::Verified(endpoint_and_bridge_renumbered)
        );
        assert_eq!(ZERO_BOOT_PINS.load(Ordering::Acquire), 1);
        clear_retained_legacy_pcie_restore_with_hooks(id, 612, zb_put);
        assert_eq!(ZERO_BOOT_PINS.load(Ordering::Acquire), 0);
        // Different GPU at another endpoint BDF splits bridge-only with updated BDF, and both
        // pins clear cleanly once bridge and endpoint recover.
        assert!(retain_legacy_pcie_restore_with_hooks(
            id,
            gpu_id_orig,
            613,
            true,
            &endpoint_and_bridge_pending,
            zb_get,
            zb_put,
        ));
        assert_eq!(ZERO_BOOT_PINS.load(Ordering::Acquire), 1);
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id_other,
                gpu_id_replaced,
                UpstreamPortProbe::Verified(bridge_renumbered),
                614,
                zb_get,
                zb_put,
            ),
            RetainedLegacyPcieLoad::Verified(renumbered_pending)
        );
        assert_eq!(ZERO_BOOT_PINS.load(Ordering::Acquire), 2);
        clear_retained_legacy_pcie_restore_with_hooks(id_other, 614, zb_put);
        assert_eq!(ZERO_BOOT_PINS.load(Ordering::Acquire), 1);
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id,
                gpu_id_orig,
                UpstreamPortProbe::Absent,
                615,
                zb_get,
                zb_put,
            ),
            RetainedLegacyPcieLoad::Verified(endpoint_pending)
        );
        clear_retained_legacy_pcie_restore_with_hooks(id, 615, zb_put);
        assert_eq!(ZERO_BOOT_PINS.load(Ordering::Acquire), 0);
        // When both the GPU and its upstream bridge are physically replaced at the same BDF,
        // Pass 2 retires the whole endpoint+bridge slot so the replacement GPU reserves cleanly
        // on its first opt-in open without hitting UnresolvedRecovery.
        assert!(retain_legacy_pcie_restore_with_hooks(
            id,
            gpu_id_orig,
            616,
            true,
            &endpoint_and_bridge_pending,
            zb_get,
            zb_put,
        ));
        assert_eq!(ZERO_BOOT_PINS.load(Ordering::Acquire), 1);
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_hooks(
                id,
                gpu_id_replaced,
                UpstreamPortProbe::Verified(bridge_replaced_dsn),
                617,
                zb_get,
                zb_put,
            ),
            RetainedLegacyPcieLoad::None
        );
        assert_eq!(ZERO_BOOT_PINS.load(Ordering::Acquire), 0);
        assert_eq!(
            reserve_legacy_pcie_slot_with_hooks(id, gpu_id_replaced, 617, zb_get, zb_put),
            ReserveLegacyPcieSlot::Reserved
        );
        assert_eq!(ZERO_BOOT_PINS.load(Ordering::Acquire), 1);
        release_unused_legacy_pcie_slot_with_hooks(id, 617, zb_put);
        assert_eq!(ZERO_BOOT_PINS.load(Ordering::Acquire), 0);
    }

    #[test]
    fn bridge_renumbering_swap_and_presence_guard_preserve_records() {
        let _legacy_pcie = legacy_pcie_restore_table();
        static SWAP_PINS: AtomicU32 = AtomicU32::new(0);
        fn sw_get() -> bool {
            SWAP_PINS.fetch_add(1, Ordering::AcqRel);
            true
        }
        fn sw_put() {
            SWAP_PINS.fetch_sub(1, Ordering::AcqRel);
        }
        fn both_present(_p: nv_rs_core::gpu::pcie_bif::UpstreamPortId) -> BridgePresence {
            BridgePresence::Present
        }
        fn probe_unverified(_p: nv_rs_core::gpu::pcie_bif::UpstreamPortId) -> BridgePresence {
            BridgePresence::Unverified
        }
        fn probe_absent(_p: nv_rs_core::gpu::pcie_bif::UpstreamPortId) -> BridgePresence {
            BridgePresence::Absent
        }
        SWAP_PINS.store(0, Ordering::Release);

        let id_x = PciIdentity {
            domain: 0,
            bus: 0x70,
            slot: 0,
            function: 0,
            is_virtfn: false,
        };
        let id_y = PciIdentity { bus: 0x71, ..id_x };
        let gpu_a = LegacyPcieIdentity {
            dsn: 0x77aa_1111,
            silicon_uuid: [0x71; 16],
            boot0: 0x1340_00a1,
        };
        let gpu_b = LegacyPcieIdentity {
            dsn: 0x77bb_2222,
            silicon_uuid: [0x72; 16],
            boot0: 0x1340_00a1,
        };
        let gpu_c = LegacyPcieIdentity {
            dsn: 0x77cc_3333,
            silicon_uuid: [0x73; 16],
            boot0: 0x1340_00a1,
        };
        let bdf_x = (1u64 << 63) | 0x7010;
        let bdf_y = (1u64 << 63) | 0x7120;
        let br_a_at_x = nv_rs_core::gpu::pcie_bif::UpstreamPortId {
            bdf_key: bdf_x,
            vid_did: 0x8086_2f08,
            dsn: 0x7711,
        };
        let br_b_at_y = nv_rs_core::gpu::pcie_bif::UpstreamPortId {
            bdf_key: bdf_y,
            vid_did: 0x8086_2f08,
            dsn: 0x7712,
        };
        let br_b_at_x = nv_rs_core::gpu::pcie_bif::UpstreamPortId {
            bdf_key: bdf_x,
            ..br_b_at_y
        };
        let br_a_at_y = nv_rs_core::gpu::pcie_bif::UpstreamPortId {
            bdf_key: bdf_y,
            ..br_a_at_x
        };
        let pend_a_x = nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore {
            upstream_tls: Some(1),
            upstream_port: Some(br_a_at_x),
            ..EMPTY_PENDING_LEGACY_PCIE
        };
        let pend_b_y = nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore {
            upstream_tls: Some(2),
            upstream_port: Some(br_b_at_y),
            ..EMPTY_PENDING_LEGACY_PCIE
        };
        let pend_b_x = nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore {
            upstream_port: Some(br_b_at_x),
            ..pend_b_y
        };
        let pend_a_y = nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore {
            upstream_port: Some(br_a_at_y),
            ..pend_a_x
        };

        // Case 1: Two unowned bridge-only records swap BDFs within one boot.
        assert!(retain_legacy_pcie_restore_with_hooks(
            id_x, gpu_a, 701, true, &pend_a_x, sw_get, sw_put
        ));
        assert!(retain_legacy_pcie_restore_with_hooks(
            id_y, gpu_b, 702, true, &pend_b_y, sw_get, sw_put
        ));
        assert_eq!(SWAP_PINS.load(Ordering::Acquire), 2);
        // Probe at X sees B; PCI-wide scan confirms A is still present at Y.
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_bridge_probe(
                id_x,
                gpu_b,
                UpstreamPortProbe::Verified(br_b_at_x),
                703,
                sw_get,
                sw_put,
                both_present,
            ),
            RetainedLegacyPcieLoad::Verified(pend_b_x)
        );
        assert_eq!(SWAP_PINS.load(Ordering::Acquire), 2);
        clear_retained_legacy_pcie_restore_with_hooks(id_x, 703, sw_put);
        assert_eq!(SWAP_PINS.load(Ordering::Acquire), 1);
        // Probe at Y still finds and recovers A's preserved baseline.
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_bridge_probe(
                id_y,
                gpu_a,
                UpstreamPortProbe::Verified(br_a_at_y),
                704,
                sw_get,
                sw_put,
                both_present,
            ),
            RetainedLegacyPcieLoad::Verified(pend_a_y)
        );
        clear_retained_legacy_pcie_restore_with_hooks(id_y, 704, sw_put);
        assert_eq!(SWAP_PINS.load(Ordering::Acquire), 0);

        // Case 2: Unrecorded bridge (different VID/DID) occupies old BDF while a VID/DID-only
        // (`dsn == 0`) bridge is still present elsewhere (or unreadable): kept until proven absent.
        let br_nodsn_x = nv_rs_core::gpu::pcie_bif::UpstreamPortId {
            bdf_key: bdf_x,
            vid_did: 0x10de_0be5,
            dsn: 0,
        };
        let br_other_vid_x = nv_rs_core::gpu::pcie_bif::UpstreamPortId {
            bdf_key: bdf_x,
            vid_did: 0x1022_1483,
            dsn: 0,
        };
        let pend_nodsn_x = nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore {
            upstream_tls: Some(2),
            upstream_port: Some(br_nodsn_x),
            ..EMPTY_PENDING_LEGACY_PCIE
        };
        assert!(retain_legacy_pcie_restore_with_hooks(
            id_x,
            gpu_a,
            705,
            true,
            &pend_nodsn_x,
            sw_get,
            sw_put,
        ));
        assert_eq!(SWAP_PINS.load(Ordering::Acquire), 1);
        for probe in [both_present, probe_unverified] {
            assert_eq!(
                load_retained_legacy_pcie_restore_verified_with_bridge_probe(
                    id_x,
                    gpu_c,
                    UpstreamPortProbe::Verified(br_other_vid_x),
                    706,
                    sw_get,
                    sw_put,
                    probe,
                ),
                RetainedLegacyPcieLoad::None
            );
            assert_eq!(SWAP_PINS.load(Ordering::Acquire), 1);
        }
        // Once PCI-wide scan proves the VID/DID-only bridge is absent, retirement releases pin.
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_bridge_probe(
                id_x,
                gpu_c,
                UpstreamPortProbe::Verified(br_other_vid_x),
                707,
                sw_get,
                sw_put,
                probe_absent,
            ),
            RetainedLegacyPcieLoad::None
        );
        assert_eq!(SWAP_PINS.load(Ordering::Acquire), 0);

        // Case 3: Combined endpoint+bridge slot in Pass 2 keeps moved bridge alive when still
        // present elsewhere instead of retiring it alongside the replaced GPU.
        let combo_a_x = nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore {
            xve_aspm: Some(0x3),
            upstream_tls: Some(1),
            upstream_port: Some(br_a_at_x),
            ..EMPTY_PENDING_LEGACY_PCIE
        };
        assert!(retain_legacy_pcie_restore_with_hooks(
            id_x, gpu_a, 708, true, &combo_a_x, sw_get, sw_put
        ));
        assert_eq!(SWAP_PINS.load(Ordering::Acquire), 1);
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_bridge_probe(
                id_x,
                gpu_c,
                UpstreamPortProbe::Verified(br_b_at_x),
                709,
                sw_get,
                sw_put,
                both_present,
            ),
            RetainedLegacyPcieLoad::None
        );
        assert_eq!(SWAP_PINS.load(Ordering::Acquire), 1);
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_bridge_probe(
                id_y,
                gpu_c,
                UpstreamPortProbe::Verified(br_a_at_y),
                710,
                sw_get,
                sw_put,
                both_present,
            ),
            RetainedLegacyPcieLoad::Verified(pend_a_y)
        );
        clear_retained_legacy_pcie_restore_with_hooks(id_y, 710, sw_put);
        assert_eq!(SWAP_PINS.load(Ordering::Acquire), 0);
    }

    #[test]
    fn reduced_cfg_size_dsn_zero_on_nonzero_saved_bridge_returns_unverified_bridge() {
        let _legacy_pcie = legacy_pcie_restore_table();
        static REDUCED_PINS: AtomicU32 = AtomicU32::new(0);
        fn rd_get() -> bool {
            REDUCED_PINS.fetch_add(1, Ordering::AcqRel);
            true
        }
        fn rd_put() {
            REDUCED_PINS.fetch_sub(1, Ordering::AcqRel);
        }
        fn rd_absent(_p: nv_rs_core::gpu::pcie_bif::UpstreamPortId) -> BridgePresence {
            BridgePresence::Absent
        }
        REDUCED_PINS.store(0, Ordering::Release);

        let id = PciIdentity {
            domain: 0,
            bus: 0x72,
            slot: 0,
            function: 0,
            is_virtfn: false,
        };
        let id_other = PciIdentity { bus: 0x73, ..id };
        let gpu_a = LegacyPcieIdentity {
            dsn: 0x88aa_1111,
            silicon_uuid: [0x81; 16],
            boot0: 0x1340_00a1,
        };
        let gpu_b = LegacyPcieIdentity {
            dsn: 0x88bb_2222,
            silicon_uuid: [0x82; 16],
            boot0: 0x1340_00a1,
        };
        let br_bdf = (1u64 << 63) | 0x7210;
        let br_nonzero = nv_rs_core::gpu::pcie_bif::UpstreamPortId {
            bdf_key: br_bdf,
            vid_did: 0x8086_2f08,
            dsn: 0xdead_beef_1234_5678,
        };
        let br_reduced_zero = nv_rs_core::gpu::pcie_bif::UpstreamPortId {
            dsn: 0,
            ..br_nonzero
        };
        let combo_pending = nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore {
            xve_aspm: Some(0x3),
            upstream_tls: Some(1),
            upstream_port: Some(br_nonzero),
            ..EMPTY_PENDING_LEGACY_PCIE
        };

        // Pass 1 (same GPU): saved nonzero DSN reading as DSN 0 at same BDF+VID/DID must fail
        // closed as UnverifiedBridge without splitting into a bridge-only slot or pinning extra.
        assert!(retain_legacy_pcie_restore_with_hooks(
            id,
            gpu_a,
            720,
            true,
            &combo_pending,
            rd_get,
            rd_put,
        ));
        assert_eq!(REDUCED_PINS.load(Ordering::Acquire), 1);
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_bridge_probe(
                id,
                gpu_a,
                UpstreamPortProbe::Verified(br_reduced_zero),
                721,
                rd_get,
                rd_put,
                rd_absent,
            ),
            RetainedLegacyPcieLoad::UnverifiedBridge
        );
        assert_eq!(REDUCED_PINS.load(Ordering::Acquire), 1);
        // Pass 2 (different GPU at same BDF) and Pass 3 (different GPU at another BDF) also
        // treat reduced DSN 0 on the same bridge BDF+VID/DID as UnverifiedBridge.
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_bridge_probe(
                id,
                gpu_b,
                UpstreamPortProbe::Verified(br_reduced_zero),
                722,
                rd_get,
                rd_put,
                rd_absent,
            ),
            RetainedLegacyPcieLoad::UnverifiedBridge
        );
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_bridge_probe(
                id_other,
                gpu_b,
                UpstreamPortProbe::Verified(br_reduced_zero),
                723,
                rd_get,
                rd_put,
                rd_absent,
            ),
            RetainedLegacyPcieLoad::UnverifiedBridge
        );
        assert_eq!(REDUCED_PINS.load(Ordering::Acquire), 1);
        // Once the bridge's nonzero DSN is readable again, Pass 1 recovers the full combined slot.
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_bridge_probe(
                id,
                gpu_a,
                UpstreamPortProbe::Verified(br_nonzero),
                724,
                rd_get,
                rd_put,
                rd_absent,
            ),
            RetainedLegacyPcieLoad::Verified(combo_pending)
        );
        clear_retained_legacy_pcie_restore_with_hooks(id, 724, rd_put);
        assert_eq!(REDUCED_PINS.load(Ordering::Acquire), 0);

        // Foreign-owned combined slot (`hand_off = false`, nonzero `owner_gen`) must also
        // return `UnverifiedBridge` when a successor probes the same bridge with reduced DSN 0.
        assert!(retain_legacy_pcie_restore_with_hooks(
            id,
            gpu_a,
            728,
            false,
            &combo_pending,
            rd_get,
            rd_put,
        ));
        assert_eq!(REDUCED_PINS.load(Ordering::Acquire), 1);
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_bridge_probe(
                id_other,
                gpu_b,
                UpstreamPortProbe::Verified(br_reduced_zero),
                729,
                rd_get,
                rd_put,
                rd_absent,
            ),
            RetainedLegacyPcieLoad::UnverifiedBridge
        );
        // Failed bridge probe on a known BDF also blocks on a foreign-owned bridge restore,
        // while an unknown BDF (`None`) retains the owner-generation check.
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_bridge_probe(
                id_other,
                gpu_b,
                UpstreamPortProbe::ReadFailed {
                    bdf_key: Some(br_reduced_zero.bdf_key),
                },
                729,
                rd_get,
                rd_put,
                rd_absent,
            ),
            RetainedLegacyPcieLoad::UnverifiedBridge
        );
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_bridge_probe(
                id_other,
                gpu_b,
                UpstreamPortProbe::ReadFailed {
                    bdf_key: Some(br_reduced_zero.bdf_key ^ 0x100),
                },
                729,
                rd_get,
                rd_put,
                rd_absent,
            ),
            RetainedLegacyPcieLoad::None
        );
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_bridge_probe(
                id_other,
                gpu_b,
                UpstreamPortProbe::ReadFailed { bdf_key: None },
                729,
                rd_get,
                rd_put,
                rd_absent,
            ),
            RetainedLegacyPcieLoad::None
        );
        clear_retained_legacy_pcie_restore_with_hooks(id, 728, rd_put);
        assert_eq!(REDUCED_PINS.load(Ordering::Acquire), 0);

        // Genuinely DSN-less bridge (`old.dsn == 0`, `cur.dsn == 0`) remains Verified.
        let dsnless_pending = nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore {
            xve_aspm: Some(0x3),
            upstream_tls: Some(1),
            upstream_port: Some(br_reduced_zero),
            ..EMPTY_PENDING_LEGACY_PCIE
        };
        assert!(retain_legacy_pcie_restore_with_hooks(
            id,
            gpu_a,
            725,
            true,
            &dsnless_pending,
            rd_get,
            rd_put,
        ));
        assert_eq!(
            load_retained_legacy_pcie_restore_verified_with_bridge_probe(
                id,
                gpu_a,
                UpstreamPortProbe::Verified(br_reduced_zero),
                726,
                rd_get,
                rd_put,
                rd_absent,
            ),
            RetainedLegacyPcieLoad::Verified(dsnless_pending)
        );
        clear_retained_legacy_pcie_restore_with_hooks(id, 726, rd_put);
        assert_eq!(REDUCED_PINS.load(Ordering::Acquire), 0);
    }
}
