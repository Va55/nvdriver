//! Optical Flow Accelerator (`OFA` `0xc6fa`/`0xc7fa`/`0xc9fa`) & Hardware JPEG (`NVJPG` `0xc4d1`/`0xc9d1`).
//!
//! Implements `RmEnableOfa`, `ofactxConstructHal_PHYSICAL`, `HUBCLIENT_OFA0`, and
//! multi-instance `NVJPG` engine context & LS Falcon readiness for Ampere–Blackwell
//! hardware optical flow and `nvJPEG` / DALI decode pipelines.

use crate::gpu::bar0_poll::read32_checked_gpu_lost;
use crate::gpu::registers::RegisterIo;
use nv_rs_abi::NvStatus;

/// RM class IDs for Optical Flow Accelerator (`OFA`) and Hardware JPEG (`NVJPG`).
pub const CLASS_AMP_OFA: u32 = 0xc6fa;
pub const CLASS_ADA_OFA: u32 = 0xc7fa;
pub const CLASS_HOPPER_OFA: u32 = 0xc9fa;
pub const CLASS_AMP_NVJPG: u32 = 0xc4d1;
pub const CLASS_HOPPER_NVJPG: u32 = 0xc9d1;

/// Standard Falcon register bases for `OFA0` and `NVJPG0` (Ampere/Hopper/Blackwell).
pub const NV_POFA_FALCON_BASE: u32 = 0x0013_0000;
pub const NV_PNVJPG_FALCON_BASE: u32 = 0x0082_8000;
pub const FALCON_IDLESTATE_OFF: u32 = 0x04c;
pub const FALCON_SCTL_OFF: u32 = 0x240;
pub const FALCON_SCTL_LSMODE: u32 = 1 << 2;

/// Active `OFA` & `NVJPG` engine state (`RmEnableOfa`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MediaAccelState {
    pub ofa_enabled: bool,
    pub ofa_ls_ready: bool,
    pub ofa_active_contexts: u32,
    pub nvjpg_instance_mask: u8,
    pub nvjpg_active_contexts: u32,
}

impl Default for MediaAccelState {
    fn default() -> Self {
        Self::new()
    }
}

impl MediaAccelState {
    pub const fn new() -> Self {
        Self {
            ofa_enabled: true,
            ofa_ls_ready: false,
            ofa_active_contexts: 0,
            nvjpg_instance_mask: 0x01,
            nvjpg_active_contexts: 0,
        }
    }

    /// Probes hardware LS authentication & idle status for `OFA0`.
    pub fn probe_hw(&mut self, io: &mut impl RegisterIo) -> Result<(), NvStatus> {
        self.ofa_ls_ready = false;
        if !self.ofa_enabled {
            return Ok(());
        }
        let sctl = read32_checked_gpu_lost(io, NV_POFA_FALCON_BASE + FALCON_SCTL_OFF)?;
        let idle = read32_checked_gpu_lost(io, NV_POFA_FALCON_BASE + FALCON_IDLESTATE_OFF)?;
        self.ofa_ls_ready = (sctl & FALCON_SCTL_LSMODE) != 0 && idle == 0;
        Ok(())
    }

    /// Implements `ofactxConstructHal_PHYSICAL` (`0x5e10e60`).
    pub fn construct_ofa_context(&mut self) -> NvStatus {
        if !self.ofa_enabled {
            return NvStatus(0x56); // NV_ERR_NOT_SUPPORTED
        }
        self.ofa_active_contexts = self.ofa_active_contexts.saturating_add(1);
        NvStatus::OK
    }

    /// Implements `ofactxDestructHal_PHYSICAL` (`0x5e10e40`).
    pub fn destruct_ofa_context(&mut self) {
        self.ofa_active_contexts = self.ofa_active_contexts.saturating_sub(1);
    }

    /// Allocates an `NVJPG` engine context on an enabled instance.
    pub fn construct_nvjpg_context(&mut self, instance: u8) -> NvStatus {
        if instance >= 8 || (self.nvjpg_instance_mask & (1u8 << instance)) == 0 {
            return NvStatus(0x56);
        }
        self.nvjpg_active_contexts = self.nvjpg_active_contexts.saturating_add(1);
        NvStatus::OK
    }

    /// Releases an `NVJPG` engine context.
    pub fn destruct_nvjpg_context(&mut self) {
        self.nvjpg_active_contexts = self.nvjpg_active_contexts.saturating_sub(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockMediaRegs;

    impl RegisterIo for MockMediaRegs {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            match offset {
                x if x == NV_POFA_FALCON_BASE + FALCON_SCTL_OFF => Ok(FALCON_SCTL_LSMODE),
                x if x == NV_POFA_FALCON_BASE + FALCON_IDLESTATE_OFF => Ok(0),
                _ => Ok(0),
            }
        }
        fn write32(&mut self, _offset: u32, _value: u32) -> Result<(), NvStatus> {
            Ok(())
        }
    }

    #[test]
    fn probes_ofa_and_allocates_ofa_and_nvjpg_contexts() {
        let mut regs = MockMediaRegs;
        let mut state = MediaAccelState::new();
        state.probe_hw(&mut regs).unwrap();
        assert!(state.ofa_ls_ready);
        assert_eq!(state.construct_ofa_context(), NvStatus::OK);
        assert_eq!(state.ofa_active_contexts, 1);
        state.destruct_ofa_context();
        assert_eq!(state.ofa_active_contexts, 0);

        assert_eq!(state.construct_nvjpg_context(0), NvStatus::OK);
        assert_eq!(state.nvjpg_active_contexts, 1);
        state.destruct_nvjpg_context();
        assert_eq!(state.nvjpg_active_contexts, 0);
        assert_eq!(state.construct_nvjpg_context(3), NvStatus(0x56));

        // Disabling OFA clears stale readiness on subsequent probe_hw.
        state.ofa_enabled = false;
        state.probe_hw(&mut regs).unwrap();
        assert!(!state.ofa_ls_ready);
    }

    #[test]
    fn ofa_probe_hw_fails_closed_on_pri_errors_and_bus_loss() {
        struct FaultRegs {
            sctl: u32,
            idle: u32,
        }
        impl RegisterIo for FaultRegs {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    x if x == NV_POFA_FALCON_BASE + FALCON_SCTL_OFF => Ok(self.sctl),
                    x if x == NV_POFA_FALCON_BASE + FALCON_IDLESTATE_OFF => Ok(self.idle),
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, _offset: u32, _value: u32) -> Result<(), NvStatus> {
                Ok(())
            }
        }

        let inv = crate::rmapi::status::INVALID_STATE;
        for pri in [0xbad0_0004, 0xbadf_5004] {
            let mut state = MediaAccelState::new();
            state.ofa_ls_ready = true;
            let mut regs = FaultRegs { sctl: pri, idle: 0 };
            assert_eq!(state.probe_hw(&mut regs), Err(inv));
            assert!(!state.ofa_ls_ready);

            state.ofa_ls_ready = true;
            let mut regs = FaultRegs {
                sctl: FALCON_SCTL_LSMODE,
                idle: pri,
            };
            assert_eq!(state.probe_hw(&mut regs), Err(inv));
            assert!(!state.ofa_ls_ready);
        }

        let mut state = MediaAccelState::new();
        state.ofa_ls_ready = true;
        let mut regs = FaultRegs {
            sctl: u32::MAX,
            idle: 0,
        };
        assert_eq!(state.probe_hw(&mut regs), Err(NvStatus(0x0f)));
        assert!(!state.ofa_ls_ready);
    }
}
