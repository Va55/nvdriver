//! Robust Channel (RC) Xid error taxonomy and channel/engine recovery state machine
//! matching NVIDIA 580.178.04 (`KernelRc` / `krcErrorSetNotifier` / FIFO+GR recovery).
//!
//! Covers fault classification (MMU fault, PBDMA error, PGRAPH exception, NVLink,
//! ECC contained/uncontained) and deterministic channel isolation order:
//! disable channel -> preempt TSG/runlist -> cancel stalled faults -> record Xid
//! notifier -> re-enable runlist scheduling.

/// Standard NVIDIA Xid / `ROBUST_CHANNEL_*` error codes verified in 580.178.04
/// (`_nv036978rm`, `_nv037111rm`, `_nv041422rm`).
pub mod xid {
    pub const FIFO_METHOD_ERROR: u32 = 1;
    pub const FIFO_SW_METHOD_ERROR: u32 = 2;
    pub const GR_EXCEPTION: u32 = 13;
    pub const FIFO_MMU_FAULT: u32 = 31;
    pub const PBDMA_ERROR: u32 = 32;
    pub const RESET_CHANNEL_VERIF_ERROR: u32 = 43;
    pub const PREEMPTIVE_REMOVAL: u32 = 45;
    pub const DOUBLE_BIT_ECC: u32 = 48;
    /// `_nv036978rm`: `0x3f` ("Row Remapper: New row ... marked for remapping, reset gpu to activate.")
    pub const ROW_REMAPPER_EVENT: u32 = 63;
    /// `_nv037111rm`: `0x40` ("Row Remapper Error: Unable to remap row - No available reserved rows.")
    pub const ROW_REMAPPER_FAILURE: u32 = 64;
    pub const GR_CLASS_ERROR: u32 = 69;
    pub const NVLINK_ERROR: u32 = 74;
    pub const GPU_FALLEN_OFF_BUS: u32 = 79;
    /// Stock 580.178.04 GM107/Pascal/Volta PBDMA pushbuffer CRC mismatch (`PPBDMA_INTR_0` bit 19).
    pub const PBDMA_PUSHBUFFER_CRC_MISMATCH: u32 = 80;
    pub const HIGH_SINGLE_BIT_ECC: u32 = 92;
    /// `_nv041422rm`: `0x5e` (Contained ECC / GSP-RISCV fatal containment error).
    pub const CONTAINED_ERROR: u32 = 94;
    pub const UNCONTAINED_ERROR: u32 = 95;
}

/// Decodes `NV2080_CTRL_CMD_RC_GET_WATCHDOG_INFO` (`0x20802209`, `_nv058615rm`) status flags
/// from `KernelRc + 0x148` (`bit 0 = initialized`, `bit 1 = disabled`) and GPU active state.
pub const fn rc_watchdog_status(krc_flags: u32, gpu_active: bool) -> u32 {
    let mut out = 0u32;
    if (krc_flags & 1) != 0 {
        out |= 4; // INITIALIZED
    }
    if (krc_flags & 2) != 0 {
        out |= 1; // DISABLED
    }
    if (krc_flags & 3) == 1 && gpu_active {
        out |= 2; // RUNNING
    }
    out
}

/// Watchdog state-transition operations accepted by `_nv042163rm` (`param_3 = 10..=14`).
pub mod watchdog_op {
    pub const ENABLE: u32 = 10;
    pub const DISABLE: u32 = 11;
    pub const RELEASE: u32 = 12;
    pub const RESET: u32 = 13;
    pub const SOFT_DISABLE: u32 = 14;
}

/// Per-subdevice RC watchdog request state (`subdev + 0x689..0x68b` in `_nv042163rm`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RcWatchdogClientState {
    pub enable: u8,
    pub disable: u8,
    pub soft_disable: u8,
}

/// Exact `_nv042163rm` (`KernelRc` watchdog refcount & `flags` state machine).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RcWatchdogState {
    pub enable_count: i32,
    pub disable_count: i32,
    pub soft_disable_count: i32,
    /// `KernelRc + 0x148`: bit 0 = INITIALIZED, bit 1 = DISABLED.
    pub flags: u32,
}

impl RcWatchdogState {
    /// Applies `_nv042163rm` watchdog state transition `op` (`10..=14`) for `client`.
    /// Returns `Err(0x1f)` (`NV_ERR_INVALID_ARGUMENT`) for out-of-range `op`,
    /// `Err(0x63)` (`NV_ERR_STATE_IN_USE`) for conflicting enable/disable requests.
    pub fn change_state(&mut self, client: &mut RcWatchdogClientState, op: u32) -> Result<(), u32> {
        let idx = op.wrapping_sub(10);
        if idx > 4 {
            return Err(0x1f);
        }
        // Lookup tables at nv-kernel.o_binary 0x5e6dd82 / 0x5e6dd7d / 0x5e6dd78
        const B_ENABLE: [u8; 5] = [1, 0, 0, 0, 0];
        const B_DISABLE: [u8; 5] = [0, 1, 0, 0, 0];
        const B_SOFT_DISABLE: [u8; 5] = [0, 0, 0, 0, 1];
        let b_en = B_ENABLE[idx as usize];
        let b_dis = B_DISABLE[idx as usize];
        let b_soft = B_SOFT_DISABLE[idx as usize];

        let prev_en = self.enable_count;
        let prev_dis = self.disable_count;
        let prev_soft = self.soft_disable_count;

        if (prev_dis != 0 && b_en != 0) || (b_dis != 0 && prev_en != 0) {
            return Err(0x63); // NV_ERR_STATE_IN_USE
        }

        if client.enable == 0 && (b_en & 1) != 0 {
            self.enable_count += 1;
        } else if client.enable != 0 && (b_en & 1) == 0 {
            self.enable_count -= 1;
        }

        if client.disable == 0 && (b_dis & 1) != 0 {
            self.disable_count += 1;
        } else if client.disable != 0 && (b_dis & 1) == 0 {
            self.disable_count -= 1;
        }

        if client.soft_disable == 0 && (b_soft & 1) != 0 {
            self.soft_disable_count += 1;
        } else if client.soft_disable != 0 && (b_soft & 1) == 0 {
            self.soft_disable_count -= 1;
        }

        client.enable = b_en;
        client.disable = b_dis;
        client.soft_disable = b_soft;

        if self.enable_count == 1 && prev_en == 0 && self.disable_count == 0 {
            self.flags &= !2;
            return Ok(());
        }
        if self.disable_count == 1 && prev_dis == 0 && self.enable_count == 0 {
            self.flags |= 2;
            return Ok(());
        }
        if self.enable_count != 0 || self.disable_count != 0 {
            return Ok(());
        }
        if prev_en < 1 && prev_soft != 0 {
            return Ok(());
        }
        if self.soft_disable_count < 1 {
            return Ok(());
        }
        self.flags |= 2;
        Ok(())
    }
}

/// Scope of recovery required for an observed hardware error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoveryScope {
    /// Isolate and reset only the faulting channel / TSG.
    ChannelReset,
    /// Reset the owning engine (e.g. PGRAPH/CE) and all channels bound to it.
    EngineReset,
    /// GPU-wide containment / full-chip reset required (uncontained ECC or bus loss).
    GpuResetRequired,
}

/// Classifies an Xid error into its 580.178.04 recovery scope.
pub const fn recovery_scope(xid_code: u32) -> RecoveryScope {
    match xid_code {
        xid::FIFO_METHOD_ERROR
        | xid::FIFO_SW_METHOD_ERROR
        | xid::GR_EXCEPTION
        | xid::FIFO_MMU_FAULT
        | xid::PBDMA_ERROR
        | xid::PBDMA_PUSHBUFFER_CRC_MISMATCH
        | xid::RESET_CHANNEL_VERIF_ERROR
        | xid::PREEMPTIVE_REMOVAL
        | xid::GR_CLASS_ERROR
        | xid::CONTAINED_ERROR => RecoveryScope::ChannelReset,
        xid::NVLINK_ERROR => RecoveryScope::EngineReset,
        xid::DOUBLE_BIT_ECC
        | xid::GPU_FALLEN_OFF_BUS
        | xid::UNCONTAINED_ERROR
        | xid::ROW_REMAPPER_FAILURE => RecoveryScope::GpuResetRequired,
        _ => RecoveryScope::ChannelReset,
    }
}

/// Deterministic channel isolation and recovery progression for one faulting channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoveryPhase {
    Idle,
    ChannelDisabled,
    TsgPreempted,
    FaultsCancelled,
    NotifierWritten,
    Recovered,
    NeedsGpuReset,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChannelRecovery {
    pub xid_code: u32,
    pub channel_id: u32,
    pub tsg_id: u32,
    pub scope: RecoveryScope,
    pub phase: RecoveryPhase,
}

impl ChannelRecovery {
    pub const fn begin(xid_code: u32, channel_id: u32, tsg_id: u32) -> Self {
        let scope = recovery_scope(xid_code);
        let phase = match scope {
            RecoveryScope::GpuResetRequired => RecoveryPhase::NeedsGpuReset,
            RecoveryScope::ChannelReset | RecoveryScope::EngineReset => RecoveryPhase::Idle,
        };
        Self {
            xid_code,
            channel_id,
            tsg_id,
            scope,
            phase,
        }
    }

    /// Advances the channel recovery state machine one deterministic step.
    pub fn advance(&mut self) -> RecoveryPhase {
        self.phase = match self.phase {
            RecoveryPhase::Idle => RecoveryPhase::ChannelDisabled,
            RecoveryPhase::ChannelDisabled => RecoveryPhase::TsgPreempted,
            RecoveryPhase::TsgPreempted => RecoveryPhase::FaultsCancelled,
            RecoveryPhase::FaultsCancelled => RecoveryPhase::NotifierWritten,
            RecoveryPhase::NotifierWritten => RecoveryPhase::Recovered,
            RecoveryPhase::Recovered => RecoveryPhase::Recovered,
            RecoveryPhase::NeedsGpuReset => RecoveryPhase::NeedsGpuReset,
        };
        self.phase
    }
}

// ============================================================================
// ECC Row-Remapping & InfoROM State Machine (580.178.04 `_nv036978rm`, `_nv037111rm`)
// ============================================================================

/// Maximum reserved rows per DRAM bank in 580.178.04 `_nv037111rm` (`if 7 < uVar9 => 0x1a`).
pub const MAX_RESERVED_ROWS_PER_BANK: u32 = 8;

/// Row-remapping cause code matching `_nv036978rm` (`3 - (is_sbe ? 1 : 0)` -> `2` = SBE, `3` = DBE).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowRemapCause {
    None = 0,
    Manual = 1,
    SingleBitEcc = 2,
    DoubleBitEcc = 3,
}

/// Decoded InfoROM row-remapper entry matching `_nv037111rm` bitfields:
/// `meta & 0x1f` = FBPA partition, `(meta >> 5) & 3` = subpartition, `cause & 7` = cause.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RowRemapEntry {
    pub fbpa: u8,
    pub subpartition: u8,
    pub bank: u16,
    pub row: u32,
    pub column: u16,
    pub cause: u8,
    pub pending_activation: bool,
    pub is_reserved: bool,
    pub timestamp_sec: u32,
}

impl RowRemapEntry {
    /// Decodes the packed InfoROM metadata word matching `_nv037111rm` (`& 0x1f`, `>> 5 & 3`).
    pub const fn decode_inforom_meta(meta_word: u32, cause_byte: u8) -> (u8, u8, u8) {
        let fbpa = (meta_word & 0x1f) as u8;
        let subpartition = ((meta_word >> 5) & 0x03) as u8;
        let cause = cause_byte & 0x07;
        (fbpa, subpartition, cause)
    }

    /// Encodes `(fbpa, subpartition)` back into the packed InfoROM metadata word.
    pub const fn encode_inforom_meta(fbpa: u8, subpartition: u8) -> u32 {
        ((fbpa as u32) & 0x1f) | (((subpartition as u32) & 0x03) << 5)
    }
}

/// Result of attempting to remap a DRAM row (`_nv036978rm` + `_nv037111rm`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowRemapOutcome {
    pub status: u32,
    pub xid_emitted: Option<u32>,
    pub bank_used_rows: u32,
}

/// Fixed-capacity InfoROM row-remapper table (up to 64 entries, `#![no_std]`).
#[derive(Clone, Copy, Debug)]
pub struct RowRemapperTable {
    pub entries: [RowRemapEntry; 64],
    pub count: usize,
    pub max_entries: usize,
    pub remapping_pending: bool,
    pub remapping_failure: bool,
}

impl RowRemapperTable {
    pub const fn new(max_entries: usize) -> Self {
        let cap = if max_entries > 64 { 64 } else { max_entries };
        Self {
            entries: [RowRemapEntry {
                fbpa: 0,
                subpartition: 0,
                bank: 0,
                row: 0,
                column: 0,
                cause: 0,
                pending_activation: false,
                is_reserved: false,
                timestamp_sec: 0,
            }; 64],
            count: 0,
            max_entries: cap,
            remapping_pending: false,
            remapping_failure: false,
        }
    }

    /// Evaluates `_nv037111rm` + `_nv036978rm` rules to mark a DRAM row for remapping.
    /// - Table full (`count == max_entries`, checked before pending/reserved scans at
    ///   `_nv037111rm+0x9f`) -> `status = 0x1a` (`NV_ERR_INSUFFICIENT_RESOURCES`), no Xid 64,
    ///   does not set `remapping_failure`, `bank_used_rows = 0` (stock leaves `*p_bank_used`
    ///   unwritten on this early exit).
    /// - Duplicate pending row -> `status = 0x3f` (`NV_ERR_BUSY_RETRY`); emits Xid 64 (and sets
    ///   `remapping_failure`) only if both incoming and existing causes are `DoubleBitEcc` (`3`).
    /// - Attempting to remap a reserved row -> `status = 0x40` (`NV_ERR_INVALID_STATE`); emits
    ///   Xid 64 (and sets `remapping_failure`) only if incoming cause is `DoubleBitEcc` (`3`).
    /// - Bank already has `>= 8` remapped rows (`7 < used`) -> `status = 0x1a`, emits Xid 64 and
    ///   sets `remapping_failure` regardless of `cause`.
    /// - Otherwise inserts pending entry, sets `remapping_pending = true`, emits Xid 63.
    pub fn mark_row_for_remap(
        &mut self,
        fbpa: u8,
        subpartition: u8,
        bank: u16,
        row: u32,
        cause: RowRemapCause,
        timestamp_sec: u32,
    ) -> RowRemapOutcome {
        let cause_u8 = cause as u8;
        let limit = self.count.min(self.entries.len());
        let cap = self.max_entries.min(self.entries.len());

        // `_nv037111rm` (`0x78b11f` -> `0x78b4c6`) checks table-full before scanning
        // pending or reserved entries and returns `0x1a` without Xid 64 / notifier `0xbd`.
        if limit >= cap {
            return RowRemapOutcome {
                status: 0x1a,
                xid_emitted: None,
                bank_used_rows: 0,
            };
        }

        let mut bank_used = 0u32;
        let mut i = 0usize;
        while i < limit {
            let e = self.entries[i];
            if e.fbpa == fbpa && e.subpartition == subpartition && e.bank == bank {
                bank_used += 1;
                if e.row == row {
                    if e.is_reserved {
                        let xid_emitted = if cause_u8 == 3 {
                            self.remapping_failure = true;
                            Some(xid::ROW_REMAPPER_FAILURE)
                        } else {
                            None
                        };
                        return RowRemapOutcome {
                            status: 0x40,
                            xid_emitted,
                            bank_used_rows: bank_used,
                        };
                    }
                    if e.pending_activation {
                        let xid_emitted = if cause_u8 == 3 && (e.cause & 7) == 3 {
                            self.remapping_failure = true;
                            Some(xid::ROW_REMAPPER_FAILURE)
                        } else {
                            None
                        };
                        return RowRemapOutcome {
                            status: 0x3f,
                            xid_emitted,
                            bank_used_rows: bank_used,
                        };
                    }
                }
            }
            i += 1;
        }

        // `_nv037111rm` (`0x78b415` -> `0x78b467`): bank exhaustion emits Xid 64 + notifier `0xbd`
        // regardless of cause.
        if bank_used >= MAX_RESERVED_ROWS_PER_BANK {
            self.remapping_failure = true;
            return RowRemapOutcome {
                status: 0x1a,
                xid_emitted: Some(xid::ROW_REMAPPER_FAILURE),
                bank_used_rows: bank_used,
            };
        }

        self.entries[limit] = RowRemapEntry {
            fbpa,
            subpartition,
            bank,
            row,
            column: 0,
            cause: cause_u8,
            pending_activation: true,
            is_reserved: false,
            timestamp_sec,
        };
        self.count = limit + 1;
        self.remapping_pending = true;
        RowRemapOutcome {
            status: 0,
            xid_emitted: Some(xid::ROW_REMAPPER_EVENT),
            bank_used_rows: bank_used + 1,
        }
    }

    /// Activates all pending remapped rows across a GPU reset.
    pub fn activate_pending_on_reset(&mut self) -> usize {
        let mut activated = 0usize;
        let mut i = 0usize;
        while i < self.count {
            if self.entries[i].pending_activation {
                self.entries[i].pending_activation = false;
                self.entries[i].is_reserved = true;
                activated += 1;
            }
            i += 1;
        }
        self.remapping_pending = false;
        activated
    }
}

// ============================================================================
// PCIe AER Error Recovery (580.178.04 `_nv057411rm` `0x20801813` + PCIe AER)
// ============================================================================

/// Standard PCIe AER Uncorrectable Error Status bits (PCIe Cap `0x04`).
pub mod aer_uncorr {
    pub const DLP: u32 = 1 << 4;
    pub const SURPRISE_DOWN: u32 = 1 << 5;
    pub const POISONED_TLP: u32 = 1 << 12;
    pub const FCP: u32 = 1 << 13;
    pub const COMPLETION_TIMEOUT: u32 = 1 << 14;
    pub const COMPLETER_ABORT: u32 = 1 << 15;
    pub const UNEXPECTED_COMPLETION: u32 = 1 << 16;
    pub const RECEIVER_OVERFLOW: u32 = 1 << 17;
    pub const MALFORMED_TLP: u32 = 1 << 18;
    pub const ECRC: u32 = 1 << 19;
    pub const UNSUPPORTED_REQUEST: u32 = 1 << 20;
    pub const FATAL_MASK: u32 = DLP | SURPRISE_DOWN | FCP | RECEIVER_OVERFLOW | MALFORMED_TLP;
}

/// Standard PCIe AER Correctable Error Status bits (PCIe Cap `0x10`).
pub mod aer_corr {
    pub const RECEIVER_ERROR: u32 = 1 << 0;
    pub const BAD_TLP: u32 = 1 << 6;
    pub const BAD_DLLP: u32 = 1 << 7;
    pub const REPLAY_NUM_ROLLOVER: u32 = 1 << 8;
    pub const REPLAY_TIMER_TIMEOUT: u32 = 1 << 12;
    pub const ADVISORY_NONFATAL: u32 = 1 << 13;
}

/// Exact `_nv057411rm` (`0x20801813`) bit-index to BIF counter ID mapping:
/// bits `0..=27` map to `1..=28`, bit `28` maps to `0x1e` (skipping `0x1d`),
/// bit `29` maps to `0x1f`, bit `30` maps to `0x20`.
pub const fn bif_counter_id_for_bit(bit: u32) -> Option<u32> {
    if bit <= 27 {
        Some(bit + 1)
    } else if bit <= 30 {
        Some(bit + 2)
    } else {
        None
    }
}

/// PCIe AER error severity classification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PcieAerSeverity {
    Correctable,
    UncorrectableNonFatal,
    UncorrectableFatal,
}

/// PCIe AER recovery action matching Linux `pci_ers_result` / RM BIF recovery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PcieAerRecoveryState {
    Normal,
    CorrectableCleared,
    NeedReset,
    SlotResetDone,
    Recovered,
    Disconnected,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PcieAerTracker {
    pub correctable_count: u32,
    pub nonfatal_count: u32,
    pub fatal_count: u32,
    pub last_uncorr_status: u32,
    pub last_corr_status: u32,
    pub recovery_state: u8, // 0=Normal, 1=CorrectableCleared, 2=NeedReset, 3=SlotResetDone, 4=Recovered, 5=Disconnected
}

impl PcieAerTracker {
    pub const fn new() -> Self {
        Self {
            correctable_count: 0,
            nonfatal_count: 0,
            fatal_count: 0,
            last_uncorr_status: 0,
            last_corr_status: 0,
            recovery_state: 0,
        }
    }

    pub const fn state(&self) -> PcieAerRecoveryState {
        match self.recovery_state {
            0 => PcieAerRecoveryState::Normal,
            1 => PcieAerRecoveryState::CorrectableCleared,
            2 => PcieAerRecoveryState::NeedReset,
            3 => PcieAerRecoveryState::SlotResetDone,
            4 => PcieAerRecoveryState::Recovered,
            _ => PcieAerRecoveryState::Disconnected,
        }
    }

    /// Classifies an AER event from `(uncorr_status, corr_status)` and transitions state.
    pub fn on_error_detected(
        &mut self,
        uncorr_status: u32,
        corr_status: u32,
    ) -> (PcieAerSeverity, PcieAerRecoveryState) {
        self.last_uncorr_status = uncorr_status;
        self.last_corr_status = corr_status;
        if (uncorr_status & aer_uncorr::SURPRISE_DOWN) != 0 {
            self.fatal_count = self.fatal_count.saturating_add(1);
            self.recovery_state = 5; // Disconnected
            (
                PcieAerSeverity::UncorrectableFatal,
                PcieAerRecoveryState::Disconnected,
            )
        } else if (uncorr_status & aer_uncorr::FATAL_MASK) != 0 {
            self.fatal_count = self.fatal_count.saturating_add(1);
            self.recovery_state = 2; // NeedReset
            (
                PcieAerSeverity::UncorrectableFatal,
                PcieAerRecoveryState::NeedReset,
            )
        } else if uncorr_status != 0 {
            self.nonfatal_count = self.nonfatal_count.saturating_add(1);
            self.recovery_state = 2; // NeedReset
            (
                PcieAerSeverity::UncorrectableNonFatal,
                PcieAerRecoveryState::NeedReset,
            )
        } else if corr_status != 0 {
            self.correctable_count = self.correctable_count.saturating_add(1);
            self.recovery_state = 1; // CorrectableCleared
            (
                PcieAerSeverity::Correctable,
                PcieAerRecoveryState::CorrectableCleared,
            )
        } else {
            (PcieAerSeverity::Correctable, self.state())
        }
    }

    pub fn on_slot_reset(&mut self) -> PcieAerRecoveryState {
        if self.recovery_state == 2 {
            self.recovery_state = 3; // SlotResetDone
        }
        self.state()
    }

    pub fn on_resume(&mut self) -> PcieAerRecoveryState {
        if self.recovery_state == 3 || self.recovery_state == 1 {
            self.recovery_state = 4; // Recovered
        }
        self.state()
    }
}

// ============================================================================
// MIG / SMC (`KMIGMGR`) Partitioning & Swizzle IDs (Ampere–Blackwell, GV100-faithful)
// ============================================================================

/// Standard NVIDIA MIG GPU Instance (GI) partition profiles (Ampere A100 / Hopper H100 / Blackwell B200).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MigGiProfile {
    /// Full GPU (`7g`, 1x span of 8 memory slices, swizzle ID 0).
    Profile7g = 0,
    /// Half GPU (`4g`, 4 memory slices, swizzle ID 1).
    Profile4g = 1,
    /// Half GPU (`3g`, 4 memory slices, swizzle IDs 1..=2).
    Profile3g = 2,
    /// Quarter GPU (`2g`, 2 memory slices, swizzle IDs 3..=6).
    Profile2g = 3,
    /// Eighth GPU (`1g`, 1 memory slice, swizzle IDs 7..=14).
    Profile1g = 4,
}

/// GPU Instance descriptor matching `KMIGMGR` `_nv041774rm` (`0x48`-byte table entry core fields).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MigGpuInstance {
    pub swizzle_id: u32,
    pub gi_id: u32,
    pub profile: u8,
    pub gpc_mask: u32,
    pub mem_slice_mask: u8,
    pub compute_instance_mask: u8,
    pub valid: bool,
}

/// Compute Instance (CI) descriptor inside a GPU Instance (`_nv057791rm` `0x208001a0`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MigComputeInstance {
    pub ci_id: u32,
    pub gi_swizzle_id: u32,
    pub gpc_count: u8,
    pub gpc_mask: u32,
    pub valid: bool,
}

/// `KMIGMGR` state machine matching 580.178.04 `_nv041838rm` / `_nv041774rm` / `_nv057844rm`.
#[derive(Clone, Copy, Debug)]
pub struct KernelMigManager {
    /// Hardware MIG capability (`gpu + 0x92d`): `false` on GV100, `true` on Ampere+.
    pub hw_supported: bool,
    /// MIG mode enabled (`kmigmgr + 0x3eb0`).
    pub mig_enabled: bool,
    /// Static info initialized (`kmigmgr + 0x1e8 != NULL`).
    pub static_info_ready: bool,
    /// Active partition mask (`kmigmgr + 0x3eb8 != 0`).
    pub active_swizzle_mask: u64,
    /// Allocated memory-slice bitmask (bits 0..7 = 8 memory slices).
    pub used_mem_slices: u8,
    /// Up to 8 GPU Instances (matching `8 < uVar6` in `_nv057791rm`).
    pub instances: [MigGpuInstance; 8],
    pub instance_count: usize,
    /// Up to 8 Compute Instances.
    pub compute_instances: [MigComputeInstance; 8],
    pub ci_count: usize,
}

impl KernelMigManager {
    /// Hardware-faithful GV100 default: MIG unsupported & disabled.
    pub const fn gv100_disabled() -> Self {
        Self::new(false)
    }

    /// Creates a `KernelMigManager` for the given architecture capability.
    pub const fn new(hw_supported: bool) -> Self {
        Self {
            hw_supported,
            mig_enabled: false,
            static_info_ready: hw_supported,
            active_swizzle_mask: 0,
            used_mem_slices: 0,
            instances: [MigGpuInstance {
                swizzle_id: 0,
                gi_id: 0,
                profile: 0,
                gpc_mask: 0,
                mem_slice_mask: 0,
                compute_instance_mask: 0,
                valid: false,
            }; 8],
            instance_count: 0,
            compute_instances: [MigComputeInstance {
                ci_id: 0,
                gi_swizzle_id: 0,
                gpc_count: 0,
                gpc_mask: 0,
                valid: false,
            }; 8],
            ci_count: 0,
        }
    }

    /// Exact `_nv041838rm` (`kmigmgrIsMIGEnabled` / active check):
    /// returns `true` iff `hw_supported && mig_enabled && active_swizzle_mask != 0`.
    pub const fn is_mig_active(&self) -> bool {
        self.hw_supported && self.mig_enabled && self.active_swizzle_mask != 0
    }

    /// Returns `(mem_slice_mask, gpc_mask)` for a standard Ampere/Hopper swizzle ID (`0..=14`).
    pub const fn swizzle_id_resources(swizzle_id: u32) -> Option<(u8, u32)> {
        match swizzle_id {
            0 => Some((0xff, 0x7f)), // 7g: all 8 slices, 7 GPCs
            1 => Some((0x0f, 0x0f)), // 4g/3g lower half: slices 0..3, GPCs 0..3
            2 => Some((0xf0, 0x70)), // 3g upper half: slices 4..7, GPCs 4..6
            3 => Some((0x03, 0x03)), // 2g slot 0: slices 0..1, GPCs 0..1
            4 => Some((0x0c, 0x0c)), // 2g slot 1: slices 2..3, GPCs 2..3
            5 => Some((0x30, 0x30)), // 2g slot 2: slices 4..5, GPCs 4..5
            6 => Some((0xc0, 0x40)), // 2g slot 3: slices 6..7, GPC 6
            7..=14 => {
                let idx = swizzle_id - 7;
                let slice_bit = 1u8 << idx;
                let gpc_bit = if idx < 7 { 1u32 << idx } else { 0 };
                Some((slice_bit, gpc_bit))
            }
            _ => None,
        }
    }

    /// Enables MIG mode (returns `NV_ERR_NOT_SUPPORTED` `0x56` on GV100).
    pub fn set_mig_mode(&mut self, enable: bool) -> Result<(), u32> {
        if !self.hw_supported {
            return Err(0x56);
        }
        if !enable && self.instance_count != 0 {
            return Err(0x63); // NV_ERR_STATE_IN_USE
        }
        self.mig_enabled = enable;
        Ok(())
    }

    /// Creates a GPU Instance at `swizzle_id` with non-overlapping memory slices.
    pub fn create_gpu_instance(
        &mut self,
        swizzle_id: u32,
        profile: MigGiProfile,
    ) -> Result<MigGpuInstance, u32> {
        if !self.hw_supported || !self.mig_enabled {
            return Err(0x56);
        }
        if !self.static_info_ready {
            return Err(0x40);
        }
        if self.instance_count >= 8 {
            return Err(0x1a);
        }
        let Some((slice_mask, gpc_mask)) = Self::swizzle_id_resources(swizzle_id) else {
            return Err(0x1f);
        };
        if (self.used_mem_slices & slice_mask) != 0 {
            return Err(0x63); // NV_ERR_STATE_IN_USE (overlapping slice)
        }
        let mut slot_idx = None;
        let mut i = 0usize;
        while i < self.instances.len() {
            if !self.instances[i].valid {
                slot_idx = Some(i);
                break;
            }
            i += 1;
        }
        let Some(idx) = slot_idx else {
            return Err(0x1a);
        };
        let gi = MigGpuInstance {
            swizzle_id,
            gi_id: idx as u32,
            profile: profile as u8,
            gpc_mask,
            mem_slice_mask: slice_mask,
            compute_instance_mask: 0,
            valid: true,
        };
        self.instances[idx] = gi;
        self.instance_count += 1;
        self.used_mem_slices |= slice_mask;
        self.active_swizzle_mask |= 1u64 << swizzle_id;
        Ok(gi)
    }

    /// Exact `_nv041774rm` (`kmigmgrGetPartitionBySwizzleId`):
    /// returns `Err(0x40)` if static info not ready, `Ok(gi)` if found, `Err(0x57)` if not found.
    pub const fn get_partition_by_swizzle_id(
        &self,
        swizzle_id: u32,
    ) -> Result<MigGpuInstance, u32> {
        if !self.static_info_ready {
            return Err(0x40);
        }
        let mut i = 0usize;
        while i < self.instances.len() {
            if self.instances[i].valid && self.instances[i].swizzle_id == swizzle_id {
                return Ok(self.instances[i]);
            }
            i += 1;
        }
        Err(0x57) // NV_ERR_OBJECT_NOT_FOUND
    }

    /// Creates a Compute Instance inside an existing GPU Instance.
    pub fn create_compute_instance(
        &mut self,
        gi_swizzle_id: u32,
        gpc_count: u8,
    ) -> Result<MigComputeInstance, u32> {
        if !self.static_info_ready {
            return Err(0x40);
        }
        let mut gi_idx = None;
        let mut i = 0usize;
        while i < self.instances.len() {
            if self.instances[i].valid && self.instances[i].swizzle_id == gi_swizzle_id {
                gi_idx = Some(i);
                break;
            }
            i += 1;
        }
        let Some(gi_idx) = gi_idx else {
            return Err(0x57);
        };
        if self.ci_count >= self.compute_instances.len() || gpc_count == 0 {
            return Err(0x1f);
        }
        let gi = self.instances[gi_idx];
        let available_gpcs = gi.gpc_mask.count_ones() as u8;
        let mut used_gpcs = 0u8;
        let mut slot_idx = None;
        let mut j = 0usize;
        while j < self.compute_instances.len() {
            let c = self.compute_instances[j];
            if c.valid && c.gi_swizzle_id == gi_swizzle_id {
                used_gpcs = used_gpcs.saturating_add(c.gpc_count);
            } else if !c.valid && slot_idx.is_none() {
                slot_idx = Some(j);
            }
            j += 1;
        }
        if used_gpcs.saturating_add(gpc_count) > available_gpcs {
            return Err(0x1a);
        }
        let Some(ci_slot) = slot_idx else {
            return Err(0x1a);
        };
        let ci = MigComputeInstance {
            ci_id: ci_slot as u32,
            gi_swizzle_id,
            gpc_count,
            gpc_mask: gi.gpc_mask,
            valid: true,
        };
        self.compute_instances[ci_slot] = ci;
        self.ci_count += 1;
        self.instances[gi_idx].compute_instance_mask |= 1u8 << ci_slot;
        Ok(ci)
    }

    /// Destroys a Compute Instance belonging to `gi_swizzle_id`.
    pub fn destroy_compute_instance(&mut self, gi_swizzle_id: u32, ci_id: u32) -> Result<(), u32> {
        let mut found = None;
        let mut i = 0usize;
        while i < self.compute_instances.len() {
            let c = self.compute_instances[i];
            if c.valid && c.gi_swizzle_id == gi_swizzle_id && c.ci_id == ci_id {
                found = Some(i);
                break;
            }
            i += 1;
        }
        let Some(ci_slot) = found else {
            return Err(0x57);
        };
        self.compute_instances[ci_slot].valid = false;
        self.ci_count = self.ci_count.saturating_sub(1);
        let mut g = 0usize;
        while g < self.instances.len() {
            if self.instances[g].valid && self.instances[g].swizzle_id == gi_swizzle_id {
                self.instances[g].compute_instance_mask &= !(1u8 << ci_slot);
                break;
            }
            g += 1;
        }
        Ok(())
    }

    /// Destroys a GPU Instance by `swizzle_id` once all of its Compute Instances are gone.
    pub fn destroy_gpu_instance(&mut self, swizzle_id: u32) -> Result<(), u32> {
        let mut gi_idx = None;
        let mut i = 0usize;
        while i < self.instances.len() {
            if self.instances[i].valid && self.instances[i].swizzle_id == swizzle_id {
                gi_idx = Some(i);
                break;
            }
            i += 1;
        }
        let Some(idx) = gi_idx else {
            return Err(0x57);
        };
        if self.instances[idx].compute_instance_mask != 0 {
            return Err(0x63); // NV_ERR_STATE_IN_USE
        }
        let slice_mask = self.instances[idx].mem_slice_mask;
        self.instances[idx].valid = false;
        self.instance_count = self.instance_count.saturating_sub(1);
        self.used_mem_slices &= !slice_mask;
        self.active_swizzle_mask &= !(1u64 << swizzle_id);
        Ok(())
    }
}

// ============================================================================
// GPUDirect RDMA (`rm_p2p_get_pages` / `put_pages` / `dma_map_pages`) — UNLOCKED
// ============================================================================

/// GPUDirect RDMA page-table entry matching `rm_p2p_get_pages` (`0x6ed8930`)
/// and `rm_p2p_dma_map_pages` (`0x6ed8180`), with artificial brand/OS-flag (`0x2f7`/`0x2f8`)
/// restrictions UNLOCKED.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RdmaPageTable {
    pub token: u64,
    pub va_space: u32,
    pub gpu_va: u64,
    pub page_size: u64,
    pub persistent: bool,
    pub page_count: usize,
    pub phys_pages: [u64; 32],
    pub dma_mapped: bool,
    pub dma_addrs: [u64; 32],
    pub active: bool,
}

/// Fixed-capacity GPUDirect RDMA registry (no-std, zero heap allocation).
#[derive(Clone, Copy, Debug)]
pub struct GpuDirectRdmaRegistry {
    pub tables: [RdmaPageTable; 8],
    pub next_token: u64,
}

impl Default for GpuDirectRdmaRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl GpuDirectRdmaRegistry {
    pub const fn new() -> Self {
        Self {
            tables: [RdmaPageTable {
                token: 0,
                va_space: 0,
                gpu_va: 0,
                page_size: 0,
                persistent: false,
                page_count: 0,
                phys_pages: [0; 32],
                dma_mapped: false,
                dma_addrs: [0; 32],
                active: false,
            }; 8],
            next_token: 1,
        }
    }

    /// Pins GPU VRAM pages for GPUDirect RDMA (`rm_p2p_get_pages` / `rm_p2p_get_pages_persistent`).
    /// Deliberately does NOT enforce NVIDIA's artificial `0x2f7 && !0x2f8 -> 0x56` brand block.
    pub fn get_pages(
        &mut self,
        va_space: u32,
        gpu_va: u64,
        page_size: u64,
        phys_pages: &[u64],
        persistent: bool,
    ) -> Result<u64, u32> {
        if page_size == 0
            || !page_size.is_power_of_two()
            || phys_pages.is_empty()
            || phys_pages.len() > 32
        {
            return Err(0x1f); // NV_ERR_INVALID_ARGUMENT
        }
        let mut slot = None;
        let mut i = 0usize;
        while i < self.tables.len() {
            if !self.tables[i].active {
                slot = Some(i);
                break;
            }
            i += 1;
        }
        let Some(idx) = slot else {
            return Err(0x1a); // NV_ERR_INSUFFICIENT_RESOURCES
        };
        let token = self.next_token;
        self.next_token = self.next_token.wrapping_add(1).max(1);
        let t = &mut self.tables[idx];
        t.token = token;
        t.va_space = va_space;
        t.gpu_va = gpu_va;
        t.page_size = page_size;
        t.persistent = persistent;
        t.page_count = phys_pages.len();
        let mut j = 0usize;
        while j < phys_pages.len() {
            t.phys_pages[j] = phys_pages[j];
            t.dma_addrs[j] = 0;
            j += 1;
        }
        t.dma_mapped = false;
        t.active = true;
        Ok(token)
    }

    /// Maps pinned RDMA pages for a peer PCIe device matching `rm_p2p_dma_map_pages` (`0x6ed8180`):
    /// - Rejects `page_size < os_page_size` with `0x1f` (`NV_ERR_INVALID_ARGUMENT`).
    /// - Expands each `page_size` page into `pages_per_entry = page_size / os_page_size` OS pages,
    ///   maps each via `map_os_page`, verifies DMA contiguity within each `page_size` entry
    ///   (`next != prev + os_page_size => 0x40 NV_ERR_INVALID_STATE`), and records base DMA addresses.
    pub fn dma_map_pages<F>(
        &mut self,
        token: u64,
        os_page_size: u64,
        mut map_os_page: F,
    ) -> Result<usize, u32>
    where
        F: FnMut(u64) -> Result<u64, u32>,
    {
        if os_page_size == 0 || !os_page_size.is_power_of_two() {
            return Err(0x1f);
        }
        let mut found = None;
        let mut i = 0usize;
        while i < self.tables.len() {
            if self.tables[i].active && self.tables[i].token == token {
                found = Some(i);
                break;
            }
            i += 1;
        }
        let Some(idx) = found else {
            return Err(0x57); // NV_ERR_OBJECT_NOT_FOUND
        };
        let t = &mut self.tables[idx];
        if t.page_size < os_page_size {
            return Err(0x1f);
        }
        let sub_pages = t.page_size / os_page_size;
        t.dma_mapped = false;
        let mut p = 0usize;
        while p < t.page_count {
            let base_phys = t.phys_pages[p];
            let first_dma = match map_os_page(base_phys) {
                Ok(v) => v,
                Err(e) => {
                    for slot in &mut t.dma_addrs[..p] {
                        *slot = 0;
                    }
                    return Err(e);
                }
            };
            let mut prev_dma = first_dma;
            let mut s = 1u64;
            while s < sub_pages {
                let Some(phys) = s
                    .checked_mul(os_page_size)
                    .and_then(|off| base_phys.checked_add(off))
                else {
                    for slot in &mut t.dma_addrs[..p] {
                        *slot = 0;
                    }
                    return Err(0x1f);
                };
                let next_dma = match map_os_page(phys) {
                    Ok(v) => v,
                    Err(e) => {
                        for slot in &mut t.dma_addrs[..p] {
                            *slot = 0;
                        }
                        return Err(e);
                    }
                };
                if prev_dma.checked_add(os_page_size) != Some(next_dma) {
                    for slot in &mut t.dma_addrs[..p] {
                        *slot = 0;
                    }
                    return Err(0x40); // NV_ERR_INVALID_STATE (non-contiguous DMA range)
                }
                prev_dma = next_dma;
                s += 1;
            }
            t.dma_addrs[p] = first_dma;
            p += 1;
        }
        t.dma_mapped = true;
        Ok(t.page_count)
    }

    /// Releases a pinned RDMA page table (`rm_p2p_put_pages` `0x6ed8d40`).
    pub fn put_pages(&mut self, token: u64) -> Result<(), u32> {
        let mut i = 0usize;
        while i < self.tables.len() {
            if self.tables[i].active && self.tables[i].token == token {
                self.tables[i].active = false;
                self.tables[i].dma_mapped = false;
                self.tables[i].page_count = 0;
                return Ok(());
            }
            i += 1;
        }
        Err(0x57)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mmu_fault_follows_channel_reset_sequence() {
        let mut r = ChannelRecovery::begin(xid::FIFO_MMU_FAULT, 12, 3);
        assert_eq!(r.scope, RecoveryScope::ChannelReset);
        assert_eq!(r.advance(), RecoveryPhase::ChannelDisabled);
        assert_eq!(r.advance(), RecoveryPhase::TsgPreempted);
        assert_eq!(r.advance(), RecoveryPhase::FaultsCancelled);
        assert_eq!(r.advance(), RecoveryPhase::NotifierWritten);
        assert_eq!(r.advance(), RecoveryPhase::Recovered);
    }

    #[test]
    fn uncontained_ecc_escalates_immediately_to_gpu_reset() {
        let mut r = ChannelRecovery::begin(xid::UNCONTAINED_ERROR, 0, 0);
        assert_eq!(xid::ROW_REMAPPER_EVENT, 63);
        assert_eq!(xid::ROW_REMAPPER_FAILURE, 64);
        assert_eq!(xid::CONTAINED_ERROR, 94);
        assert_eq!(xid::UNCONTAINED_ERROR, 95);
        assert_eq!(r.scope, RecoveryScope::GpuResetRequired);
        assert_eq!(r.phase, RecoveryPhase::NeedsGpuReset);
        assert_eq!(r.advance(), RecoveryPhase::NeedsGpuReset);
        assert_eq!(
            recovery_scope(xid::ROW_REMAPPER_FAILURE),
            RecoveryScope::GpuResetRequired
        );
    }

    #[test]
    fn rc_watchdog_status_matches_nv058615rm() {
        assert_eq!(rc_watchdog_status(0, false), 0);
        assert_eq!(rc_watchdog_status(1, false), 4);
        assert_eq!(rc_watchdog_status(1, true), 6);
        assert_eq!(rc_watchdog_status(2, true), 1);
        assert_eq!(rc_watchdog_status(3, true), 5);

        let mut st = RcWatchdogState {
            flags: 3, // INITIALIZED | DISABLED
            ..Default::default()
        };
        let mut c1 = RcWatchdogClientState::default();
        let mut c2 = RcWatchdogClientState::default();
        assert_eq!(st.change_state(&mut c1, 9), Err(0x1f));
        assert_eq!(st.change_state(&mut c1, 15), Err(0x1f));
        assert_eq!(st.change_state(&mut c1, watchdog_op::ENABLE), Ok(()));
        assert_eq!((st.enable_count, st.flags), (1, 1));
        assert_eq!(st.change_state(&mut c2, watchdog_op::DISABLE), Err(0x63));
        assert_eq!(st.change_state(&mut c1, watchdog_op::RELEASE), Ok(()));
        assert_eq!(st.enable_count, 0);
        assert_eq!(st.change_state(&mut c2, watchdog_op::DISABLE), Ok(()));
        assert_eq!((st.disable_count, st.flags), (1, 3));
        assert_eq!(st.change_state(&mut c1, watchdog_op::ENABLE), Err(0x63));
        assert_eq!(st.change_state(&mut c2, watchdog_op::RELEASE), Ok(()));
        st.flags = 1;
        assert_eq!(st.change_state(&mut c1, watchdog_op::SOFT_DISABLE), Ok(()));
        assert_eq!((st.soft_disable_count, st.flags), (1, 3));
    }

    #[test]
    fn ecc_row_remapper_matches_nv036978rm_and_nv037111rm() {
        let meta = RowRemapEntry::encode_inforom_meta(7, 2);
        assert_eq!(RowRemapEntry::decode_inforom_meta(meta, 3), (7, 2, 3));

        let mut tbl = RowRemapperTable::new(16);
        for r in 0..8u32 {
            let out =
                tbl.mark_row_for_remap(1, 0, 3, 100 + r, RowRemapCause::DoubleBitEcc, 1000 + r);
            assert_eq!(out.status, 0);
            assert_eq!(out.xid_emitted, Some(xid::ROW_REMAPPER_EVENT));
            assert_eq!(out.bank_used_rows, r + 1);
        }
        // Duplicate pending row -> 0x3f + Xid 64
        let dup = tbl.mark_row_for_remap(1, 0, 3, 100, RowRemapCause::DoubleBitEcc, 2000);
        assert_eq!(dup.status, 0x3f);
        assert_eq!(dup.xid_emitted, Some(xid::ROW_REMAPPER_FAILURE));
        // 9th row in same bank -> 0x1a + Xid 64
        let full = tbl.mark_row_for_remap(1, 0, 3, 200, RowRemapCause::DoubleBitEcc, 2001);
        assert_eq!(full.status, 0x1a);
        assert_eq!(full.xid_emitted, Some(xid::ROW_REMAPPER_FAILURE));
        // Activate on reset -> reserved row remap fails with 0x40
        assert_eq!(tbl.activate_pending_on_reset(), 8);
        assert!(!tbl.remapping_pending);
        let res = tbl.mark_row_for_remap(1, 0, 3, 100, RowRemapCause::DoubleBitEcc, 3000);
        assert_eq!(res.status, 0x40);
        assert_eq!(res.xid_emitted, Some(xid::ROW_REMAPPER_FAILURE));
    }

    #[test]
    fn ecc_row_remapper_table_full_precedes_dup_and_reserved_without_xid64() {
        let mut tbl = RowRemapperTable::new(2);
        assert_eq!(
            tbl.mark_row_for_remap(1, 0, 3, 100, RowRemapCause::DoubleBitEcc, 10)
                .status,
            0
        );
        assert_eq!(
            tbl.mark_row_for_remap(1, 0, 3, 101, RowRemapCause::SingleBitEcc, 11)
                .status,
            0
        );

        for (row, cause) in [
            (200, RowRemapCause::DoubleBitEcc),
            (100, RowRemapCause::DoubleBitEcc),
        ] {
            let out = tbl.mark_row_for_remap(1, 0, 3, row, cause, 12);
            assert_eq!(out.status, 0x1a);
            assert_eq!(out.xid_emitted, None);
            assert_eq!(out.bank_used_rows, 0);
            assert!(!tbl.remapping_failure);
        }

        assert_eq!(tbl.activate_pending_on_reset(), 2);
        let res = tbl.mark_row_for_remap(1, 0, 3, 100, RowRemapCause::DoubleBitEcc, 13);
        assert_eq!(res.status, 0x1a);
        assert_eq!(res.xid_emitted, None);
        assert_eq!(res.bank_used_rows, 0);
        assert!(!tbl.remapping_failure);
    }

    #[test]
    fn ecc_row_remapper_bank_full_emits_xid64_for_sbe_and_dbe() {
        for cause in [RowRemapCause::SingleBitEcc, RowRemapCause::DoubleBitEcc] {
            let mut tbl = RowRemapperTable::new(16);
            for r in 0..7u32 {
                assert_eq!(
                    tbl.mark_row_for_remap(1, 0, 3, 100 + r, RowRemapCause::DoubleBitEcc, r)
                        .status,
                    0
                );
            }
            let eighth = tbl.mark_row_for_remap(1, 0, 3, 107, cause, 7);
            assert_eq!(eighth.status, 0);
            assert_eq!(eighth.xid_emitted, Some(xid::ROW_REMAPPER_EVENT));
            assert_eq!(eighth.bank_used_rows, 8);
            assert!(!tbl.remapping_failure);

            let ninth = tbl.mark_row_for_remap(1, 0, 3, 200, cause, 8);
            assert_eq!(ninth.status, 0x1a);
            assert_eq!(ninth.xid_emitted, Some(xid::ROW_REMAPPER_FAILURE));
            assert_eq!(ninth.bank_used_rows, 8);
            assert!(tbl.remapping_failure);
        }
    }

    #[test]
    fn ecc_row_remapper_dup_pending_and_reserved_cause_matrix() {
        let cases = [
            (
                RowRemapCause::SingleBitEcc,
                RowRemapCause::SingleBitEcc,
                false,
            ),
            (
                RowRemapCause::SingleBitEcc,
                RowRemapCause::DoubleBitEcc,
                false,
            ),
            (
                RowRemapCause::DoubleBitEcc,
                RowRemapCause::SingleBitEcc,
                false,
            ),
            (
                RowRemapCause::DoubleBitEcc,
                RowRemapCause::DoubleBitEcc,
                true,
            ),
        ];
        for (existing, incoming, expect_xid) in cases {
            let mut tbl = RowRemapperTable::new(16);
            assert_eq!(tbl.mark_row_for_remap(1, 0, 3, 100, existing, 1).status, 0);
            let dup = tbl.mark_row_for_remap(1, 0, 3, 100, incoming, 2);
            assert_eq!(dup.status, 0x3f);
            assert_eq!(
                dup.xid_emitted,
                expect_xid.then_some(xid::ROW_REMAPPER_FAILURE)
            );
            assert_eq!(tbl.remapping_failure, expect_xid);
        }

        for (cause, expect_xid) in [
            (RowRemapCause::SingleBitEcc, false),
            (RowRemapCause::DoubleBitEcc, true),
        ] {
            let mut tbl = RowRemapperTable::new(16);
            assert_eq!(
                tbl.mark_row_for_remap(1, 0, 3, 100, RowRemapCause::DoubleBitEcc, 1)
                    .status,
                0
            );
            assert_eq!(tbl.activate_pending_on_reset(), 1);
            let res = tbl.mark_row_for_remap(1, 0, 3, 100, cause, 2);
            assert_eq!(res.status, 0x40);
            assert_eq!(
                res.xid_emitted,
                expect_xid.then_some(xid::ROW_REMAPPER_FAILURE)
            );
            assert_eq!(tbl.remapping_failure, expect_xid);
        }
    }

    #[test]
    fn pcie_aer_and_bif_counter_mapping_match_nv057411rm() {
        assert_eq!(bif_counter_id_for_bit(0), Some(1));
        assert_eq!(bif_counter_id_for_bit(27), Some(28));
        assert_eq!(bif_counter_id_for_bit(28), Some(0x1e));
        assert_eq!(bif_counter_id_for_bit(29), Some(0x1f));
        assert_eq!(bif_counter_id_for_bit(30), Some(0x20));
        assert_eq!(bif_counter_id_for_bit(31), None);

        let mut aer = PcieAerTracker::new();
        assert_eq!(
            aer.on_error_detected(0, aer_corr::BAD_TLP),
            (
                PcieAerSeverity::Correctable,
                PcieAerRecoveryState::CorrectableCleared
            )
        );
        assert_eq!(aer.on_resume(), PcieAerRecoveryState::Recovered);
        assert_eq!(
            aer.on_error_detected(aer_uncorr::COMPLETION_TIMEOUT, 0),
            (
                PcieAerSeverity::UncorrectableNonFatal,
                PcieAerRecoveryState::NeedReset
            )
        );
        assert_eq!(aer.on_slot_reset(), PcieAerRecoveryState::SlotResetDone);
        assert_eq!(aer.on_resume(), PcieAerRecoveryState::Recovered);
        assert_eq!(
            aer.on_error_detected(aer_uncorr::SURPRISE_DOWN, 0),
            (
                PcieAerSeverity::UncorrectableFatal,
                PcieAerRecoveryState::Disconnected
            )
        );
    }

    #[test]
    fn mig_kmigmgr_and_gpudirect_rdma_unlocked() {
        let mut gv = KernelMigManager::gv100_disabled();
        assert!(!gv.is_mig_active());
        assert_eq!(gv.set_mig_mode(true), Err(0x56));

        let mut mig = KernelMigManager::new(true);
        assert_eq!(mig.set_mig_mode(true), Ok(()));
        let gi1 = mig.create_gpu_instance(3, MigGiProfile::Profile2g).unwrap();
        assert_eq!(gi1.mem_slice_mask, 0x03);
        assert!(mig.is_mig_active());
        assert_eq!(mig.get_partition_by_swizzle_id(3), Ok(gi1));
        assert_eq!(mig.get_partition_by_swizzle_id(4), Err(0x57));
        // Overlapping swizzle ID 1 (slices 0..3) must fail with STATE_IN_USE (0x63)
        assert_eq!(
            mig.create_gpu_instance(1, MigGiProfile::Profile4g),
            Err(0x63)
        );
        let ci = mig.create_compute_instance(3, 2).unwrap();
        assert_eq!(ci.gpc_count, 2);

        let mut rdma = GpuDirectRdmaRegistry::new();
        let tok = rdma
            .get_pages(
                1,
                0x7f00_0000_0000,
                0x10000,
                &[0x1_0000_0000, 0x1_0001_0000],
                false,
            )
            .unwrap();
        // Contiguous 64 KiB DMA mapping succeeds
        assert_eq!(
            rdma.dma_map_pages(tok, 0x1000, |p| Ok(p + 0x8000_0000)),
            Ok(2)
        );
        // Non-contiguous DMA mapping fails with 0x40 matching rm_p2p_dma_map_pages
        assert_eq!(rdma.dma_map_pages(tok, 0x1000, |p| Ok(p * 2)), Err(0x40));
        // Sub-OS page size fails with 0x1f
        assert_eq!(rdma.dma_map_pages(tok, 0x20000, Ok), Err(0x1f));
        assert_eq!(rdma.put_pages(tok), Ok(()));
        assert_eq!(rdma.put_pages(tok), Err(0x57));
    }

    #[test]
    fn mig_lifecycle_gpc_budget_aer_noop_and_rdma_rollback_work() {
        // AER zero/zero must not count as a correctable error or change state.
        let mut aer = PcieAerTracker::new();
        assert_eq!(
            aer.on_error_detected(0, 0),
            (PcieAerSeverity::Correctable, PcieAerRecoveryState::Normal)
        );
        assert_eq!(aer.correctable_count, 0);

        // MIG cumulative GPC budget & GI/CI destruction lifecycle.
        let mut mig = KernelMigManager::new(true);
        assert_eq!(mig.set_mig_mode(true), Ok(()));
        let _gi = mig.create_gpu_instance(3, MigGiProfile::Profile2g).unwrap(); // 2 GPCs
        let ci0 = mig.create_compute_instance(3, 1).unwrap();
        let ci1 = mig.create_compute_instance(3, 1).unwrap();
        // 3rd GPC exceeds GI's 2-GPC budget -> INSUFFICIENT_RESOURCES (0x1a).
        assert_eq!(mig.create_compute_instance(3, 1), Err(0x1a));
        // GI cannot be destroyed while CIs exist -> STATE_IN_USE (0x63).
        assert_eq!(mig.destroy_gpu_instance(3), Err(0x63));
        assert_eq!(mig.destroy_compute_instance(3, ci0.ci_id), Ok(()));
        assert_eq!(mig.destroy_compute_instance(3, ci1.ci_id), Ok(()));
        assert_eq!(mig.destroy_gpu_instance(3), Ok(()));
        assert_eq!(mig.set_mig_mode(false), Ok(()));

        // RDMA dma_map_pages clears partial state on non-contiguous failure and rejects overflow.
        let mut rdma = GpuDirectRdmaRegistry::new();
        let tok = rdma
            .get_pages(
                1,
                0x7f00_0000_0000,
                0x10000,
                &[0x1_0000_0000, u64::MAX - 0x1000],
                false,
            )
            .unwrap();
        assert_eq!(rdma.dma_map_pages(tok, 0x1000, Ok), Err(0x1f));
        assert!(!rdma.tables[0].dma_mapped);
        assert_eq!(rdma.tables[0].dma_addrs[0], 0);
    }
}
