//! Runtime D3 (`RTD3`) & S3/S4 Suspend-Resume VRAM Preservation (`RMForceRtd3D3Hot`).
//!
//! Tracks active GPU power states (`D0`, `D3Hot`, `D3Cold`, `S3Suspended`), manages
//! VRAM self-refresh vs sysmem evacuation budgets, and records saved allocation extents
//! so active CUDA/display buffers survive system sleep and resume cleanly.

use nv_rs_abi::NvStatus;

/// PCIe & NVIDIA power state of a GPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpuPowerState {
    D0Active,
    D3Hot,
    D3Cold,
    S3Suspended,
}

/// Strategy used to preserve VRAM across sleep/RTD3.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VramPreservationMode {
    None,
    SelfRefresh,
    EvacuateToSysmem,
}

/// One saved VRAM extent queued for S3/RTD3 evacuation and restore.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SavedVramExtent {
    pub vram_offset: u64,
    pub sysmem_token: u64,
    pub size_bytes: u64,
}

/// Per-GPU RTD3 & S3/S4 power management controller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rtd3PmController {
    pub state: GpuPowerState,
    pub force_d3hot: bool,
    pub vram_threshold_bytes: u64,
    pub preservation_mode: VramPreservationMode,
    pub saved_extents: [Option<SavedVramExtent>; 32],
    pub suspend_count: u32,
}

impl Default for Rtd3PmController {
    fn default() -> Self {
        Self::new()
    }
}

impl Rtd3PmController {
    pub const fn new() -> Self {
        Self {
            state: GpuPowerState::D0Active,
            force_d3hot: false,
            vram_threshold_bytes: 200 * 1024 * 1024, // 200 MiB stock RTD3 threshold
            preservation_mode: VramPreservationMode::None,
            saved_extents: [None; 32],
            suspend_count: 0,
        }
    }

    /// Chooses whether RTD3 can enter D3Cold/D3Hot given `used_vram_bytes` and `active_clients`.
    pub fn evaluate_rtd3_entry(
        &mut self,
        used_vram_bytes: u64,
        active_clients: u32,
    ) -> Result<GpuPowerState, NvStatus> {
        if self.state != GpuPowerState::D0Active || active_clients > 0 {
            return Err(NvStatus(0x63)); // NV_ERR_STATE_IN_USE
        }
        if used_vram_bytes > self.vram_threshold_bytes {
            self.preservation_mode = VramPreservationMode::SelfRefresh;
            self.state = GpuPowerState::D3Hot;
        } else {
            self.preservation_mode = VramPreservationMode::EvacuateToSysmem;
            self.state = if self.force_d3hot {
                GpuPowerState::D3Hot
            } else {
                GpuPowerState::D3Cold
            };
        }
        self.suspend_count = self.suspend_count.saturating_add(1);
        Ok(self.state)
    }

    /// Registers a VRAM extent to be evacuated to sysmem before S3/D3Cold.
    pub fn record_saved_extent(
        &mut self,
        vram_offset: u64,
        sysmem_token: u64,
        size_bytes: u64,
    ) -> NvStatus {
        if size_bytes == 0 || sysmem_token == 0 {
            return NvStatus(0x1f);
        }
        for slot in self.saved_extents.iter_mut() {
            if slot.is_none() {
                *slot = Some(SavedVramExtent {
                    vram_offset,
                    sysmem_token,
                    size_bytes,
                });
                return NvStatus::OK;
            }
        }
        NvStatus(0x1a)
    }

    /// Transitions GPU into S3 system suspend.
    pub fn enter_s3(&mut self) -> NvStatus {
        if self.state == GpuPowerState::S3Suspended {
            return NvStatus(0x40);
        }
        self.preservation_mode = VramPreservationMode::EvacuateToSysmem;
        self.state = GpuPowerState::S3Suspended;
        self.suspend_count = self.suspend_count.saturating_add(1);
        NvStatus::OK
    }

    /// Restores GPU to `D0Active` and returns how many saved VRAM extents must be restored.
    pub fn resume_to_d0(&mut self) -> usize {
        self.state = GpuPowerState::D0Active;
        self.preservation_mode = VramPreservationMode::None;
        let mut count = 0usize;
        for slot in self.saved_extents.iter_mut() {
            if slot.is_some() {
                *slot = None;
                count += 1;
            }
        }
        count
    }
}

/// What keeps an open GPU from an idle sleep: bits of [`IdleSample::blockers`].
pub mod idle_blocker {
    /// A program has a GPU VA space in UVM. The kernel may take pages of it back while the GPU is off.
    pub const UVM: u32 = 1 << 0;
    /// Video memory is exported to another device.
    pub const DMABUF: u32 = 1 << 1;
    /// A head is lit.
    pub const DISPLAY: u32 = 1 << 2;
    /// A KMS buffer is reachable through BAR1, which the pause of the programs' mappings does not cover.
    pub const KMS_BAR1: u32 = 1 << 3;
    /// GSP-RM does not run, or cannot save its state on this GPU.
    pub const UNSUPPORTED: u32 = 1 << 4;
    /// The programs use more video memory than the limit.
    pub const VRAM: u32 = 1 << 5;
    /// An engine runs.
    pub const ENGINE: u32 = 1 << 6;
    /// Something other than an open keeps the GPU from runtime suspend, such as `on` in its `power/control`.
    pub const PM_HELD: u32 = 1 << 7;
    /// Another GPU is in such a sleep or a system sleep: the saved state of one GPU is kept at a time.
    pub const ANOTHER_SLEEPS: u32 = 1 << 8;
}

/// One look at a GPU that programs hold open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IdleSample {
    /// Counts every call into the driver and every access to a paused mapping.
    pub activity: u64,
    pub blockers: u32,
}

/// Decides when a GPU that programs hold open is idle. As stock's `timerCallbackForIdlePreConditions`
/// (580.178.04 `dynamic-power.c`), one idle look makes it a candidate and a second one in a row starts the sleep;
/// any use in between starts over.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct IdlePolicy {
    activity: u64,
    candidate: bool,
}

impl IdlePolicy {
    /// Whether the GPU may start to sleep now.
    pub fn observe(&mut self, sample: IdleSample) -> bool {
        let unused = sample.activity == self.activity && sample.blockers == 0;
        let ready = unused && self.candidate;
        self.activity = sample.activity;
        self.candidate = unused && !ready;
        ready
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rtd3_and_s3_vram_preservation_transitions_work() {
        let mut pm = Rtd3PmController::new();
        assert_eq!(pm.evaluate_rtd3_entry(0, 1), Err(NvStatus(0x63)));
        assert_eq!(
            pm.evaluate_rtd3_entry(16 * 1024 * 1024, 0).unwrap(),
            GpuPowerState::D3Cold
        );
        assert_eq!(pm.resume_to_d0(), 0);

        pm.force_d3hot = true;
        assert_eq!(
            pm.evaluate_rtd3_entry(16 * 1024 * 1024, 0).unwrap(),
            GpuPowerState::D3Hot
        );
        assert_eq!(pm.resume_to_d0(), 0);

        assert_eq!(
            pm.record_saved_extent(0x1000_0000, 0xabcd, 4096),
            NvStatus::OK
        );
        assert_eq!(pm.enter_s3(), NvStatus::OK);
        assert_eq!(pm.resume_to_d0(), 1);
        assert_eq!(pm.state, GpuPowerState::D0Active);
    }

    fn look(activity: u64, blockers: u32) -> IdleSample {
        IdleSample { activity, blockers }
    }

    #[test]
    fn idle_sleep_needs_two_unused_looks_in_a_row() {
        let mut policy = IdlePolicy::default();
        assert!(!policy.observe(look(7, 0))); // used since the last look
        assert!(!policy.observe(look(7, 0))); // the candidate
        assert!(policy.observe(look(7, 0)));
        // after an attempt it starts over
        assert!(!policy.observe(look(7, 0)));
        assert!(policy.observe(look(7, 0)));
    }

    #[test]
    fn use_or_a_blocker_between_two_looks_starts_over() {
        for between in [
            look(8, 0),
            look(7, idle_blocker::UVM),
            look(7, idle_blocker::ENGINE),
        ] {
            let mut policy = IdlePolicy::default();
            policy.observe(look(7, 0));
            assert!(!policy.observe(look(7, 0)));
            assert!(!policy.observe(between));
            assert!(!policy.observe(look(between.activity, 0)));
            assert!(policy.observe(look(between.activity, 0)));
        }
    }
}
