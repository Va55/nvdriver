//! Multi-generation (Turing `TU10x`, Ampere `GA10x`, Ada Lovelace `AD10x`) pre-GSP
//! SM Speed-Select FP32-accumulate Tensor Core probe & unlock (#173).
//!
//! NVIDIA artificially halves FP16/BF16/TF32-to-FP32 accumulate Tensor Core issue rates on
//! consumer GeForce GPUs relative to Workstation/Quadro dies using identical silicon via the
//! SM Speed-Select override registers (`SS0` / `SS1`) behind `FEAT_OVR_PLM`:
//!
//! - **Turing (`TU10x`, arch `0x16`):**
//!   `FEAT_OVR_PLM = 0x0040_9650`, `SS0 = 0x0040_9664`, `SS1 = 0x0040_966c`.
//! - **Ampere (`GA10x`, arch `0x17`) & Ada Lovelace (`AD10x`, arch `0x19`):**
//!   `FEAT_OVR_PLM = 0x0082_3804`, `FEAT_READOUT_1 = 0x0082_3818` (nine 3-bit fields under
//!   `0x07ff_ffff`; `0` = effective full-rate), `SS0 = 0x0082_381c`, `SS1 = 0x0082_3820`.
//!
//! Clean-room boundary: this module never ships or executes HS-Falcon exploits. It:
//! 1. Provides a strictly read-only pre-GSP probe (`probe_tensor_speed_select`) that detects
//!    whether the GPU is currently at `Half` or `Full` FP32-accumulate rate (including cards
//!    unlocked pre-boot by an external initramfs/UEFI tool, even if PLM was subsequently locked).
//! 2. When opted in (`unlock_tensor_fp32_acc=1` / `unlock_ada_tensor=1`), verifies
//!    `NV_PMC_BOOT_42` identifies Turing/Ampere/Ada, checks whether the card is already at
//!    full-rate (`AlreadyUnlocked`, zero writes), verifies `PLM_WRITE_LEVEL0_ENABLE` (bit 4),
//!    and only then writes `SS0 = 0x8888_8888`, `SS1 = 0x0000_0008` and verifies readback.
//! 3. Never touches unsupported generations (Volta, Hopper, Blackwell, etc.) or PLM-locked cards.
use crate::gpu::bar0_poll::{is_pri_error_word, is_pri_fault_word};
use crate::gpu::registers::RegisterIo;

/// `NV_PMC_BOOT_42` (`0x0000_0a00`) architecture identifiers (`(boot42 >> 24) & 0x3f`).
pub const PMC_BOOT_42: u32 = 0x0000_0a00;
pub const ARCH_TURING: u32 = 0x16;
pub const ARCH_AMPERE: u32 = 0x17;
pub const ARCH_ADA_LOVELACE: u32 = 0x19;

/// Turing (`TU10x`) SM Speed-Select (`SS0`/`SS1`) and `FEAT_OVR_PLM` BAR0 offsets.
pub const TURING_FEAT_PLM: u32 = 0x0040_9650;
pub const TURING_SM_SPEED_SELECT_0: u32 = 0x0040_9664;
pub const TURING_SM_SPEED_SELECT_1: u32 = 0x0040_966c;

/// Ampere (`GA10x`) & Ada Lovelace (`AD10x`) `NV_FUSE` `FEAT_OVR` BAR0 offsets.
pub const ADA_FEAT_PLM: u32 = 0x0082_3804;
pub const AMP_ADA_FEAT_READOUT_1: u32 = 0x0082_3818;
pub const ADA_SM_SPEED_SELECT_0: u32 = 0x0082_381c;
pub const ADA_SM_SPEED_SELECT_1: u32 = 0x0082_3820;

/// Mask covering the nine 3-bit effective speed-select fields in `FEAT_READOUT_1` (`0x0082_3818`).
pub const FEAT_READOUT_1_MASK: u32 = 0x07ff_ffff;

/// Level-0 CPU write-enable bit in NVIDIA Priv Level Mask registers (`WRITE_PROTECTION_LEVEL0`).
pub const PLM_WRITE_LEVEL0_ENABLE: u32 = 1 << 4;

/// Full-rate speed selector values:
/// - `SS0 = 0x8888_8888`: eight 4-bit fields (bit 3 = override enable, bits [2:0] = 0 full-rate)
/// - `SS1 = 0x0000_0008`: `IMLA4` 4-bit field (bit 3 = override enable, bits [2:0] = 0 full-rate)
pub const SS0_FULL_RATE: u32 = 0x8888_8888;
pub const SS1_FULL_RATE: u32 = 0x0000_0008;

/// Per-architecture SM Speed-Select BAR0 register layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpeedSelectLayout {
    pub plm: u32,
    pub ss0: u32,
    pub ss1: u32,
    pub readout: Option<u32>,
}

impl SpeedSelectLayout {
    /// Returns the verified register layout for `arch` (`(NV_PMC_BOOT_42 >> 24) & 0x3f`),
    /// or `None` for generations without a documented SM Speed-Select override path.
    #[inline]
    pub const fn for_arch(arch: u32) -> Option<Self> {
        match arch {
            ARCH_TURING => Some(Self {
                plm: TURING_FEAT_PLM,
                ss0: TURING_SM_SPEED_SELECT_0,
                ss1: TURING_SM_SPEED_SELECT_1,
                readout: None,
            }),
            ARCH_AMPERE | ARCH_ADA_LOVELACE => Some(Self {
                plm: ADA_FEAT_PLM,
                ss0: ADA_SM_SPEED_SELECT_0,
                ss1: ADA_SM_SPEED_SELECT_1,
                readout: Some(AMP_ADA_FEAT_READOUT_1),
            }),
            _ => None,
        }
    }
}

/// Live effective FP32-accumulate Tensor Core rate classification (exported to procfs/dmesg).
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TensorFp32Rate {
    /// Unsupported architecture or register readout unavailable (`PRI` fault).
    Unknown = 0,
    /// Consumer half-rate FP32-accumulate speed selectors active.
    Half = 1,
    /// Full-rate FP32-accumulate speed selectors active (unlocked or workstation SKU).
    Full = 2,
}

/// Snapshot returned by the strictly read-only [`probe_tensor_speed_select`] helper.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpeedSelectProbe {
    pub arch: u32,
    pub rate: TensorFp32Rate,
    pub plm: u32,
    pub ss0: u32,
    pub ss1: u32,
    pub readout: u32,
}

/// Outcome of the pre-GSP multi-gen Tensor Core speed-select unlock attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdaUnlockStatus {
    /// Successfully wrote and verified full-rate `SS0`/`SS1`.
    Unlocked {
        ss0_before: u32,
        ss0_after: u32,
        ss1_before: u32,
        ss1_after: u32,
    },
    /// Speed selectors (or effective readout) were already at full-rate values
    /// (e.g. workstation SKU or pre-boot external unlocker preserved across driver load).
    AlreadyUnlocked,
    /// Feature PLM locked Level-0 writes (`WRITE_PROTECTION_LEVEL0 == 0`) while throttled.
    PlmLocked { plm: u32 },
    /// GPU architecture is not Turing/Ampere/Ada (`0x16`/`0x17`/`0x19`).
    UnsupportedArch { arch: u32 },
    /// MMIO read/write failed or returned a PRI bus fault (`0xbadfxxxx` / `0xffffffff`).
    BusError,
}

/// Returns `true` when `boot42` identifies Ada Lovelace (`AD102`–`AD107`, arch `0x19`).
#[inline]
pub const fn is_ada_lovelace(boot42: u32) -> bool {
    ((boot42 >> 24) & 0x3f) == ARCH_ADA_LOVELACE
}

/// Returns `true` when `boot42` identifies Turing, Ampere, or Ada Lovelace.
#[inline]
pub const fn is_supported_tensor_speed_select_arch(boot42: u32) -> bool {
    SpeedSelectLayout::for_arch((boot42 >> 24) & 0x3f).is_some()
}

#[inline]
const fn selectors_are_full_rate(ss0: u32, ss1: u32, readout: Option<u32>) -> bool {
    if ss0 == SS0_FULL_RATE && ss1 == SS1_FULL_RATE {
        return true;
    }
    if let Some(ro) = readout {
        if (ro & FEAT_READOUT_1_MASK) == 0 {
            return true;
        }
    }
    false
}

/// Strictly read-only probe of SM Speed-Select registers on Turing/Ampere/Ada.
///
/// Performs zero register writes and is safe to call on every boot (even when
/// `unlock_tensor_fp32_acc=0`) to detect workstation SKUs or pre-boot external unlockers.
pub fn probe_tensor_speed_select<R: RegisterIo>(regs: &mut R) -> SpeedSelectProbe {
    let mut out = SpeedSelectProbe {
        arch: 0,
        rate: TensorFp32Rate::Unknown,
        plm: 0,
        ss0: 0,
        ss1: 0,
        readout: 0,
    };
    let Ok(boot42) = regs.read32(PMC_BOOT_42) else {
        return out;
    };
    if is_pri_fault_word(boot42) {
        return out;
    }
    let arch = (boot42 >> 24) & 0x3f;
    out.arch = arch;
    let Some(layout) = SpeedSelectLayout::for_arch(arch) else {
        return out;
    };
    let (Ok(plm), Ok(ss0), Ok(ss1)) = (
        regs.read32(layout.plm),
        regs.read32(layout.ss0),
        regs.read32(layout.ss1),
    ) else {
        return out;
    };
    // Note: `0xffff_ffff` is the real-silicon Level-0-unlocked `FEAT_OVR_PLM` value
    // (PCI device-gone all-ones was already caught by `boot42`), so only reject PRI faults.
    if is_pri_error_word(plm) || is_pri_fault_word(ss0) || is_pri_fault_word(ss1) {
        return out;
    }
    let readout = match layout.readout {
        Some(off) => match regs.read32(off) {
            Ok(v) if !is_pri_fault_word(v) => Some(v),
            _ => return out,
        },
        None => None,
    };
    out.plm = plm;
    out.ss0 = ss0;
    out.ss1 = ss1;
    out.readout = readout.unwrap_or(0);
    out.rate = if selectors_are_full_rate(ss0, ss1, readout) {
        TensorFp32Rate::Full
    } else {
        TensorFp32Rate::Half
    };
    out
}

/// Attempts the pre-GSP SM Speed-Select FP32-accumulate Tensor unlock on Turing/Ampere/Ada.
///
/// Safe to call before GSP boot when `unlock_tensor_fp32_acc=1` / `unlock_ada_tensor=1`:
/// - Unsupported generations return `UnsupportedArch` with zero register writes.
/// - Already-unlocked GPUs (including pre-boot external unlocks whose PLM was re-locked)
///   return `AlreadyUnlocked` with zero register writes.
/// - Locked half-rate GPUs return `PlmLocked` with zero register writes.
pub fn try_unlock_tensor_fp32_acc<R: RegisterIo>(regs: &mut R) -> AdaUnlockStatus {
    let Ok(boot42) = regs.read32(PMC_BOOT_42) else {
        return AdaUnlockStatus::BusError;
    };
    if is_pri_fault_word(boot42) {
        return AdaUnlockStatus::BusError;
    }
    let arch = (boot42 >> 24) & 0x3f;
    let Some(layout) = SpeedSelectLayout::for_arch(arch) else {
        return AdaUnlockStatus::UnsupportedArch { arch };
    };

    let (Ok(plm), Ok(ss0_before), Ok(ss1_before)) = (
        regs.read32(layout.plm),
        regs.read32(layout.ss0),
        regs.read32(layout.ss1),
    ) else {
        return AdaUnlockStatus::BusError;
    };
    // `0xffff_ffff` is a valid Level-0-unlocked `FEAT_OVR_PLM` value (all-ones bus loss
    // is already rejected via `boot42`), so only reject PRI fault codes for `plm`.
    if is_pri_error_word(plm) || is_pri_fault_word(ss0_before) || is_pri_fault_word(ss1_before) {
        return AdaUnlockStatus::BusError;
    }
    let readout_before = match layout.readout {
        Some(off) => match regs.read32(off) {
            Ok(v) if !is_pri_fault_word(v) => Some(v),
            _ => return AdaUnlockStatus::BusError,
        },
        None => None,
    };

    // Check full-rate BEFORE PLM so pre-boot unlocked cards whose PLM was subsequently
    // locked are still recognized and preserved as `AlreadyUnlocked` with zero writes.
    if selectors_are_full_rate(ss0_before, ss1_before, readout_before) {
        return AdaUnlockStatus::AlreadyUnlocked;
    }

    if (plm & PLM_WRITE_LEVEL0_ENABLE) == 0 {
        return AdaUnlockStatus::PlmLocked { plm };
    }

    if regs.write32(layout.ss0, SS0_FULL_RATE).is_err()
        || regs.write32(layout.ss1, SS1_FULL_RATE).is_err()
    {
        return AdaUnlockStatus::BusError;
    }

    let (Ok(ss0_after), Ok(ss1_after)) = (regs.read32(layout.ss0), regs.read32(layout.ss1)) else {
        return AdaUnlockStatus::BusError;
    };
    if is_pri_fault_word(ss0_after) || is_pri_fault_word(ss1_after) {
        return AdaUnlockStatus::BusError;
    }
    if ss0_after != SS0_FULL_RATE || ss1_after != SS1_FULL_RATE {
        return AdaUnlockStatus::PlmLocked { plm };
    }

    AdaUnlockStatus::Unlocked {
        ss0_before,
        ss0_after,
        ss1_before,
        ss1_after,
    }
}

/// Backwards-compatible alias for [`try_unlock_tensor_fp32_acc`].
#[inline]
pub fn try_unlock_ada_tensor<R: RegisterIo>(regs: &mut R) -> AdaUnlockStatus {
    try_unlock_tensor_fp32_acc(regs)
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use nv_rs_abi::NvStatus;
    use std::collections::BTreeMap;

    struct MockRegs {
        map: BTreeMap<u32, u32>,
        writes: usize,
        ignore_writes: bool,
    }

    impl MockRegs {
        fn new() -> Self {
            Self {
                map: BTreeMap::new(),
                writes: 0,
                ignore_writes: false,
            }
        }
    }

    impl RegisterIo for MockRegs {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            Ok(*self.map.get(&offset).unwrap_or(&0))
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.writes += 1;
            if !self.ignore_writes {
                self.map.insert(offset, value);
            }
            Ok(())
        }
    }

    #[test]
    fn skips_non_supported_arches_with_zero_writes() {
        for (boot42, arch) in [(0x1400_00a1u32, 0x14u32), (0x1b20_00a1, 0x1b)] {
            let mut regs = MockRegs::new();
            regs.map.insert(PMC_BOOT_42, boot42);
            assert_eq!(
                try_unlock_tensor_fp32_acc(&mut regs),
                AdaUnlockStatus::UnsupportedArch { arch }
            );
            assert_eq!(
                probe_tensor_speed_select(&mut regs).rate,
                TensorFp32Rate::Unknown
            );
            assert_eq!(regs.writes, 0);
        }
    }

    #[test]
    fn respects_plm_lock_with_zero_writes_on_ampere_and_ada() {
        for boot42 in [0x1770_00a1u32, 0x1920_00a1u32] {
            let mut regs = MockRegs::new();
            regs.map.insert(PMC_BOOT_42, boot42);
            regs.map.insert(ADA_FEAT_PLM, 0xffff_ff8f); // Level-0 write bit 4 clear
            regs.map.insert(AMP_ADA_FEAT_READOUT_1, 0x0041_0080); // Half-rate
            regs.map.insert(ADA_SM_SPEED_SELECT_0, 0x4402_3025);
            regs.map.insert(ADA_SM_SPEED_SELECT_1, 0x0000_0007);
            assert_eq!(
                probe_tensor_speed_select(&mut regs).rate,
                TensorFp32Rate::Half
            );
            assert_eq!(
                try_unlock_tensor_fp32_acc(&mut regs),
                AdaUnlockStatus::PlmLocked { plm: 0xffff_ff8f }
            );
            assert_eq!(regs.writes, 0);
        }
    }

    #[test]
    fn preserves_preboot_unlocked_state_even_when_plm_relocked() {
        let mut regs = MockRegs::new();
        regs.map.insert(PMC_BOOT_42, 0x1720_00a1); // GA102
        regs.map.insert(ADA_FEAT_PLM, 0xffff_ff8f); // PLM re-locked
        regs.map.insert(AMP_ADA_FEAT_READOUT_1, 0x0000_0000); // Effective readout = full
        regs.map.insert(ADA_SM_SPEED_SELECT_0, SS0_FULL_RATE);
        regs.map.insert(ADA_SM_SPEED_SELECT_1, SS1_FULL_RATE);
        assert_eq!(
            probe_tensor_speed_select(&mut regs).rate,
            TensorFp32Rate::Full
        );
        assert_eq!(
            try_unlock_tensor_fp32_acc(&mut regs),
            AdaUnlockStatus::AlreadyUnlocked
        );
        assert_eq!(regs.writes, 0);
    }

    #[test]
    fn unlocks_turing_ampere_and_ada_when_level0_writable() {
        // Turing (TU102)
        let mut turing = MockRegs::new();
        turing.map.insert(PMC_BOOT_42, 0x1620_00a1);
        turing.map.insert(TURING_FEAT_PLM, 0xffff_ffff);
        turing.map.insert(TURING_SM_SPEED_SELECT_0, 0x0000_0001);
        turing.map.insert(TURING_SM_SPEED_SELECT_1, 0x0000_0001);
        assert_eq!(
            probe_tensor_speed_select(&mut turing).rate,
            TensorFp32Rate::Half
        );
        assert_eq!(
            try_unlock_tensor_fp32_acc(&mut turing),
            AdaUnlockStatus::Unlocked {
                ss0_before: 1,
                ss0_after: SS0_FULL_RATE,
                ss1_before: 1,
                ss1_after: SS1_FULL_RATE,
            }
        );
        assert_eq!(
            probe_tensor_speed_select(&mut turing).rate,
            TensorFp32Rate::Full
        );
        assert_eq!(
            try_unlock_tensor_fp32_acc(&mut turing),
            AdaUnlockStatus::AlreadyUnlocked
        );

        // Ampere (GA102) & Ada (AD102)
        for boot42 in [0x1720_00a1u32, 0x1920_00a1u32] {
            let mut regs = MockRegs::new();
            regs.map.insert(PMC_BOOT_42, boot42);
            regs.map.insert(ADA_FEAT_PLM, 0xffff_ffff);
            regs.map.insert(AMP_ADA_FEAT_READOUT_1, 0x0041_0080);
            regs.map.insert(ADA_SM_SPEED_SELECT_0, 0x4402_3025);
            regs.map.insert(ADA_SM_SPEED_SELECT_1, 0x0000_0007);
            assert_eq!(
                try_unlock_ada_tensor(&mut regs),
                AdaUnlockStatus::Unlocked {
                    ss0_before: 0x4402_3025,
                    ss0_after: SS0_FULL_RATE,
                    ss1_before: 0x0000_0007,
                    ss1_after: SS1_FULL_RATE,
                }
            );
            assert_eq!(
                try_unlock_ada_tensor(&mut regs),
                AdaUnlockStatus::AlreadyUnlocked
            );
        }
    }

    #[test]
    fn detects_dropped_write_and_bus_fault() {
        let mut dropped = MockRegs::new();
        dropped.ignore_writes = true;
        dropped.map.insert(PMC_BOOT_42, 0x1920_00a1);
        dropped.map.insert(ADA_FEAT_PLM, 0xffff_ffff);
        dropped.map.insert(AMP_ADA_FEAT_READOUT_1, 0x0041_0080);
        dropped.map.insert(ADA_SM_SPEED_SELECT_0, 0x4402_3025);
        dropped.map.insert(ADA_SM_SPEED_SELECT_1, 0x0000_0007);
        assert_eq!(
            try_unlock_tensor_fp32_acc(&mut dropped),
            AdaUnlockStatus::PlmLocked { plm: 0xffff_ffff }
        );

        let mut fault = MockRegs::new();
        fault.map.insert(PMC_BOOT_42, 0x1770_00a1);
        fault.map.insert(ADA_FEAT_PLM, 0xbadf_5040);
        assert_eq!(
            try_unlock_tensor_fp32_acc(&mut fault),
            AdaUnlockStatus::BusError
        );
        assert_eq!(
            probe_tensor_speed_select(&mut fault).rate,
            TensorFp32Rate::Unknown
        );
    }
}
