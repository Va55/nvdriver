//! Direct bring-up level 9: with the protected regions set by OBJACR Load,
//! the Graphics load, the light-secure PMU start, the PMU's INIT message, the
//! region and bootstrap requests for SEC2, FECS and GPCCS, their starts as
//! far as "FECS ready" and the context size queries; then the teardown in
//! the original's unload order.
//!
//! The level is nested in the lower ones through their hooks:
//!
//! ```text
//! level 6 host load                         fifo_bringup (`Between`)
//!   OBJACR Load                             acr_bringup (`WhileLoaded`)
//!     PMU InitLocked fills                  pmu_bar2
//!     Graphics InitLocked and StateLoad     gr_bringup (`WhileLoaded`)
//!       PMU Load                            pmu_ls_start over pmu_bar2
//!       INIT through the interrupt service  pmu_irq_service, pmu_fbq
//!       OBJSEC2 Load                        falcon_ls_start (region, bootstrap 7)
//!       FECS and GPCCS start, sizes         gr_fecs_start, falcon_ls_start
//!       OBJSEC2 Unload                      falcon_ls_start
//!     Graphics StateUnload                  gr_unload (FECS, GPCCS unload)
//!     PMU Unload                            pmu_unload (detach on the HPQ)
//!   OBJACR Unload                           acr_unload
//! level 6 host unload
//! ```
//!
//! Whatever this level does or fails to do after the ACR load, the ACR
//! unload of level 8 follows with its region read-back and alarm note.
//!
//! Sources of the inputs: hardware registers, the retained GPU image and the
//! registry owners of this device, the firmware container, the composed
//! region image, the heap model in the original's allocation order, and GV100
//! values an original-instruction oracle established (core `gpu::pmu_level`,
//! `gpu::falcon_ls_start`, `gpu::gr_fecs_start`, `gpu::pmu_bar2`). An input
//! without a source makes the level refuse before the ACR load.
//!
//! Declared deviations from the traced original run
//! (analysis/closed-driver-580/pmu-implementation-notes.md, section 9):
//! none of the 241 client commands is sent, so after INIT only the region
//! request and the three bootstrap requests reach the PMU; an event message
//! is logged and dropped whether or not the original has a function for it
//! (the functions belong to engines this path does not have); the event
//! statistics are not kept (their timer read is not provided); the PMU
//! service is entered from the wait loops on the pending bit of the PMC
//! word, because this path has no interrupt table; the PMU InitLocked fills
//! are made after the ACR load instead of before it; the two system-memory
//! mappings hold zeroed pages; a Falcon whose bootstrap request did not
//! succeed is not started (the original logs the failure and starts it);
//! the SEC2 unload's command to the firmware is not sent (the original's
//! "command failed" path); PMU PostUnload is not run.
use crate::{
    acr_bringup::{self, AcrIo, Placed, Prepared, WhileLoaded},
    bar1_bringup::{RuntimeHoldError, RuntimeRetirement},
    device_software,
    dma::LinuxDma,
    fifo_bringup::Between,
    firmware_pack::{self, LoadedPack},
    gpu::{GpuLease, LockedGpuRegisters},
    gr_bringup,
    nvdec_bringup::{Notes, Registry, Storage},
    registry::CompleteDwordRegistry,
    timeout_runtime::InitialNbsi,
};
use core::{ffi::c_void, hint::black_box, ptr::NonNull};
use nv_rs_abi::NvStatus;
use nv_rs_core::{
    dma::{Backend, Backing, DeviceMapping},
    gpu::{
        acr_inputs as inputs, acr_unload, clock_gating, clock_gating_providers as providers,
        falcon_ls_start as ls, fecs_mailbox,
        firmware_pack::Pack,
        firmware_unpack::{self, Workspace},
        gr_fecs_start as fecs, gr_level, intr_table, level_guard, nvdec_hs_inputs as constructed,
        nvdec_hs_run as flcn, pmgr_i2c, pmu_bar2, pmu_events, pmu_fbq, pmu_irq_service, pmu_level,
        pmu_ls_start, pmu_pmgr, pmu_sample_rings, pmu_surface_size, pmu_unload, pmu_volt,
        registers::RegisterIo,
        wpr_blob,
    },
    mmu::{bar2_setup, engine_discovery::EngineRecord, placement},
};
use nv_rs_core::gpu::gv100_pmu_tables::card_rail::CardRail;
// #136 power path: only built outside the EDU guest, like the code that uses it.
#[cfg(not(nv_rs_edu_guest))]
use nv_rs_core::gpu::{
    acr_load, fan_cooler,
    gv100_pmu_tables,
    rom, rom_bit, RuntimeVariant,
};

unsafe extern "C" {
    fn nv_rs_os_busy_us(microseconds: u32);
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_runtime_engines() -> bool;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_rmapi_node_trylock() -> i32;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_rmapi_node_unlock();
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_bringup_note(pci: *mut c_void, code: u32, value: u32);
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_runtime_set_short_wait(pci: *mut c_void, fast: bool, idle_poll: bool);
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_v100_disable_dbi(pci: *mut c_void) -> bool;
    fn nv_rs_v100_hbm_ndiv() -> u32;
    fn nv_rs_v100_hbm_ndiv_gen() -> u32;
    fn nv_rs_v100_hbm_ndiv_map_gen() -> u32;
    fn nv_rs_v100_hbm_ndiv_map_copy(out: *mut u8, cap: usize) -> usize;
    fn nv_rs_hbm_clock_log(from_khz: u32, to_khz: u32, from_ndiv: u32, to_ndiv: u32, lock_us: u32);
    fn nv_rs_hbm_clock_backoff_log(
        from_khz: u32,
        to_khz: u32,
        from_ndiv: u32,
        to_ndiv: u32,
        lock_us: u32,
        reason_mask: u32,
    );
    fn nv_rs_ecc_dbe_xid_log(
        gpu_id: u32,
        delta_dbe: u64,
        total_dbe: u64,
        total_sbe: u64,
        active_ndiv: u32,
        risen_subps: u32,
    );
    fn nv_rs_hbm_clock_outcome_log(
        outcome: u32,
        requested_ndiv: u32,
        current_khz: u32,
        fault_kind: u32,
        fault_fbpa: u32,
        fault_value: u32,
    );
    fn nv_rs_hbm_clock_quiesce_abort_log(
        gpu_id: u32,
        reason: u32,
        active_ndiv: u32,
        detail: u32,
        dbe_urgent: u32,
        streak: u32,
    );
    fn nv_rs_v100_p0_gpc_ndiv() -> u32;
    fn nv_rs_v100_p0_gpc_ndiv_map_copy(out: *mut u8, cap: usize) -> usize;
    fn nv_rs_v100_p0_volt_uv() -> u32;
    fn nv_rs_v100_pmu_volt() -> bool;
    fn nv_rs_v100_fan_control() -> bool;
    fn nv_rs_fan_start_log(gpu_id: u32, step: u32, status: u32, open_fails: bool);
    #[cfg(not(nv_rs_edu_guest))]
    safe fn nv_rs_hwmon_worker_begin(gpu_id: u32, channel: HwmonChannel) -> u64;
    #[cfg(not(nv_rs_edu_guest))]
    safe fn nv_rs_hwmon_worker_update(
        gpu_id: u32, channel: HwmonChannel, acquisition: u64, acquired_ns: u64, valid: bool, value: i64,
    );
    fn nv_rs_hwmon_update_fan(gpu_id: u32, fan_mask: u32, pwm_0_255: u32, rpm: u32);
    fn nv_rs_idle_pstate() -> bool;
    fn nv_rs_idle_pstate_delay_s() -> u32;
    fn nv_rs_idle_pstate_gpc_khz() -> u32;
    fn nv_rs_idle_pcie_gen() -> bool;
    fn nv_rs_pci_upstream_max_gen(pci: *mut c_void) -> u32;
    fn nv_rs_rmapi_update_power_telemetry(
        gpu_id: u32,
        idle_mode: u8,
        transitions: u64,
        idle_secs: u64,
        power_cap_mw: u32,
    );
    fn nv_rs_pci_bdf(
        pci: *mut c_void,
        domain: *mut u16,
        bus: *mut u8,
        dev: *mut u8,
        func: *mut u8,
    ) -> bool;
    fn nv_rs_p0_boost_log(gpc_from_khz: u32, gpc_to_khz: u32, xbar_to_khz: u32);
    fn nv_rs_p0_gpc_clamp_log(
        gpu_id: u32,
        req_ndiv: u32,
        req_khz: u32,
        applied_ndiv: u32,
        applied_khz: u32,
    );
    fn nv_rs_power_floor_log(gpu_id: u32, floor_khz: u32, held: bool, input_limits_unknown: bool);
    fn nv_rs_volt_scale_log(
        gpu_id: u32,
        load_st: u32,
        get_st: u32,
        set_st: u32,
        boot_uv: u32,
        target_uv: u32,
        pwm_before: u32,
        pwm_after: u32,
    );
    fn nv_rs_pmgr_power_log(gpu_id: u32, load_st: u32, poll_st: u32, ch0_mw: u32, ch7_mw: u32);
    fn nv_rs_v100_pmu_power() -> bool;
    fn nv_rs_v100_power_balance() -> bool;
    fn nv_rs_pmu_power_log(gpu_id: u32, stage: u32, a: u32, b: u32, c: u32);
    fn nv_rs_nvlink_enabled() -> bool;
    fn nv_rs_nvlink_boot_log(
        gpu_id: u32,
        booted: bool,
        status: u32,
        dlcmd_mask: u32,
        safe_mask: u32,
        cmd0_pll: u32,
        cmd0_phy: u32,
    );
    fn nv_rs_pci_gpu_id(pci: *mut c_void) -> u32;
}

/// Note codes of this level. tools/run_hardware_first_open.py names them.
pub(crate) const NOTE_STAGE: u32 = 0x504d_0001;
/// Why the level refused before the ACR load: a `REFUSAL_*` value.
const NOTE_REFUSAL: u32 = 0x504d_0002;
/// A core routine's reason (FNV-1a over its text, as `gr_bringup`).
const NOTE_REFUSAL_TEXT: u32 = 0x504d_0003;
/// Bit n: step n of `STEP_*` completed.
const NOTE_STEPS: u32 = 0x504d_0004;
/// The first service a core routine asked for that the level does not
/// provide: a `SERVICE_*` value.
const NOTE_SERVICE: u32 = 0x504d_0005;
/// Image bytes 90c, 916, 6d59, 998, 92b, 934, 90e, 4de2, c98, d78 in bits 0
/// to 9 and GPU+1e18 in bits 31:16.
const NOTE_GPU_BYTES: u32 = 0x504d_0006;
/// OBJLSFM+198 as level 5 computes it.
const NOTE_LSFM_MASK: u32 = 0x504d_0007;
/// Boot vector and OS word of the PMU image, OS word of the SEC2 image.
const NOTE_PMU_BOOT_VECTOR: u32 = 0x504d_0008;
const NOTE_PMU_OS: u32 = 0x504d_0009;
const NOTE_SEC2_OS: u32 = 0x504d_000a;
/// KernelFifo+170: register 0x404030 bits 11:0.
const NOTE_SUBCONTEXTS: u32 = 0x504d_0010;
/// The InitLocked fills: status of the instance block and of the surface.
const NOTE_FILL_INSTANCE: u32 = 0x504d_0011;
const NOTE_FILL_SURFACE: u32 = 0x504d_0012;
/// Bus addresses of the two system-memory allocations, in 4 KiB pages.
const NOTE_BUFFER_BUS: u32 = 0x504d_0013;
const NOTE_SECOND_BUS: u32 = 0x504d_0014;
/// Addresses in the PMU address space, in 4 KiB pages.
const NOTE_SURFACE_VA: u32 = 0x504d_0015;
const NOTE_BUFFER_VA: u32 = 0x504d_0016;
const NOTE_SECOND_VA: u32 = 0x504d_0017;
/// The root directory of the PMU address space, in 4 KiB pages.
const NOTE_ROOT: u32 = 0x504d_0018;
/// BAR2 offset of the surface's CPU mapping.
const NOTE_SURFACE_BAR2: u32 = 0x504d_0019;
/// A mapping step that failed: its status.
const NOTE_MAP_STATUS: u32 = 0x504d_001a;
/// Clock domain 0x13 in kHz, or 0x8000_0000 with a status.
const NOTE_CLOCK_KHZ: u32 = 0x504d_001b;
/// OBJFUSE+150: status in bits 15:0, its byte in bit 16.
const NOTE_FUSE_150: u32 = 0x504d_001c;
/// Timing word `0x9a0290` after the step to stock's precharge time.
#[cfg(not(nv_rs_edu_guest))]
const NOTE_HBM_PRECHARGE: u32 = 0x504d_001e;
/// The PMU did not run the step to stock's precharge time: the timing word before it.
#[cfg(not(nv_rs_edu_guest))]
const NOTE_HBM_PRECHARGE_FAILED: u32 = 0x504d_001f;
/// Failed to restore `NV_PFIFO_SCHED_DISABLE` (`0x2630`) after pausing it for an HBM step.
#[cfg(not(nv_rs_edu_guest))]
const NOTE_HBM_PFIFO_RESTORE_FAIL: u32 = 0x504d_001d;

#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn restore_hbm_pfifo_sched(
    io: &mut impl RegisterIo,
    pci_token: *mut c_void,
    gpu_id: u32,
    max_attempts: u32,
) {
    // Caller only invokes this once the HBM clock is verified under `nv_rs_rmapi_lock`:
    // release the unknown-clock guard first so bits owned by RC/CE can resume cleanly,
    // while keeping any still-unrestored HBM-added bits protected in `sched_pause_mask`.
    crate::rmapi_node::set_hbm_sched_guard_mask(gpu_id, 0);
    let owned = crate::rmapi_node::hbm_sched_pause_mask(gpu_id);
    if owned == 0 || crate::rmapi_node::sched_fault_held(gpu_id) {
        return;
    }
    // Caller holds `nv_rs_rmapi_lock`: exclude any bits now also owned by RMAPI/CE
    // recovery so releasing HBM's pause never clears another subsystem's hold.
    let other_held = unsafe { crate::rmapi_node::hbm_other_sched_held_mask(gpu_id) };
    let mut remaining = owned & !other_held;
    for attempt in 0..max_attempts {
        if remaining == 0 {
            break;
        }
        if attempt > 0 {
            unsafe { nv_rs_os_busy_us(50) };
        }
        let Ok(cur) = io.read32(0x2630) else {
            continue;
        };
        if nv_rs_core::gpu::bar0_poll::is_pri_fault_word(cur) {
            continue;
        }
        let still_set = cur & remaining;
        if still_set == 0 {
            remaining = 0;
            break;
        }
        let want = cur & !still_set;
        if io.write32(0x2630, want).is_ok() {
            if let Ok(after) = io.read32(0x2630) {
                if !nv_rs_core::gpu::bar0_poll::is_pri_fault_word(after) {
                    // Retain only HBM-owned bits that actually remained set in hardware.
                    remaining &= after;
                }
            }
        }
    }
    crate::rmapi_node::set_hbm_sched_pause_mask(gpu_id, remaining);
    if remaining != 0 {
        unsafe { nv_rs_bringup_note(pci_token, NOTE_HBM_PFIFO_RESTORE_FAIL, remaining) };
    }
}
/// PMU Load: status, state word, and argument words +0 and +0x28.
const NOTE_LOAD_STATUS: u32 = 0x504d_0020;
const NOTE_LOAD_STATE: u32 = 0x504d_0021;
const NOTE_ARGUMENT_FREQUENCY: u32 = 0x504d_0022;
const NOTE_ARGUMENT_FLAGS: u32 = 0x504d_0023;
/// The wait for INIT: service passes in bits 15:0, passes that saw the PMU
/// bit of the PMC word in bits 31:16.
const NOTE_INIT_PASSES: u32 = 0x504d_0024;
/// The INIT handler's status, 0x8000_0000 with a provider status, or
/// 0xffff_ffff when no INIT message came in time.
const NOTE_INIT_STATUS: u32 = 0x504d_0025;
/// Falcon+5d0 in bits 15:0, irregular messages in 23:16, rejected in 31:24.
const NOTE_TRANSPORT: u32 = 0x504d_0026;
/// Plus the Falcon id: the status of the request to the PMU (`_nv043191rm`),
/// or 0x8000_0000 with a provider status.
const NOTE_REQUEST: u32 = 0x504d_0030;
/// OBJSEC2 Load: status, or 0x8000_0000 with a provider status.
const NOTE_SEC2_STATUS: u32 = 0x504d_0040;
/// `_nv033633rm`: status, or 0x8000_0000 with a provider status.
const NOTE_FECS_STATUS: u32 = 0x504d_0041;
/// The mailbox value that ended the ready wait, and 0x409818.
const NOTE_FECS_READY: u32 = 0x504d_0042;
const NOTE_FECS_MAILBOX6: u32 = 0x504d_0043;
/// Bit n: FECS answered the size query of buffer n.
const NOTE_FECS_ANSWERED: u32 = 0x504d_0044;
/// LTC slices in bits 15:8 and LTC count in 7:0.
const NOTE_LTC: u32 = 0x504d_0045;
/// Statuses of the FECS and of the GPCCS start (0x8000_0000 with a provider
/// status).
const NOTE_FECS_START: u32 = 0x504d_0046;
const NOTE_GPCCS_START: u32 = 0x504d_0047;
/// A failed FECS mailbox wait: kind (1 timeout, 2 rejected) in bits 31:24,
/// mailbox index in 23:16, and the value in the next note.
const NOTE_FECS_FAILURE: u32 = 0x504d_0048;
const NOTE_FECS_FAILURE_VALUE: u32 = 0x504d_0049;
/// Plus the buffer index 0 to 9: the context buffer sizes (GRinfo+154).
const NOTE_SIZE: u32 = 0x504d_0050;
/// An event message: unit in bits 31:24, type in 23:16, size byte in 15:8,
/// bit 0 the original has a function for the pair, bit 1 it is the detach
/// event. The next note holds its length (+0xa) and number (+0xc).
const NOTE_EVENT: u32 = 0x504d_0060;
const NOTE_EVENT_LENGTH: u32 = 0x504d_0061;
/// Event messages consumed.
const NOTE_EVENTS: u32 = 0x504d_0062;
/// The halt interrupt, an external error dump or a state dump was asked for.
const NOTE_DUMP: u32 = 0x504d_0063;
/// Per pair in the order of their first event: unit in bits 31:24, type in 23:16, events in 15:0
/// (0xffff: that many or more).
const NOTE_EVENT_COUNT: u32 = 0x504d_0068;
/// OBJSEC2 Unload: status, or 0x8000_0000 with a provider status.
const NOTE_SEC2_UNLOAD: u32 = 0x504d_0070;
/// The Graphics level's result: 0, or the negative errno as a word.
const NOTE_GRAPHICS: u32 = 0x504d_0071;
/// PMU Unload: bit 0 the class's Unload ran, bit 1 it detached, bit 2 it
/// asked for the reset sequence, bit 3 the level's fallback was used
/// (reset sequence without the class's Unload); bits 31:16 a provider
/// status of the Unload.
const NOTE_PMU_UNLOAD: u32 = 0x504d_0072;
/// The MemorySystem function `_nv044310rm`: its status.
const NOTE_QUIESCE: u32 = 0x504d_0073;
/// The reset sequence after a failed detach: its status, or 0x8000_0000.
const NOTE_RESET: u32 = 0x504d_0074;
/// Bit 0 to 2: the surface, the second surface and the buffer were removed
/// from the PMU address space; bit 3 the space released its last state;
/// bit 4 and 5 the two system-memory allocations were released.
const NOTE_CLEANUP: u32 = 0x504d_0075;
/// The unbind `_nv052303rm`: its status.
const NOTE_UNBIND: u32 = 0x504d_0076;
/// Graphics PostUnload after the host unload: its status.
const NOTE_POST_UNLOAD: u32 = 0x504d_0077;
/// The two system-memory allocations were not freed by this level because
/// the PMU was not confirmed stopped or an unmapping failed: bit 0 the
/// buffer, bit 1 the second surface. The ACR level's cleanup frees them
/// after it turned bus mastering off, or reports them as leaked.
const NOTE_DMA_KEPT: u32 = 0x504d_0078;
/// The budget of the starts was spent before this step (a `STEP_*` bit):
/// the step and those after it were not made.
const NOTE_BUDGET: u32 = 0x504d_0079;
/// GV100 P0 teardown restore could not confirm full clock/LDIV/VID0_PWM restoration;
/// the untouched pre-boost baseline was retained on `KernelGpu` for a subsequent retry.
#[cfg(not(nv_rs_edu_guest))]
const NOTE_P0_RESTORE_INCOMPLETE: u32 = 0x504d_007a;
/// GV100 PMU VOLT teardown rollback could not confirm voltage returned to boot rail;
/// the pending rollback record remains retained on `KernelGpu` for a subsequent session.
#[cfg(not(nv_rs_edu_guest))]
const NOTE_PMU_VOLT_RESTORE_INCOMPLETE: u32 = 0x504d_007b;
/// An assertion or status report of a core routine: its line.
const NOTE_DIAGNOSTIC: u32 = 0x504d_00d0;
/// Plus the word index 0 to 14: the INIT message as the PMU wrote it.
const NOTE_INIT_WORD: u32 = 0x504d_0100;
/// Plus the index in `READBACK`: the value after the starts.
const NOTE_READBACK: u32 = 0x504d_0200;
/// Plus the index in `AFTER_UNLOAD`: the value after the PMU unload.
const NOTE_AFTER_UNLOAD: u32 = 0x504d_0300;

/// Values of `NOTE_STAGE`.
const STAGE_COMPLETED: u32 = 0x0009_0000;
const STAGE_REFUSED: u32 = 0xffff_0002;
/// A lower level did not complete, or the ACR load did not return zero.
pub(crate) const STAGE_NOT_RUN: u32 = 0xffff_0003;
/// A step failed; the teardown ran (see `NOTE_STEPS`, `NOTE_PMU_UNLOAD` and
/// `NOTE_CLEANUP`) and the ACR unload followed.
const STAGE_FAILED: u32 = 0xffff_0004;

/// Values of `NOTE_REFUSAL`.
const REFUSAL_SOFTWARE: u32 = 1;
/// GPU+69e4 == 4 (resume), GPU+998, GPU+92b, GPU+d78 without GPU+c98, or a
/// GPU that is not attached and running.
const REFUSAL_GPU_STATE: u32 = 2;
/// A registry key that changes the GRinfo words of the computed context
/// buffer sizes (RMFermiCBSize, RMFermiAlphaCBSize, RMGfxpCBSize,
/// RMGfxpSpillSize, RMFermiPagepoolSize, RMSetupBetaAsTpcPerPpcMax).
const REFUSAL_REGISTRY_KEY: u32 = 3;
/// The PMU or the SEC2 loader record of the container.
const REFUSAL_IMAGE_RECORD: u32 = 4;
const REFUSAL_STORAGE: u32 = 5;
/// OBJLSFM+198 could not be computed, or it disables one of the Falcons.
const REFUSAL_LSFM: u32 = 6;
/// The composed region image has no SEC2 boot descriptor.
const REFUSAL_SEC2_DESCRIPTOR: u32 = 7;
/// GPU+1e18 is zero: the FECS waits would have no interval.
const REFUSAL_TIMEOUT: u32 = 8;
/// The PMU surface is too large for the BAR2 space of level 4.
const REFUSAL_SURFACE: u32 = 9;

/// Values of `NOTE_SERVICE`.
const SERVICE_DEVICE_TABLE: u32 = 1;
const SERVICE_CLOCK: u32 = 2;
const SERVICE_FIFO_170: u32 = 3;
const SERVICE_FALCON: u32 = 4;
const SERVICE_LEVEL2_CACHE: u32 = 5;
const SERVICE_SYSTEM_MEMORY: u32 = 6;
const SERVICE_REQUEST_WORD: u32 = 7;
const SERVICE_PAGE_LEVELS: u32 = 8;
const SERVICE_HALT: u32 = 9;

/// Bits of `NOTE_STEPS`.
const STEP_FILLS: u32 = 1 << 0;
const STEP_PMU_LOAD: u32 = 1 << 1;
const STEP_INIT: u32 = 1 << 2;
const STEP_SEC2: u32 = 1 << 3;
const STEP_FECS: u32 = 1 << 4;
const STEP_SEC2_UNLOAD: u32 = 1 << 5;
const STEP_GRAPHICS: u32 = 1 << 6;
const STEP_PMU_UNLOAD: u32 = 1 << 7;
const STEP_CLEANUP: u32 = 1 << 8;
const STEPS_ALL: u32 = 0x1ff;

const PAGE: u64 = 0x1000;
/// The PMC bit of the PMU in the interrupt table (`_nv037647rm`, engine 0xe).
const PMU_ENGINE: u16 = 0xe;
/// Jtag+108: object creation `_nv006537rm` stores 1 for chip HAL 0x23.
const GV100_JTAG_108: bool = true;
/// KernelFifo+44d (reports/gpu-graphics-fecs-start-validation.json, rows K).
const GV100_KFIFO_44D: bool = true;
/// The region request of `_nv016743rm`: region 1, offset 0
/// (reports/gpu-pmu-fbq-validation.json).
const REGION: (u32, u32) = (1, 0);
/// The second surface of the PMU (`_nv052618rm`) and the buffer of PMU
/// InitLocked, both system memory.
const SECOND_BYTES: u64 = 0x1_f5b0;
const BUFFER_BYTES: u64 = pmu_sample_rings::BUFFER_BYTES as u64;
/// Page levels of the PMU address space alive at once: the root, three
/// directories and the page tables `pmu_bar2` keeps.
const LEVELS: usize = 4 + pmu_bar2::TABLES;
/// Pause between two service passes of the INIT wait.
const INIT_POLL_US: u32 = 50;
/// Storage for a decoded loader record.
const RECORD_BYTES: usize = 0x1000;

/// Registers logged after the starts.
static READBACK: [u32; 30] = [
    0x10_a100, 0x10_a008, 0x10_a018, 0x10_a01c, 0x10_a040, 0x10_a094, 0x10_a4c8, 0x10_a4cc,
    0x10_a800, 0x10_a804, 0x10_a480, 0x8_7100, 0x8_7008, 0x8_7018, 0x8_7040, 0x8_7044, 0x8_7048,
    0x8_7294, 0x40_9100, 0x40_9008, 0x40_9048, 0x40_9294, 0x40_9800, 0x40_9818, 0x40_9c24,
    0x41_a100, 0x41_a048, 0x41_a294, 0x100, 0x200,
];
/// Registers logged after the PMU unload, before the ACR unload.
static AFTER_UNLOAD: [u32; 16] = [
    0x10_a100, 0x10_a008, 0x10_a018, 0x10_a040, 0x10_a4c8, 0x10_a4cc, 0x10_a800, 0x10_a480,
    0x10_a0a4, 0x8_7100, 0x8_7040, 0x8_7044, 0x40_9100, 0x41_a100, 0x100, 0x200,
];

/// Level 9 was asked for but did not get to run.
pub(crate) fn not_run(pci: *mut c_void) {
    Notes(pci).note(NOTE_STAGE, STAGE_NOT_RUN);
}

fn text_code(text: &str) -> u32 {
    let mut hash = 0x811c_9dc5u32;
    for byte in text.bytes() {
        hash = (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193);
    }
    hash
}

fn status_code(result: Result<NvStatus, NvStatus>) -> u32 {
    match result {
        Ok(status) => status.0,
        Err(status) => 0x8000_0000 | status.0 & 0x0fff_ffff,
    }
}

/// What the retained software graph supplies beyond the ACR level's inputs.
struct Software {
    gpu_90c: bool,
    gpu_916: bool,
    gpu_6d59: bool,
    gpu_998: bool,
    gpu_92b: bool,
    gpu_934: bool,
    gpu_90e: bool,
    gpu_4de2: bool,
    gpu_c98: bool,
    gpu_d78: bool,
    gpu_1e18: u32,
    /// Whether one of the six keys of the computed buffer sizes has a value.
    size_keys: Result<bool, NvStatus>,
    /// RMSkipGrResetForInstSys (Graphics+15ab).
    skip_reset: Result<Option<u32>, NvStatus>,
}

#[inline(never)]
fn software(lease: &GpuLease, guard: &mut LockedGpuRegisters) -> Result<Software, i32> {
    let pci = guard.pci_token();
    unsafe {
        device_software::with(lease, guard, |view| {
            let mut software = view.parent.with_image(|image| {
                let byte = |at: usize| image.get(at).is_some_and(|value| *value != 0);
                let dword = |at: usize| {
                    image
                        .get(at..at + 4)
                        .map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                };
                Software {
                    gpu_90c: byte(0x90c),
                    gpu_916: byte(0x916),
                    gpu_6d59: byte(0x6d59),
                    gpu_998: byte(0x998),
                    gpu_92b: byte(0x92b),
                    gpu_934: byte(0x934),
                    gpu_90e: byte(0x90e),
                    gpu_4de2: byte(0x4de2),
                    gpu_c98: byte(0xc98),
                    gpu_d78: byte(0xd78),
                    gpu_1e18: dword(0x1e18),
                    size_keys: Err(NvStatus::NOT_SUPPORTED),
                    skip_reset: Err(NvStatus::NOT_SUPPORTED),
                }
            })?;
            let mut nbsi = InitialNbsi(view.platform);
            let mut registry = Registry {
                complete: CompleteDwordRegistry::new(view.registry, view.parent, &mut nbsi),
                notes: Notes(pci),
            };
            software.size_keys = (|| {
                let mut any = false;
                for key in [
                    "RMFermiCBSize",
                    "RMFermiAlphaCBSize",
                    "RMGfxpCBSize",
                    "RMGfxpSpillSize",
                    "RMFermiPagepoolSize",
                    "RMSetupBetaAsTpcPerPpcMax",
                ] {
                    any |= registry.dword(key)?.is_some();
                }
                Ok(any)
            })();
            software.skip_reset = registry.dword("RMSkipGrResetForInstSys");
            Ok(software)
        })
    }
    .map_err(|error| error.kernel)?
}

/// State that lives from the start to the cleanup, in allocated storage.
/// Every field is written by `Persist::initialise` before it is read.
struct Persist {
    space: pmu_bar2::Space,
    transport: pmu_fbq::Transport,
    sec2: ls::LsFalcon,
    fecs: ls::LsFalcon,
    gpccs: ls::LsFalcon,
    sizes: fecs::State,
    levels: [Option<placement::Allocation>; LEVELS],
    buffer: Option<(Backing, DeviceMapping)>,
    second: Option<(Backing, DeviceMapping)>,
    surface_va: Option<u64>,
    buffer_va: Option<u64>,
    second_va: Option<u64>,
    /// The kernel-side state word (PMU+b08 object, +80).
    kernel_state: u32,
    load_attempted: bool,
    events: pmu_events::Tally,
    service: u32,
    /// Defer class Unload mappings until teardown confirms the PMU stop.
    reset_pending: bool,
    deferred: u32,
    cleanup: u32,
    deadline_ns: u64,
    fecs_deadline_ns: u64,
    fecs_start: Option<u32>,
    gpccs_start: Option<u32>,
    /// The budget of the starts while they run (`level_guard::Budget`):
    /// every wait started meanwhile ends no later. `None` in teardown and in runtime, except in the ticks
    /// that `RuntimeP0State::tick_budget` limits, and in the fan query at the end of a tick.
    budget: Option<level_guard::Budget>,
    /// Set when entering the optional NVDEC start, cleared on LPQ publication or exit.
    #[cfg(not(nv_rs_edu_guest))]
    nvdec_pending: bool,
    /// Heap-backed scratch buffers for `RM_PMU_UNIT_PMGR` (`0x294`) and `RM_PMU_UNIT_VOLT` (`0xd8`)
    /// RPCs so kernel stack frames stay strictly <= 1,024 bytes.
    pmgr_rpc_buf: [u8; pmu_pmgr::RPC_SIZE_PWR_MONITOR_GET_STATUS],
    volt_rpc_buf: [u8; pmu_volt::RPC_SIZE_VOLT_SET_VOLTAGE],
    /// When the runtime tick may ask the PMU for a voltage again.
    #[cfg(not(nv_rs_edu_guest))]
    volt_pacing: pmu_volt::VoltAskPacing,
    /// #136 (`v100_pmu_power`): this GPU's request buffer for the built PMU commands.
    #[cfg(not(nv_rs_edu_guest))]
    power_req_buf: [u8; POWER_REQ_BYTES],
    /// #136: PWR_DEVICE (mask, sub-group count) for the power copy-out, set only once
    /// the PMU took this session's groups; cleared again by `cleanup` and by a PMU halt.
    #[cfg(not(nv_rs_edu_guest))]
    status_shape: Option<(u32, u16)>,
    /// This session's uploaded ROM identifies the two labelled PCIe inputs.
    #[cfg(not(nv_rs_edu_guest))]
    pcie_input_rails: bool,
    /// Every built request since the first group got a complete and regular reply (`pmu_send_built`).
    #[cfg(not(nv_rs_edu_guest))]
    replies_clean: bool,
    /// When the next power read may be sent after a failed one.
    #[cfg(not(nv_rs_edu_guest))]
    power_pacing: pmu_volt::PowerReadPacing,
    /// The VBIOS limits of single power inputs, from `publish_vbios_limits_and_vf`.
    #[cfg(not(nv_rs_edu_guest))]
    input_limits: gv100_pmu_tables::PwrInputLimits,
    /// The runtime could not read the VBIOS tables (stock divergence SD-186).
    #[cfg(not(nv_rs_edu_guest))]
    input_limits_unknown: bool,
    /// The power (mW) of the inputs in `input_limits`, from the last `pmu_power_record`.
    #[cfg(not(nv_rs_edu_guest))]
    input_power_mw: [u32; 4],
    /// Log stage 23 was written.
    #[cfg(not(nv_rs_edu_guest))]
    input_limit_logged: bool,
    /// The last `nv_rs_power_floor_log` said that the driver limits the clock.
    #[cfg(not(nv_rs_edu_guest))]
    power_floor_logged: bool,
    #[cfg(not(nv_rs_edu_guest))]
    memory_power_limit: nv_rs_core::gpu::thermal_power::ThermalPowerLimit,
    /// #136: this GPU's VBIOS, captured in `init_locked` before the PMU starts. The
    /// start-up drops it unless a fan session needs it, `cleanup` drops what is left.
    #[cfg(not(nv_rs_edu_guest))]
    pmu_vbios: Option<PmuVbios>,
    /// Kept through teardown even after the ROM is dropped. None blocks VOLT requests.
    #[cfg(not(nv_rs_edu_guest))]
    vbios_volt_bounds: Option<(u32, u32)>,
    #[cfg(not(nv_rs_edu_guest))]
    vbios_standard_pwm: bool,
    /// The fan policy's THERM_CHANNEL slot and its ROM row, for every send of the group.
    #[cfg(not(nv_rs_edu_guest))]
    fan_channel_row: Option<(u8, [u8; pmu_volt::THERM_CHANNEL_ENTRY_BYTES])>,
    /// The PMU accepted both THERM groups in this session.
    #[cfg(not(nv_rs_edu_guest))]
    therm_loaded: bool,
    /// Startup VOLT groups (`0x13`, `0x12` twice, `0x14`) and `VOLT_LOAD` (`0x0e/0x03`) in this
    /// PMU session: `None` = not tried, `Some(true)` = THERM and all five VOLT posts got full
    /// clean `AckOk` replies, `Some(false)` = failed, unclean, or PMU halted. Kept separate from
    /// `start_volt_missed`.
    #[cfg(not(nv_rs_edu_guest))]
    volt_groups_loaded: Option<bool>,
    #[cfg(not(nv_rs_edu_guest))]
    volt_standard_loaded: bool,
    /// The PMU accepted all five startup CLK groups (classes 1..=5) in this session.
    #[cfg(not(nv_rs_edu_guest))]
    clk_groups_loaded: bool,
    /// The PMU accepted `PERF LOAD` (`0x13/0x02`) and returned a valid class-5 V/F status curve.
    #[cfg(not(nv_rs_edu_guest))]
    perf_loaded: bool,
    #[cfg(not(nv_rs_edu_guest))]
    clock_notice: Option<ClockNotice>,
    /// Who owns the fan. `cleanup` clears it once the PMU is confirmed stopped.
    #[cfg(not(nv_rs_edu_guest))]
    fan: Option<FanSession>,
    /// Heap-backed runtime tick state so `run_runtime_engines` stays strictly <= 1,024 bytes.
    #[cfg(not(nv_rs_edu_guest))]
    tick_aux: core::mem::MaybeUninit<TickAux>,
    #[cfg(not(nv_rs_edu_guest))]
    hbm_ecc: core::mem::MaybeUninit<HbmEccHistory>,
}

impl Persist {
    /// # Safety
    /// `place` points to storage for a `Persist` that nothing else refers to.
    #[inline(never)]
    unsafe fn initialise(place: *mut Self, subcontexts: u32) {
        // SAFETY: the caller provides exclusive storage for all Persist fields.
        unsafe {
            // The instance block takes the BAR2 page after the flush page, where
            // the trace has it (level 4 left its test page mapped there; it is
            // the same framebuffer page).
            (&raw mut (*place).space).write(pmu_bar2::Space::new(PAGE as u32, subcontexts));
            Self::initialise_transport(place);
            Self::initialise_falcons(place);
            (&raw mut (*place).sizes).write(fecs::State::new(fecs::GV100_BUFFERS));
            for index in 0..LEVELS {
                (&raw mut (*place).levels[index]).write(black_box(None));
            }
            (&raw mut (*place).buffer).write(None);
            (&raw mut (*place).second).write(None);
            (&raw mut (*place).surface_va).write(None);
            (&raw mut (*place).buffer_va).write(None);
            (&raw mut (*place).second_va).write(None);
            (&raw mut (*place).kernel_state).write(pmu_irq_service::STATE_NONE);
            (&raw mut (*place).load_attempted).write(false);
            // `Tally::new()`, which is all zero, by words: as one write it becomes a `memset` call.
            let events = (&raw mut (*place).events).cast::<u32>();
            for word in 0..size_of::<pmu_events::Tally>() / 4 {
                events.add(word).write(black_box(0));
            }
            (&raw mut (*place).service).write(0);
            (&raw mut (*place).reset_pending).write(false);
            (&raw mut (*place).deferred).write(0);
            (&raw mut (*place).cleanup).write(0);
            (&raw mut (*place).deadline_ns).write(0);
            (&raw mut (*place).fecs_deadline_ns).write(0);
            (&raw mut (*place).fecs_start).write(None);
            (&raw mut (*place).gpccs_start).write(None);
            (&raw mut (*place).budget).write(None);
            #[cfg(not(nv_rs_edu_guest))]
            {
                (&raw mut (*place).nvdec_pending).write(false);
                (&raw mut (*place).volt_pacing).write(pmu_volt::VoltAskPacing::new());
                (&raw mut (*place).status_shape).write(None);
                (&raw mut (*place).pcie_input_rails).write(false);
                (&raw mut (*place).replies_clean).write(false);
                (&raw mut (*place).power_pacing).write(Default::default());
                (&raw mut (*place).input_limits).write(Default::default());
                (&raw mut (*place).input_limits_unknown).write(true);
                (&raw mut (*place).input_power_mw).write([0; 4]);
                (&raw mut (*place).input_limit_logged).write(false);
                (&raw mut (*place).power_floor_logged).write(false);
                (&raw mut (*place).memory_power_limit).write(Default::default());
                (&raw mut (*place).pmu_vbios).write(None);
                (&raw mut (*place).vbios_volt_bounds).write(None);
                (&raw mut (*place).vbios_standard_pwm).write(false);
                (&raw mut (*place).fan_channel_row).write(None);
                (&raw mut (*place).therm_loaded).write(false);
                (&raw mut (*place).volt_groups_loaded).write(None);
                (&raw mut (*place).volt_standard_loaded).write(false);
                (&raw mut (*place).clk_groups_loaded).write(false);
                (&raw mut (*place).perf_loaded).write(false);
                (&raw mut (*place).clock_notice).write(None);
                (&raw mut (*place).fan).write(None);
                (&raw mut (*place).hbm_ecc).write(core::mem::MaybeUninit::uninit());
            }
            Self::initialise_rpc_scratch(place);
        }
    }
    #[inline(never)]
    unsafe fn initialise_rpc_scratch(place: *mut Self) {
        unsafe {
            let pmgr_ptr = (&raw mut (*place).pmgr_rpc_buf) as *mut u8;
            for i in 0..pmu_pmgr::RPC_SIZE_PWR_MONITOR_GET_STATUS {
                core::ptr::write_volatile(pmgr_ptr.add(i), 0);
            }
            #[cfg(not(nv_rs_edu_guest))]
            {
                let power_ptr = (&raw mut (*place).power_req_buf) as *mut u8;
                for i in 0..POWER_REQ_BYTES {
                    core::ptr::write_volatile(power_ptr.add(i), 0);
                }
            }
            let volt_ptr = (&raw mut (*place).volt_rpc_buf) as *mut u8;
            for i in 0..pmu_volt::RPC_SIZE_VOLT_SET_VOLTAGE {
                core::ptr::write_volatile(volt_ptr.add(i), 0);
            }
        }
    }
    #[inline(never)]
    unsafe fn initialise_transport(place: *mut Self) {
        unsafe {
            (&raw mut (*place).transport).write(pmu_fbq::Transport::default());
        }
    }
    #[inline(never)]
    unsafe fn initialise_falcons(place: *mut Self) {
        unsafe {
            (&raw mut (*place).sec2).write(ls::LsFalcon::gv100_sec2());
            (&raw mut (*place).fecs).write(ls::LsFalcon::gv100_fecs());
            (&raw mut (*place).gpccs).write(ls::LsFalcon::gv100_gpccs());
        }
    }
}

/// What does not change while the level runs.
struct Fixed {
    default_us: u32,
    gpu_cac: u32,
    flags: flcn::GpuFlags,
    word_908: u32,
    word_69e4: u32,
    gpu_91d: bool,
    gpu_4de4: u16,
    software: Software,
    acr: ls::Acr,
    lsfm_198: u32,
    gpu_6d41: bool,
    boot: pmu_level::BootWords,
    sec2_os: u32,
    instance: u64,
    surface: u64,
    surface_bytes: u64,
}

impl Fixed {
    fn word_918(&self) -> u16 {
        u16::from(self.flags.byte_918) | u16::from(self.flags.byte_919) << 8
    }
    fn environment(&self) -> ls::Environment {
        ls::Environment {
            gpu: self.flags,
            gpu_908: self.word_908,
            gpu_91d: self.gpu_91d,
            gpu_934: self.software.gpu_934,
            gpu_4de5: self.gpu_4de4 >> 8 != 0,
            // The level refuses GPU+998 and GPU+69e4 == 4.
            resume: false,
            multi_gpu: self.gpu_cac != 0x20,
            acr: Some(self.acr),
            lsfm_198: Some(self.lsfm_198),
            // OBJMC exists on this board (levels 1 and 3 run its bodies).
            mc_present: true,
            // The GPU+23c0 object (ConfidentialCompute) is absent on a GV100
            // (reports/gpu-falcon-ls-start-validation.json).
            gpu_23c0: false,
            // Read only with GPU+4de5, which then refuses the start.
            graphics_15a3: false,
            // Read only with controls, which are zero on a GV100
            // (core `gr_level::pg_controls`).
            lpwr_23d: true,
            lpwr_controls: 0,
            clock: clock_gating::Inputs {
                gpu_22c8: Some(providers::GV100_OBJECT_22C8),
                gpu_6d41: self.gpu_6d41,
            },
        }
    }
}

/// The parts of the ACR level's services this level uses, borrowed field by
/// field so that the Graphics level can hold the registers meanwhile.
struct Parts<'a> {
    notes: Notes,
    persist: NonNull<Persist>,
    fixed: &'a Fixed,
    plan: &'a bar2_setup::Plan,
    computed: &'a placement::Placement,
    heap: &'a mut placement::InternalHeap<4>,
    dma: Option<&'a mut LinuxDma>,
    words: providers::FeatureWords,
    record: &'a mut providers::FeatureRecord,
    records: &'a [EngineRecord],
}

/// One field of the persistent state. Fields are reached one at a time
/// through the raw pointer, never through a reference to the whole struct:
/// a core routine that holds one field (the transport, the address space)
/// calls back into the provider, which touches other fields.
macro_rules! field {
    ($io:expr, $name:ident) => {
        // The storage outlives every `Parts`; the level runs on one thread
        // under the GPU's register lock, and no callback reaches the field
        // its caller holds.
        unsafe { &mut (*$io.parts.persist.as_ptr()).$name }
    };
}

/// Register, BAR2, heap-model and cross-object services of the level.
struct PmuIo<'a, 'b> {
    registers: &'a mut LockedGpuRegisters,
    parts: &'a mut Parts<'b>,
}

impl PmuIo<'_, '_> {
    fn unavailable<T>(&mut self, service: u32) -> Result<T, NvStatus> {
        let first = field!(self, service);
        if *first == 0 {
            *first = service;
        }
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn reg_read(&mut self, offset: u32) -> Result<u32, NvStatus> {
        RegisterIo::read32(self.registers, offset)
    }
    fn reg_write(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        RegisterIo::write32(self.registers, offset, value)
    }
    fn bar2_word(&mut self, offset: u32) -> Result<u32, NvStatus> {
        crate::bar2_io::read32(self.registers.pci_token(), offset)
    }
    fn bar2_store(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        crate::bar2_io::write32(self.registers.pci_token(), offset, value)
    }
    /// The original stores bytes; framebuffer memory holds the same bytes
    /// after whole-word stores, with the bytes outside the range read first.
    fn bar2_bytes(
        &mut self,
        offset: u32,
        count: usize,
        byte: impl FnMut(usize) -> u8,
    ) -> Result<(), NvStatus> {
        crate::bar2_io::store_bytes(self.registers.pci_token(), offset, count, byte)
    }
    fn bar2_read_bytes(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), NvStatus> {
        crate::bar2_io::load_bytes(self.registers.pci_token(), offset, bytes)
    }
    fn deadline(&self, microseconds: u32) -> u64 {
        let duration = if microseconds == 0 {
            self.parts.fixed.default_us
        } else {
            microseconds
        };
        self.within_budget(
            crate::clock::LinuxClock
                .monotonic_ns()
                .saturating_add(u64::from(duration) * 1000),
        )
    }
    /// A wait's deadline, cut at the budget of the starts while they run.
    fn within_budget(&self, deadline: u64) -> u64 {
        match unsafe { (*self.parts.persist.as_ptr()).budget } {
            Some(budget) => budget.clamp(deadline),
            None => deadline,
        }
    }
    fn budget_spent(&self) -> bool {
        // SAFETY: Persist outlives Parts and only this locked thread accesses the budget.
        unsafe { (*self.parts.persist.as_ptr()).budget }
            .is_some_and(|budget| budget.spent(crate::clock::LinuxClock.monotonic_ns()))
    }
    /// Whether the starts may go on; logs the step that was not made.
    fn budget_left(&self, step: u32) -> bool {
        let spent = self.budget_spent();
        if spent {
            self.parts.notes.note(NOTE_BUDGET, step);
        }
        !spent
    }
    fn expired(deadline: u64) -> NvStatus {
        if crate::clock::LinuxClock.monotonic_ns() < deadline {
            NvStatus::OK
        } else {
            flcn::TIMEOUT
        }
    }
    /// _nv031478rm, as at level 5.
    fn section(&mut self) -> Result<(), NvStatus> {
        let gpu_cac = self.parts.fixed.gpu_cac;
        if gpu_cac > 0x1f
            && !constructed::section_uses_thread_state(constructed::section_gpu_count(
                gpu_cac, None,
            ))
        {
            return Ok(());
        }
        self.unavailable(SERVICE_DEVICE_TABLE)
    }
    /// BAR2 offset of a byte of the mapped surface.
    fn surface_at(&mut self, offset: u32, bytes: usize) -> Result<u32, NvStatus> {
        let fixed = self.parts.fixed;
        let base = field!(self, space).surface_offset().ok_or(NvStatus(0x40))?;
        pmu_surface_at(base, fixed.surface_bytes, offset, bytes)
    }
    fn pass_gate(&self) -> pmu_level::PassGate {
        let fixed = self.parts.fixed;
        pmu_level::PassGate {
            gpu_915: fixed.flags.byte_915,
            gpu_917: fixed.flags.byte_917,
            gpu_918: fixed.word_918(),
            gpu_926: fixed.flags.byte_926,
            gpu_69e4: fixed.word_69e4,
        }
    }
    fn service_gate(&mut self) -> pmu_irq_service::Gate {
        let fixed = self.parts.fixed;
        pmu_irq_service::Gate {
            kernel_state: *field!(self, kernel_state),
            gpu_915: fixed.flags.byte_915,
            gpu_917: fixed.flags.byte_917,
            gpu_918: fixed.word_918(),
            gpu_926: fixed.flags.byte_926,
        }
    }
    /// A system-memory mapping into the PMU address space.
    fn map_system(
        &mut self,
        memory: Option<(Backing, DeviceMapping)>,
        bytes: u64,
    ) -> Result<Result<u64, NvStatus>, NvStatus> {
        let Some((_, mapping)) = memory else {
            return self.unavailable(SERVICE_SYSTEM_MEMORY);
        };
        let plan = self.parts.plan;
        field!(self, space).map_system(self, plan, mapping.address, bytes)
    }
    /// One mapping of the PMU address space removed (`_nv052612rm`).
    fn unmap(&mut self, va: Option<u64>, bit: u32) -> Result<(), NvStatus> {
        let Some(va) = va else {
            return Ok(());
        };
        let plan = self.parts.plan;
        let status = field!(self, space).unmap(self, plan, va)?;
        if status == NvStatus::OK {
            *field!(self, cleanup) |= bit;
            Ok(())
        } else {
            self.parts.notes.note(NOTE_MAP_STATUS, status.0);
            Err(status)
        }
    }
    /// The three steps of the class's Unload after its detach, in its order
    /// (`_nv052598rm`, `_nv052624rm`, `_nv052322rm`).
    fn unmap_step(&mut self, step: u32) -> Result<(), NvStatus> {
        match step {
            0 => {
                if field!(self, space).surface_offset().is_some() {
                    field!(self, space).surface_cpu_unmap(self)?;
                }
                let va = field!(self, surface_va).take();
                self.unmap(va, 1)
            }
            1 => {
                let va = field!(self, second_va).take();
                self.unmap(va, 2)
            }
            _ => {
                let va = field!(self, buffer_va).take();
                self.unmap(va, 4)
            }
        }
    }
    fn unmap_or_defer(&mut self, step: u32) -> Result<(), NvStatus> {
        if *field!(self, reset_pending) {
            *field!(self, deferred) |= 1 << step;
            return Ok(());
        }
        self.unmap_step(step)
    }
}

impl RegisterIo for PmuIo<'_, '_> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.reg_read(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.reg_write(offset, value)
    }
}

impl gr_level::FuseDiagnostics for PmuIo<'_, '_> {
    fn jtag_asserted(&mut self) -> Result<(), NvStatus> {
        self.parts.notes.note(NOTE_DIAGNOSTIC, 0x8e);
        Ok(())
    }
}

impl bar2_setup::Io for PmuIo<'_, '_> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.reg_read(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.reg_write(offset, value)
    }
    fn bar2_read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.bar2_word(offset)
    }
    fn bar2_write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.bar2_store(offset, value)
    }
    /// The mapping is uncached, so stores are not buffered.
    fn write_combine_flush(&mut self) {}
    fn timeout_start(&mut self, _wait: bar2_setup::Wait) {
        *field!(self, deadline_ns) = self.deadline(0);
    }
    fn timeout_check(&mut self, _wait: bar2_setup::Wait) -> NvStatus {
        if Self::expired(*field!(self, deadline_ns)) == NvStatus::OK {
            NvStatus::OK
        } else {
            bar2_setup::TIMEOUT
        }
    }
    fn l2_invalidate_evict(&mut self, _flags: u32) -> Result<(), NvStatus> {
        self.unavailable(SERVICE_LEVEL2_CACHE)
    }
}

impl pmu_bar2::Io for PmuIo<'_, '_> {
    fn bar2_copy_to(&mut self, offset: u32, bytes: &[u8]) -> Result<(), NvStatus> {
        self.bar2_bytes(offset, bytes.len(), |index| bytes[index])
    }
    fn bar2_fill(&mut self, offset: u32, value: u8, bytes: u32) -> Result<(), NvStatus> {
        self.bar2_bytes(offset, bytes as usize, |_| black_box(value))
    }
    fn bar2_write64(&mut self, offset: u32, value: u64) -> Result<(), NvStatus> {
        self.bar2_store(offset, value as u32)?;
        self.bar2_store(offset + 4, (value >> 32) as u32)
    }
    /// From the heap model, after the requests of the ACR load were
    /// released: the original's order.
    fn allocate_level(&mut self) -> Result<Result<u64, NvStatus>, NvStatus> {
        let levels = field!(self, levels);
        let Some(slot) = levels.iter().position(Option::is_none) else {
            return self.unavailable(SERVICE_PAGE_LEVELS);
        };
        Ok(
            match self.parts.heap.allocate(placement::PAGE_LEVEL_REQUEST) {
                Ok(allocation) => {
                    levels[slot] = Some(allocation);
                    Ok(allocation.address)
                }
                Err(_) => Err(NvStatus(0x1a)),
            },
        )
    }
    fn release_level(&mut self, address: u64) -> Result<(), NvStatus> {
        for slot in field!(self, levels).iter_mut() {
            if let Some(allocation) = *slot {
                if allocation.address == address {
                    *slot = None;
                    return self
                        .parts
                        .heap
                        .release(allocation)
                        .map_err(|_| NvStatus::INVALID_ARGUMENT);
                }
            }
        }
        Err(NvStatus::INVALID_ARGUMENT)
    }
    /// `_nv052303rm` (core `pmu_ls_start::unbind`). The class's Unload
    /// cleared Falcon+3af before the mappings go.
    fn unbind(&mut self) -> Result<NvStatus, NvStatus> {
        let fixed = self.parts.fixed;
        let status = pmu_ls_start::unbind(
            self,
            &pmu_ls_start::UnbindInputs {
                gpu_917: fixed.flags.byte_917,
                gpu_918: fixed.word_918(),
                gpu_926: fixed.flags.byte_926,
                falcon_3af: false,
                mode: 1,
            },
        )?;
        self.parts.notes.note(NOTE_UNBIND, status.0);
        Ok(status)
    }
}

impl clock_gating::Services for PmuIo<'_, '_> {
    fn feature_state(&mut self, feature: u32, descriptor: u32) -> Result<u32, NvStatus> {
        providers::feature_state(
            &mut self.parts.notes,
            &self.parts.words,
            self.parts.record,
            feature,
            descriptor,
        )
    }
    fn record_feature(
        &mut self,
        feature: u32,
        descriptor: u32,
        flag: bool,
    ) -> Result<(), NvStatus> {
        providers::record_feature(
            &mut self.parts.notes,
            self.parts.record,
            feature,
            descriptor,
            flag,
        )
    }
    fn graphics_select(&mut self) -> Result<(), NvStatus> {
        self.unavailable(SERVICE_CLOCK)
    }
    fn graphics_write32(&mut self, _offset: u32, _value: u32) -> Result<(), NvStatus> {
        self.unavailable(SERVICE_CLOCK)
    }
    fn nv042890(&mut self) -> Result<bool, NvStatus> {
        self.unavailable(SERVICE_CLOCK)
    }
    fn nv042924(&mut self) -> Result<(), NvStatus> {
        self.unavailable(SERVICE_CLOCK)
    }
    fn nv042925(&mut self) -> Result<(), NvStatus> {
        self.unavailable(SERVICE_CLOCK)
    }
    fn child_slot_118(&mut self, _flag: bool) -> Result<(), NvStatus> {
        self.unavailable(SERVICE_CLOCK)
    }
    fn child_slot_178(&mut self, _offset: u32) -> Result<bool, NvStatus> {
        self.unavailable(SERVICE_CLOCK)
    }
    fn graphics_slot_c78(&mut self) -> Result<u32, NvStatus> {
        self.unavailable(SERVICE_CLOCK)
    }
    fn graphics_slot_1038(&mut self) -> Result<(), NvStatus> {
        self.unavailable(SERVICE_CLOCK)
    }
}

impl flcn::Io for PmuIo<'_, '_> {
    type Timeout = u64;
    fn delay_us(&mut self, microseconds: u32) -> Result<(), NvStatus> {
        unsafe { nv_rs_os_busy_us(microseconds) };
        Ok(())
    }
    fn timeout_reset(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn timeout_start(&mut self, microseconds: u32, _flags: u32) -> Result<u64, NvStatus> {
        Ok(self.deadline(microseconds))
    }
    fn timeout_check(&mut self, timeout: &mut u64, _line: u32) -> Result<NvStatus, NvStatus> {
        Ok(Self::expired(*timeout))
    }
    /// KernelFifo+1b8 over this GPU's engine records, as at level 5.
    fn fifo_lookup(
        &mut self,
        input_type: u32,
        input: u32,
        output_type: u32,
    ) -> Result<Result<u32, NvStatus>, NvStatus> {
        if input_type == constructed::INPUT_MMU_FAULT {
            return self.unavailable(SERVICE_FIFO_170);
        }
        constructed::kernel_fifo_slot_1b8(self.parts.records, 0, input_type, input, output_type)
    }
    fn gpu_section(&mut self, _begin: bool) -> Result<(), NvStatus> {
        self.section()
    }
    fn lsfm_manages_falcon(&mut self) -> Result<bool, NvStatus> {
        self.unavailable(SERVICE_FALCON)
    }
    fn vbios_slot_270(&mut self) -> Result<bool, NvStatus> {
        Ok(constructed::GV100_VBIOS_SLOT_270)
    }
    fn fuse_register_67c(&mut self) -> Result<u32, NvStatus> {
        self.unavailable(SERVICE_FALCON)
    }
    fn gpu_slot_3b8(&mut self) -> Result<bool, NvStatus> {
        self.unavailable(SERVICE_FALCON)
    }
}

impl ls::Io for PmuIo<'_, '_> {
    /// `_nv043191rm`: the region request once, then the bootstrap request
    /// (core `pmu_fbq`), with the gates of `_nv052461rm`.
    fn lsfm_request(&mut self, falcon: u32, flags: u32, word: u32) -> Result<NvStatus, NvStatus> {
        if word != 0 {
            return self.unavailable(SERVICE_REQUEST_WORD);
        }
        let fixed = self.parts.fixed;
        let gate = pmu_level::request_gate(&pmu_level::RequestGate {
            gpu_917: fixed.flags.byte_917,
            gpu_918: fixed.word_918(),
            gpu_926: fixed.flags.byte_926,
            gpu_c98: fixed.software.gpu_c98,
            gpu_d78: fixed.software.gpu_d78,
            // Set only by the halt handler, which ends the level's start.
            kernel_48: false,
        })?;
        let result = match gate {
            Some(status) => Ok(status),
            None => {
                let transport = field!(self, transport);
                transport.falcon_request(self, falcon, flags, REGION)
            }
        };
        self.parts
            .notes
            .note(NOTE_REQUEST + (falcon & 0xf), status_code(result));
        // The original logs a failed request and starts the Falcon all the
        // same. This level does not start a Falcon the PMU did not report
        // as bootstrapped: the failure ends the start as a provider failure.
        match result {
            Ok(NvStatus::OK) => Ok(NvStatus::OK),
            Ok(status) | Err(status) => Err(status),
        }
    }
    /// The command of the SEC2 unload needs the SEC2 queue transport, which
    /// is not reproduced. The original only logs a failed command and goes
    /// on to the reset; that path is taken.
    fn sec2_command(&mut self, _unit: u8, _size: u8) -> Result<NvStatus, NvStatus> {
        Ok(NvStatus::NOT_SUPPORTED)
    }
    fn yield_now(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
}

impl pmu_ls_start::Io for PmuIo<'_, '_> {
    type Timeout = u64;
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.reg_read(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.reg_write(offset, value)
    }
    fn timeout_start(&mut self) -> Result<u64, NvStatus> {
        Ok(self.deadline(0))
    }
    fn timeout_check(&mut self, timeout: &mut u64, _line: u32) -> Result<NvStatus, NvStatus> {
        Ok(Self::expired(*timeout))
    }
    fn gpu_section(&mut self, _begin: bool) -> Result<(), NvStatus> {
        self.section()
    }
    fn feature_state(&mut self, feature: u32, engine: u32) -> Result<u32, NvStatus> {
        clock_gating::Services::feature_state(self, feature, engine)
    }
    fn record_feature(&mut self, feature: u32, engine: u32, on: bool) -> Result<(), NvStatus> {
        clock_gating::Services::record_feature(self, feature, engine, on)
    }
    /// OBJVBIOS+238 `_nv060173rm`: scratch register 0x1580 + 4 * index.
    fn vbios_slot_238(&mut self, argument: u32) -> Result<u32, NvStatus> {
        inputs::vbios_slot_238(self, argument)
    }
    /// `_nv003596rm` -> `_nv029092rm`: nothing without GPU+998, which the
    /// level refuses.
    fn gcx_slot_30(&mut self) -> Result<NvStatus, NvStatus> {
        pmu_level::gcx_child_slot_30(self.parts.fixed.software.gpu_998)
    }
    /// MemoryManager+358 selects the 4 KiB page size without an access
    /// (as `acr_load_bar2`).
    fn page_size(&mut self, _memory: pmu_ls_start::Memory) -> Result<NvStatus, NvStatus> {
        Ok(NvStatus::OK)
    }
    /// The surface: the first half of its mapping (`pmu_bar2`: the root
    /// directory); the rest follows the bind in `surface_store_address`. The
    /// two system-memory mappings are whole.
    fn address_space_map(
        &mut self,
        memory: pmu_ls_start::Memory,
    ) -> Result<Result<u64, NvStatus>, NvStatus> {
        let plan = self.parts.plan;
        let (result, slot, code) = match memory {
            pmu_ls_start::Memory::Surface => (
                field!(self, space).map_begin(self, plan)?,
                0,
                NOTE_SURFACE_VA,
            ),
            pmu_ls_start::Memory::Buffer => {
                let memory = *field!(self, buffer);
                (self.map_system(memory, BUFFER_BYTES)?, 1, NOTE_BUFFER_VA)
            }
            pmu_ls_start::Memory::Second => {
                let memory = *field!(self, second);
                (self.map_system(memory, SECOND_BYTES)?, 2, NOTE_SECOND_VA)
            }
        };
        match result {
            Ok(va) => {
                match slot {
                    0 => *field!(self, surface_va) = Some(va),
                    1 => *field!(self, buffer_va) = Some(va),
                    _ => *field!(self, second_va) = Some(va),
                }
                self.parts.notes.note(code, (va >> 12) as u32);
            }
            Err(status) => self.parts.notes.note(NOTE_MAP_STATUS, status.0),
        }
        Ok(result)
    }
    fn instance_block_init(&mut self) -> Result<NvStatus, NvStatus> {
        let plan = self.parts.plan;
        let space = field!(self, space);
        if let Some(root) = space.root() {
            self.parts.notes.note(NOTE_ROOT, (root >> 12) as u32);
        }
        space.instance_block_init(self, plan)
    }
    /// KernelBus+4a8 with argument 1 and `_nv039553rm`.
    fn bus_flush(&mut self) -> Result<(), NvStatus> {
        let plan = self.parts.plan;
        pmu_bar2::bus_flush(self, plan)
    }
    /// After the bind: the directories, page tables and entries of the
    /// surface's mapping, its CPU mapping and the store of its address. A
    /// mapping status other than zero is logged and reported as "not
    /// mapped" (the original returns that status from the Load).
    fn surface_store_address(&mut self, address: u64) -> Result<bool, NvStatus> {
        if address != self.parts.fixed.surface {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let plan = self.parts.plan;
        let status = field!(self, space).map_finish(self, plan)?;
        if status != NvStatus::OK {
            self.parts.notes.note(NOTE_MAP_STATUS, status.0);
            return Ok(false);
        }
        let offset = field!(self, space).surface_cpu_map(self, plan)?;
        self.parts.notes.note(NOTE_SURFACE_BAR2, offset);
        field!(self, space).surface_store_address(self)
    }
    fn clock_frequency_khz(&mut self) -> Result<Result<u32, NvStatus>, NvStatus> {
        let software = &self.parts.fixed.software;
        let (gpu_90e, gpu_4de2) = (software.gpu_90e, software.gpu_4de2);
        let result = pmu_level::clock_domain_13_khz(self, gpu_90e, gpu_4de2)?;
        self.parts.notes.note(
            NOTE_CLOCK_KHZ,
            match result {
                Ok(value) => value,
                Err(status) => 0x8000_0000 | status.0,
            },
        );
        Ok(result)
    }
    fn fuse_slot_150(&mut self) -> Result<(NvStatus, bool), NvStatus> {
        let fixed = self.parts.fixed;
        let (status, byte) = pmu_level::fuse_slot_150(
            self,
            fixed.software.gpu_92b,
            fixed.gpu_4de4 & 0xff != 0,
            GV100_JTAG_108,
        )?;
        self.parts
            .notes
            .note(NOTE_FUSE_150, status.0 & 0xffff | u32::from(byte) << 16);
        Ok((status, byte))
    }
    /// The Falcon debug capture is not reproduced; no status depends on it.
    fn state_dump(&mut self) -> Result<(), NvStatus> {
        self.parts.notes.note(NOTE_DUMP, 1);
        Ok(())
    }
}

impl pmu_fbq::Io for PmuIo<'_, '_> {
    type Timeout = u64;
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.reg_read(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        // Staging and flushing the command can consume the remaining time.
        // Refuse before the head store so publish releases the reservation.
        #[cfg(not(nv_rs_edu_guest))]
        let nvdec = offset == pmu_fbq::LPQ_HEAD && *field!(self, nvdec_pending);
        #[cfg(not(nv_rs_edu_guest))]
        if nvdec && self.budget_spent() {
            return Err(pmu_fbq::TIMEOUT);
        }
        self.reg_write(offset, value)?;
        #[cfg(not(nv_rs_edu_guest))]
        if nvdec {
            *field!(self, nvdec_pending) = false;
        }
        Ok(())
    }
    fn surface_read(&mut self, offset: u32, out: &mut [u8]) -> Result<(), NvStatus> {
        let at = self.surface_at(offset, out.len())?;
        self.bar2_read_bytes(at, out)
    }
    fn surface_write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), NvStatus> {
        let at = self.surface_at(offset, bytes.len())?;
        self.bar2_bytes(at, bytes.len(), |index| bytes[index])
    }
    /// One element: the header, the request and zeros, as the original's
    /// single copy of 0x800 bytes leaves it.
    fn surface_write_command(
        &mut self,
        offset: u32,
        header: &[u8; pmu_fbq::REQUEST_OFFSET as usize],
        request: &[u8],
    ) -> Result<(), NvStatus> {
        let element = pmu_fbq::COMMAND_ELEMENT as usize;
        let at = self.surface_at(offset, element)?;
        let used = header.len() + request.len();
        if used > element {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        self.bar2_bytes(at, element, |index| {
            if index < header.len() {
                header[index]
            } else if index < used {
                request[index - header.len()]
            } else {
                black_box(0)
            }
        })
    }
    /// KernelBus+4a8 with argument 3 (core `pmu_level::kernel_bus_flush`).
    fn bus_flush(&mut self) -> Result<(), NvStatus> {
        let fixed = self.parts.fixed;
        let gates = pmu_level::BusGates {
            gpu_915: fixed.flags.byte_915,
            gpu_917: fixed.flags.byte_917,
            gpu_918: fixed.word_918(),
            gpu_926: fixed.flags.byte_926,
            ..pmu_level::BusGates::running(true)
        };
        let flush = pmu_level::kernel_bus_flush(3, &gates);
        if flush.section {
            self.section()?;
        }
        if flush.fence {
            core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
        }
        if flush.bar2_read {
            let plan = self.parts.plan;
            bar2_setup::flush_page_read(self, plan).map_err(|_| NvStatus(0xffff))?;
        }
        if flush.pramin_read {
            self.reg_read(pmu_level::PRAMIN)?;
        }
        Ok(())
    }
    fn timeout_start(&mut self) -> Result<u64, NvStatus> {
        Ok(self.deadline(0))
    }
    fn timeout_check(&mut self, timeout: &mut u64, _line: u32) -> Result<NvStatus, NvStatus> {
        Ok(Self::expired(*timeout))
    }
    /// The deciding part of a service pass (core `pmu_level`): BOOT0 and the
    /// PMC word.
    fn interrupt_pass(&mut self) -> Result<bool, NvStatus> {
        let gate = self.pass_gate();
        let mask = pmu_pmc_mask();
        pmu_level::interrupt_pass(self, &gate, mask)
    }
    /// No client engine exists on this path.
    fn init_done(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn gpu_section(&mut self, _begin: bool) -> Result<(), NvStatus> {
        self.section()
    }
    /// `_nv043198rm`: the three Falcons are registered with byte +3ac clear.
    fn falcon_lookup(&mut self, falcon: u32) -> Result<Option<bool>, NvStatus> {
        Ok(match falcon {
            pmu_fbq::FALCON_SEC2
            | pmu_fbq::FALCON_FECS
            | pmu_fbq::FALCON_GPCCS
            | wpr_blob::FALCON_NVDEC => Some(pmu_level::GV100_FALCON_3AC),
            _ => None,
        })
    }
    /// The statistics of `_nv052459rm` are not kept: their timer read is
    /// not provided, and nothing reads them.
    fn event_time(&mut self) -> Result<u32, NvStatus> {
        Ok(0)
    }
    /// Every event is counted and dropped, as the original drops a pair it
    /// has no function for. The functions it does have belong to engines
    /// that do not exist on this path. The first event of each pair is logged.
    fn event(
        &mut self,
        handler: Option<&'static pmu_events::Handler>,
        message: &[u8; pmu_fbq::MESSAGE_ELEMENT as usize],
    ) -> Result<NvStatus, NvStatus> {
        if !field!(self, events).count(message) {
            return Ok(NvStatus::OK);
        }
        let detach = (message[5], message[6]) == pmu_events::DETACHED;
        self.parts.notes.note(
            NOTE_EVENT,
            u32::from(message[5]) << 24
                | u32::from(message[6]) << 16
                | u32::from(message[1]) << 8
                | u32::from(handler.is_some())
                | u32::from(detach) << 1,
        );
        self.parts.notes.note(
            NOTE_EVENT_LENGTH,
            u32::from(u16::from_le_bytes([message[0xa], message[0xb]]))
                | u32::from(u16::from_le_bytes([message[0xc], message[0xd]])) << 16,
        );
        Ok(NvStatus::OK)
    }
    fn state_dump(&mut self, kind: u32) -> Result<(), NvStatus> {
        self.parts.notes.note(NOTE_DUMP, 0x100 | kind);
        Ok(())
    }
    /// The halt function `_nv052476rm` is not reproduced: the PMU halted,
    /// and the wait that saw it ends.
    fn halted(&mut self) -> Result<(), NvStatus> {
        let exci = self.registers.read32(0x0010_a0d0).unwrap_or(0);
        let dbg = self.registers.read32(0x0010_a094).unwrap_or(0);
        // ICD register index 0x15 is Falcon PC (`(0x15 << 8) | 8 = 0x1508`), matching
        // `pmu_log_halt_icd`; `0x0e08` previously read `r14`.
        let _ = self.registers.write32(0x0010_a200, 0x0000_1508);
        let pc = self.registers.read32(0x0010_a20c).unwrap_or(0);
        self.parts.notes.note(NOTE_DUMP, 0x200);
        self.parts.notes.note(NOTE_DUMP + 1, exci);
        self.parts.notes.note(NOTE_DUMP + 2, dbg);
        self.parts.notes.note(NOTE_DUMP + 3, pc);
        self.unavailable(SERVICE_HALT)
    }
}

#[cfg(not(nv_rs_edu_guest))]
impl fan_cooler::PmuFanIo for PmuIo<'_, '_> {
    fn pmu_fan_identity(&self, transport: &pmu_fbq::Transport) -> Option<fan_cooler::PmuFanIdentity> {
        // SAFETY: only the address of the live Persist's field is taken.
        let own = unsafe { &raw const (*self.parts.persist.as_ptr()).transport };
        core::ptr::eq(transport, own).then(|| fan_cooler::PmuFanIdentity {
            // SAFETY: the locked GPU registers provide the live PCI token.
            gpu_id: unsafe { nv_rs_pci_gpu_id(self.registers.pci_token()) },
            // Each PMU session has a new transport, with an id of its own.
            generation: 1,
        })
    }
}

impl pmu_level::MemoryIo for PmuIo<'_, '_> {
    type Timeout = u64;
    fn timeout_start(&mut self) -> Result<u64, NvStatus> {
        Ok(self.deadline(0))
    }
    fn timeout_check(&mut self, timeout: &mut u64, _line: u32) -> Result<NvStatus, NvStatus> {
        Ok(Self::expired(*timeout))
    }
    fn yield_now(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    /// `_nv043006rm` never acts on a GV100 (core `pmu_level::lpwr_043006_acts`).
    fn lpwr_043006(&mut self, _enable: bool) -> Result<NvStatus, NvStatus> {
        Ok(NvStatus::OK)
    }
}

impl pmu_unload::Io for PmuIo<'_, '_> {
    /// `_nv044310rm(gpu, MemorySystem, 0)`; the Unload does not test its
    /// status.
    fn memory_system_quiesce(&mut self) -> Result<(), NvStatus> {
        let status = pmu_level::memory_system_044310(self, 0, true)?;
        self.parts.notes.note(NOTE_QUIESCE, status.0);
        Ok(())
    }
    /// `_nv052253rm` needs the services of the ACR unload (its halt request
    /// programs the flush page), which this provider does not hold: the
    /// level runs it right after the Unload returned, and the unmappings
    /// that follow it in the original wait for it.
    fn reset_after_failure(&mut self) -> Result<(), NvStatus> {
        *field!(self, reset_pending) = true;
        Ok(())
    }
    /// `_nv052598rm`: the surface's CPU mapping and its mapping in the PMU
    /// address space.
    fn surface_cpu_unmap(&mut self) -> Result<(), NvStatus> {
        self.unmap_or_defer(0)
    }
    /// `_nv052624rm`: the second surface (PMU+e88).
    fn surface_unmap(&mut self) -> Result<(), NvStatus> {
        self.unmap_or_defer(1)
    }
    /// `_nv052322rm`: the buffer.
    fn buffer_unmap(&mut self) -> Result<(), NvStatus> {
        self.unmap_or_defer(2)
    }
}

impl fecs_mailbox::SubmitIo for PmuIo<'_, '_> {
    type Unavailable = NvStatus;
    /// The Lpwr preparation of `_nv033685rm` is empty with a control word
    /// of zero (reports/gpu-graphics-fecs-start-validation.json).
    fn prepare_submit(&mut self, _raw_method: u32) -> Result<(), NvStatus> {
        Ok(())
    }
}

impl fecs_mailbox::WaitIo for PmuIo<'_, '_> {
    type Unavailable = NvStatus;
    fn reset_timeout(&mut self) -> Result<NvStatus, NvStatus> {
        Ok(NvStatus::OK)
    }
    /// As at the lower levels: the interval on the Linux monotonic clock,
    /// without the thread-state timeout and the flags.
    fn start_timer(&mut self, window: fecs_mailbox::Window) -> Result<(), NvStatus> {
        let deadline = self.within_budget(
            crate::clock::LinuxClock
                .monotonic_ns()
                .saturating_add(u64::from(window.interval) * 1000),
        );
        *field!(self, fecs_deadline_ns) = deadline;
        Ok(())
    }
    fn check_timeout(&mut self) -> Result<NvStatus, NvStatus> {
        Ok(Self::expired(*field!(self, fecs_deadline_ns)))
    }
    fn invalid_condition(
        &mut self,
        _side: fecs_mailbox::Side,
        operation: u32,
    ) -> Result<(), NvStatus> {
        self.parts
            .notes
            .note(NOTE_DIAGNOSTIC, 0x4000_0000 | operation);
        Ok(())
    }
    fn extra_work_033180(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn yield_049819(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn report_failure(
        &mut self,
        kind: fecs_mailbox::FailureKind,
        _tag: u32,
        index: u32,
        value: u32,
    ) -> Result<(), NvStatus> {
        let kind = match kind {
            fecs_mailbox::FailureKind::Timeout => 1,
            fecs_mailbox::FailureKind::Rejected => 2,
        };
        self.parts
            .notes
            .note(NOTE_FECS_FAILURE, kind << 24 | (index & 0xff) << 16);
        self.parts.notes.note(NOTE_FECS_FAILURE_VALUE, value);
        Ok(())
    }
}

impl fecs::Io for PmuIo<'_, '_> {
    /// Graphics+10e0 `_nv031609rm`: the FECS start, and when it returned
    /// zero the GPCCS start; the status of the last one called.
    fn start_falcons(&mut self) -> Result<NvStatus, NvStatus> {
        let environment = self.parts.fixed.environment();
        let falcon = field!(self, fecs);
        let started = ls::fecs_start(self, falcon, &environment, ls::FecsInputs::GV100);
        let status = self.falcon_status(started, NOTE_FECS_START)?;
        *field!(self, fecs_start) = Some(status.0);
        if status != NvStatus::OK {
            return Ok(status);
        }
        let falcon = field!(self, gpccs);
        let started = ls::gpccs_start(self, falcon, &environment);
        let status = self.falcon_status(started, NOTE_GPCCS_START)?;
        *field!(self, gpccs_start) = Some(status.0);
        Ok(status)
    }
    fn assertion(&mut self, line: u32) -> Result<(), NvStatus> {
        self.parts.notes.note(NOTE_DIAGNOSTIC, line);
        Ok(())
    }
    fn status_report(&mut self, status: NvStatus, line: u32) -> Result<(), NvStatus> {
        self.parts.notes.note(
            NOTE_DIAGNOSTIC,
            0x8000_0000 | line << 16 | status.0 & 0xffff,
        );
        Ok(())
    }
}

impl PmuIo<'_, '_> {
    /// Logs a Falcon routine's result; a refusal of the core is a provider
    /// failure of the caller.
    fn falcon_status(
        &mut self,
        result: Result<NvStatus, ls::Error>,
        code: u32,
    ) -> Result<NvStatus, NvStatus> {
        let result = match result {
            Ok(status) => Ok(status),
            Err(ls::Error::Provider(status)) => Err(status),
            Err(ls::Error::Unsupported(text)) => {
                self.parts.notes.note(NOTE_REFUSAL_TEXT, text_code(text));
                Err(NvStatus::NOT_SUPPORTED)
            }
        };
        self.parts.notes.note(code, status_code(result));
        result
    }
}

/// The PMC mask of the PMU's row of the interrupt table.
fn pmu_pmc_mask() -> u32 {
    let mut mask = 0;
    for row in &intr_table::FIXED_ROWS {
        if row.engine == PMU_ENGINE {
            mask = row.pmc;
        }
    }
    mask
}

/// A page-aligned coherent allocation (zeroed by the adapter) and its bus
/// address.
fn system_memory(dma: &mut LinuxDma, bytes: u64) -> Option<(Backing, DeviceMapping)> {
    let backing = dma.allocate(bytes, PAGE).ok()?;
    match dma.map(&backing) {
        Ok(mapping) => Some((backing, mapping)),
        Err(_) => {
            let _ = dma.release(&backing);
            None
        }
    }
}

fn system_release(dma: &mut LinuxDma, memory: (Backing, DeviceMapping)) -> bool {
    let unmapped = dma.unmap(&memory.0, &memory.1).is_ok();
    dma.release(&memory.0).is_ok() && unmapped
}

/// A loader record of the container, decoded into `scratch`.
#[inline(never)]
fn loader_record<'a>(
    pack: &Pack<'_>,
    descriptor: u32,
    scratch: &'a mut [u8],
    workspace: &mut Workspace,
) -> Option<&'a [u8]> {
    let record = pack.descriptor(descriptor)?;
    let bytes = record.header.decoded_size as usize;
    let output = scratch.get_mut(..bytes)?;
    firmware_unpack::unpack(
        record.header,
        record.stored,
        output,
        workspace,
        firmware_unpack::Limits {
            max_output: bytes,
            max_blocks: 4096,
            max_symbols: 1 << 24,
        },
    )
    .ok()?;
    Some(output)
}

/// What the level needs from the levels below, and its results.
pub(crate) struct Level<'a> {
    pub(crate) lease: &'a GpuLease,
    pub(crate) firmware: &'a Result<LoadedPack, firmware_pack::Error>,
    pub(crate) plan: &'a bar2_setup::Plan,
    pub(crate) computed: &'a placement::Placement,
    pub(crate) placed: Option<Placed>,
    /// The ACR level's result (load, this level, unload).
    pub(crate) acr: Option<Result<(), i32>>,
    /// This level's own result; `None` when the ACR level did not call it.
    pub(crate) result: Option<Result<(), i32>>,
    pub(crate) runtime_retirement: Option<RuntimeRetirement>,
    /// Graphics+15ab, once the level read it.
    pub(crate) skip_reset: Option<bool>,
    /// The Graphics level completed its StateUnload after a Falcon start.
    pub(crate) falcons_started: bool,
}

impl Between for Level<'_> {
    fn run(
        &mut self,
        guard: &mut LockedGpuRegisters,
        _records: &[EngineRecord],
        heap: &placement::InternalHeap<4>,
    ) {
        let mut inner = Inner {
            lease: self.lease,
            firmware: self.firmware,
            computed: self.computed,
            fixed: None,
            storage: None,
            pending_cleanup: None,
            result: None,
            runtime_retirement: None,
            falcons_started: false,
        };
        self.acr = Some(acr_bringup::run(
            self.lease,
            guard,
            self.firmware,
            self.plan,
            self.computed.comptag_store,
            *heap,
            self.placed,
            Some(&mut inner),
        ));
        self.result = inner.result;
        self.runtime_retirement = inner.runtime_retirement;
        self.falcons_started = inner.falcons_started;
        self.skip_reset = inner
            .fixed
            .as_ref()
            .and_then(|fixed| fixed.software.skip_reset.ok())
            .map(|value| value.is_some_and(|value| value != 0));
    }

    fn defer_fifo_unload(&self) -> bool {
        self.runtime_retirement
            .is_some_and(RuntimeRetirement::retains_hardware)
    }

    #[cfg(not(nv_rs_edu_guest))]
    fn record_deferred_fifo_unload(&mut self, unload: crate::fifo_bringup::DeferredFifoUnload) {
        if let Some(retirement) = self.runtime_retirement {
            // SAFETY: `retirement.slot` owns the deferred `RuntimeHoldState` in `LIVE_ENGINES`.
            unsafe {
                crate::rmapi_node::set_runtime_deferred_fifo_unload(retirement.slot, unload);
            }
        }
    }
}

/// Executes Graphics PostUnload `_nv033666rm` (`gr_fecs_start::post_unload`) over
/// any `RegisterIo` implementation, shared by normal teardown (`Level::post_unload`)
/// and deferred runtime recovery (`bar1_bringup::retire_engine_and_bar2`).
pub(crate) fn run_post_unload_on_io<R: RegisterIo>(
    io: &mut R,
    pci: *mut core::ffi::c_void,
    skip_reset: bool,
) -> Result<(), i32> {
    struct Post<'a, R>(&'a mut R);
    impl<R: RegisterIo> RegisterIo for Post<'_, R> {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            RegisterIo::read32(self.0, offset)
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            RegisterIo::write32(self.0, offset, value)
        }
    }
    impl<R: RegisterIo> fecs::PostUnloadIo for Post<'_, R> {
        fn delay_us(&mut self, microseconds: u32) -> Result<(), NvStatus> {
            // SAFETY: scalar microsecond delay helper with no aliasing invariants.
            unsafe { nv_rs_os_busy_us(microseconds) };
            Ok(())
        }
    }
    let notes = Notes(pci);
    let status = fecs::post_unload(&mut Post(io), skip_reset);
    notes.note(NOTE_POST_UNLOAD, status_code(status));
    if status == Ok(NvStatus::OK) {
        Ok(())
    } else {
        Err(-5)
    }
}

/// Runs Graphics PostUnload `_nv033666rm` over a live `pci` handle during deferred
/// runtime recovery once engine retirement (including IRQ quiescence) succeeds.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn run_post_unload_on_pci(
    pci: *mut core::ffi::c_void,
    skip_reset: bool,
) -> Result<(), i32> {
    if pci.is_null() {
        return Err(-19);
    }
    if crate::rmapi_engine::pci_is_removed(pci) {
        return Ok(());
    }
    let mut io = crate::rmapi_engine::PciCheckedIo(pci);
    match run_post_unload_on_io(&mut io, pci, skip_reset) {
        Ok(()) => Ok(()),
        Err(_) if crate::rmapi_engine::pci_is_removed(pci) => Ok(()),
        Err(err) => Err(err),
    }
}

impl Level<'_> {
    /// Returns `Some(skip_reset)` when Graphics PostUnload must run once deferred
    /// engine retirement succeeds.
    #[cfg(not(nv_rs_edu_guest))]
    pub(crate) fn deferred_post_unload_skip_reset(&self) -> Option<bool> {
        if self.falcons_started {
            self.skip_reset
        } else {
            None
        }
    }

    /// Graphics PostUnload `_nv033666rm` (core `gr_fecs_start::post_unload`),
    /// after the host unload: Graphics is disabled in PMC, which stops FECS
    /// and GPCCS whatever the level's PMC restore finds to restore. Only
    /// after a Falcon start.
    pub(crate) fn post_unload(&self, guard: &mut LockedGpuRegisters) {
        let (true, Some(skip)) = (self.falcons_started, self.skip_reset) else {
            return;
        };
        let pci = guard.pci_token();
        let _ = run_post_unload_on_io(guard, pci, skip);
    }
}

/// The part that runs inside the ACR level.
struct Inner<'a> {
    lease: &'a GpuLease,
    firmware: &'a Result<LoadedPack, firmware_pack::Error>,
    computed: &'a placement::Placement,
    fixed: Option<Fixed>,
    /// Storage of the `Persist`.
    storage: Option<Storage>,
    pending_cleanup: Option<PendingCleanup>,
    result: Option<Result<(), i32>>,
    runtime_retirement: Option<RuntimeRetirement>,
    falcons_started: bool,
}

struct PendingCleanup {
    unloaded: Unloaded,
    steps: u32,
    runtime_hold: Result<(), RuntimeHoldError>,
}

impl Inner<'_> {
    fn refuse(&mut self, notes: &Notes, reason: u32) -> bool {
        notes.note(NOTE_REFUSAL, reason);
        notes.note(NOTE_STAGE, STAGE_REFUSED);
        self.result = Some(Err(-95));
        false
    }
}

/// The boot words of the PMU image and the OS word of the SEC2 image.
#[inline(never)]
fn image_words(prepared: &Prepared<'_>) -> Option<(pmu_level::BootWords, u32)> {
    let scratch = Storage::zeroed(RECORD_BYTES)?;
    // Exclusively owned and zeroed until the end of this function.
    let scratch = unsafe {
        core::slice::from_raw_parts_mut(scratch.pointer.cast::<u8>().as_ptr(), RECORD_BYTES)
    };
    // Called between the steps of the ACR level.
    let workspace = unsafe { prepared.workspace() };
    let boot = pmu_level::pmu_boot_words(prepared.pack, scratch, workspace)?;
    let record = loader_record(
        prepared.pack,
        wpr_blob::gv100::SEC2_LOADER,
        scratch,
        workspace,
    )?;
    Some((boot, ls::loader_os_word(record)?))
}

impl WhileLoaded for Inner<'_> {
    /// Every refusal of the level: nothing is written before it returns.
    #[inline(never)]
    fn prepare(
        &mut self,
        guard: &mut LockedGpuRegisters,
        prepared: &Prepared<'_>,
        composed: &wpr_blob::Composed,
    ) -> bool {
        let notes = Notes(guard.pci_token());
        let Ok(software) = software(self.lease, guard) else {
            return self.refuse(&notes, REFUSAL_SOFTWARE);
        };
        notes.note(
            NOTE_GPU_BYTES,
            u32::from(software.gpu_90c)
                | u32::from(software.gpu_916) << 1
                | u32::from(software.gpu_6d59) << 2
                | u32::from(software.gpu_998) << 3
                | u32::from(software.gpu_92b) << 4
                | u32::from(software.gpu_934) << 5
                | u32::from(software.gpu_90e) << 6
                | u32::from(software.gpu_4de2) << 7
                | u32::from(software.gpu_c98) << 8
                | u32::from(software.gpu_d78) << 9
                | (software.gpu_1e18 & 0xffff) << 16,
        );
        let flags = prepared.software.flags;
        let check = prepared.extra.check;
        let (Ok(size_keys), Ok(_)) = (software.size_keys, software.skip_reset) else {
            return self.refuse(&notes, REFUSAL_SOFTWARE);
        };
        if size_keys {
            return self.refuse(&notes, REFUSAL_REGISTRY_KEY);
        }
        // The request gates of `_nv052461rm` and the service gates: a GPU
        // that is attached and running. GPU+69e4 == 4 reorders the PMU Load.
        if check.word_69e4 == 4
            || software.gpu_998
            || software.gpu_92b
            || (software.gpu_d78 && !software.gpu_c98)
            || !flags.byte_915
            || flags.byte_917
            || flags.byte_918
            || flags.byte_919
            || flags.byte_926
            || !inputs::attached(check.word_908)
        {
            return self.refuse(&notes, REFUSAL_GPU_STATE);
        }
        if software.gpu_1e18 == 0 {
            return self.refuse(&notes, REFUSAL_TIMEOUT);
        }
        // Bits of the Falcons this level starts must be clear: with a bit
        // set the original leaves that Falcon to another start.
        let Some(lsfm_198) = prepared.lsfm_198 else {
            return self.refuse(&notes, REFUSAL_LSFM);
        };
        notes.note(NOTE_LSFM_MASK, lsfm_198);
        if lsfm_198 & (1 << ls::ID_SEC2 | 1 << ls::ID_FECS | 1 << ls::ID_GPCCS) != 0 {
            return self.refuse(&notes, REFUSAL_LSFM);
        }
        let Some((boot, sec2_os)) = image_words(prepared) else {
            return self.refuse(&notes, REFUSAL_IMAGE_RECORD);
        };
        notes.note(NOTE_PMU_BOOT_VECTOR, boot.boot_vector);
        notes.note(NOTE_PMU_OS, boot.os_version);
        notes.note(NOTE_SEC2_OS, sec2_os);
        if ls::sec2_boot_descriptor(prepared.region_image(), composed).is_none() {
            return self.refuse(&notes, REFUSAL_SEC2_DESCRIPTOR);
        }
        let surface_bytes = u64::from(pmu_surface_size::GV100_SUPER_SURFACE_BYTES);
        let placed = prepared.placed;
        if placed.pmu_surface.bytes < surface_bytes
            || surface_bytes.div_ceil(PAGE) * PAGE + 16 * PAGE > prepared.plan.bar2_mapping_bytes()
        {
            return self.refuse(&notes, REFUSAL_SURFACE);
        }
        let storage = Storage::zeroed(core::mem::size_of::<Persist>())
            .filter(|storage| storage.aligned_for::<Persist>());
        if storage.is_none() {
            return self.refuse(&notes, REFUSAL_STORAGE);
        }
        self.storage = storage;
        self.fixed = Some(Fixed {
            default_us: prepared.software.default_us,
            gpu_cac: prepared.software.gpu_cac,
            flags,
            word_908: check.word_908,
            word_69e4: check.word_69e4,
            gpu_91d: prepared.extra.gpu_91d,
            gpu_4de4: prepared.software.gpu_4de4,
            software,
            acr: ls::Acr {
                byte_37b: prepared.acr.byte_37b,
                byte_391: prepared.acr.byte_391,
            },
            lsfm_198,
            gpu_6d41: prepared.gpu_6d41,
            boot,
            sec2_os,
            instance: placed.pmu_instance.address,
            surface: placed.pmu_surface.address,
            surface_bytes,
        });
        true
    }

    #[inline(never)]
    fn run(
        &mut self,
        io: &mut AcrIo<'_>,
        prepared: &Prepared<'_>,
        composed: &wpr_blob::Composed,
        used: &wpr_blob::Gv100Inputs,
        falcon: &mut acr_unload::PmuFalcon,
    ) {
        let notes = Notes(io.registers.pci_token());
        let (Some(fixed), Some(storage)) = (self.fixed.as_ref(), self.storage.as_ref()) else {
            return;
        };
        let persist = storage.pointer.cast::<Persist>();
        let Some(descriptor) = ls::sec2_boot_descriptor(prepared.region_image(), composed) else {
            return;
        };
        #[cfg(not(nv_rs_edu_guest))]
        let nvdec_wpr_addr = composed
            .clients
            .iter()
            .flatten()
            .find(|p| p.falcon_id == wpr_blob::FALCON_NVDEC)
            .map(|p| used.region_base + u64::from(p.placement.image_offset));
        #[cfg(nv_rs_edu_guest)]
        let _ = used;
        let mut steps = 0;
        let graphics;
        let unloaded;
        let runtime_hold;
        {
            let mut parts = Parts {
                notes: Notes(notes.0),
                persist,
                fixed,
                plan: prepared.plan,
                computed: self.computed,
                heap: &mut io.heap,
                dma: io.dma.as_mut(),
                words: io.words,
                record: &mut io.record,
                records: io.records,
            };
            let registers = &mut *io.registers;
            if init_locked(registers, &mut parts) {
                steps |= STEP_FILLS;
            }
            let mut start = Start {
                parts: &mut parts,
                descriptor,
                #[cfg(not(nv_rs_edu_guest))]
                firmware: self.firmware.as_ref().ok(),
                #[cfg(not(nv_rs_edu_guest))]
                nvdec_wpr_addr,
                steps,
                ran: false,
                runtime_result: Ok(()),
            };
            // Without the fills the PMU has no memory to start in: the
            // Graphics level still runs, as level 7 does.
            let mut level = gr_bringup::Level::new(self.lease, self.firmware, self.computed);
            level.while_loaded = Some(&mut start);
            graphics = gr_bringup::run(&mut level, registers, io.records);
            steps = start.steps;
            runtime_hold = start.runtime_result;
            self.falcons_started = start.ran;
            notes.note(
                NOTE_GRAPHICS,
                match graphics {
                    Ok(()) => 0,
                    Err(errno) => errno as u32,
                },
            );
            if graphics.is_ok() {
                steps |= STEP_GRAPHICS;
            }
            unloaded = pmu_unload_step(registers, &mut parts);
        }
        // What the class's Unload leaves of the PMU Falcon, for the
        // launcher of the ACR unload: bytes +3a7, +3aa and +3af clear.
        // SAFETY: init_locked initialized Persist and the register lock is held.
        let state = unsafe { (*persist.as_ptr()).kernel_state };
        if unloaded.ran || unloaded.fallback {
            *falcon = acr_unload::PmuFalcon::default();
        }
        if unloaded.reset {
            // `_nv052253rm` with the ACR level's services.
            let mut unload = core::mem::MaybeUninit::uninit();
            acr_bringup::unload_inputs(prepared, &mut unload);
            // Written completely by `unload_inputs`.
            let unload = unsafe { unload.assume_init_ref() };
            let result = acr_unload::pmu_reset_sequence(io, falcon, unload);
            notes.note(
                NOTE_RESET,
                match result {
                    Ok(reset) => reset.status.0,
                    Err(_) => 0x8000_0000,
                },
            );
        }
        if unloaded.ran
            && unloaded.detached
            && !unloaded.reset
            && state == pmu_irq_service::STATE_NONE
        {
            steps |= STEP_PMU_UNLOAD;
        }
        self.pending_cleanup = Some(PendingCleanup { unloaded, steps, runtime_hold });
    }

    #[inline(never)]
    fn after_unload(
        &mut self,
        io: &mut AcrIo<'_>,
        prepared: &Prepared<'_>,
        pmu_stopped: bool,
    ) -> bool {
        let (Some(pending), Some(fixed), Some(storage)) =
            (self.pending_cleanup.take(), self.fixed.as_ref(), self.storage.as_ref())
        else {
            return false;
        };
        let PendingCleanup { unloaded, mut steps, runtime_hold } = pending;
        let notes = Notes(io.registers.pci_token());
        let persist = storage.pointer.cast::<Persist>();
        let cleaned = {
            let mut parts = Parts {
                notes: Notes(notes.0),
                persist,
                fixed,
                plan: prepared.plan,
                computed: self.computed,
                heap: &mut io.heap,
                dma: io.dma.as_mut(),
                words: io.words,
                record: &mut io.record,
                records: io.records,
            };
            cleanup(&mut *io.registers, &mut parts, pmu_stopped, &unloaded)
        };
        if cleaned == CleanupOutcome::Complete {
            steps |= STEP_CLEANUP;
        }
        // SAFETY: Only run, after init_locked, constructs pending_cleanup.
        let service = unsafe { (*persist.as_ptr()).service };
        if service != 0 {
            notes.note(NOTE_SERVICE, service);
        }
        notes.note(NOTE_STEPS, steps);
        notes.registers(io.registers, &AFTER_UNLOAD, NOTE_AFTER_UNLOAD);
        let (result, retirement) = level_status(steps, runtime_hold);
        self.result = Some(result);
        self.runtime_retirement = retirement;
        notes.note(NOTE_STAGE, if result.is_ok() { STAGE_COMPLETED } else { STAGE_FAILED });
        cleaned == CleanupOutcome::Retained
    }
}

#[cfg(not(nv_rs_edu_guest))]
fn apply_gv100_ce_pce2lce_setup<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    topo: &nv_rs_core::gpu::nvlink_gv100::Gv100PceLceTopoEntry,
    runtime_result: &mut Result<(), RuntimeHoldError>,
    delay_us: D,
) -> bool {
    if nv_rs_core::gpu::nvlink_gv100::reset_and_configure_gv100_ce_pce2lce(regs, topo, delay_us)
        .is_err()
    {
        *runtime_result = Err(RuntimeHoldError::Startup(-5));
        false
    } else {
        true
    }
}

fn level_status(
    steps: u32,
    runtime_hold: Result<(), RuntimeHoldError>,
) -> (Result<(), i32>, Option<RuntimeRetirement>) {
    match runtime_hold {
        Err(RuntimeHoldError::Startup(error)) => (Err(error), None),
        Err(RuntimeHoldError::Retirement(retirement)) => (retirement.startup.and(Err(retirement.error)), Some(retirement)),
        Ok(()) if steps == STEPS_ALL => (Ok(()), None),
        Ok(()) => (Err(-5), None),
    }
}

#[cfg(test)]
mod retirement_tests {
    use super::{RuntimeHoldError, RuntimeRetirement, STEPS_ALL, level_status};
    use crate::adapter_start::bar1_diagnostic_status;

    #[test]
    fn runtime_retirement_failure_blocks_bar1_after_graphics_success() {
        assert!(matches!(level_status(STEPS_ALL, Ok(())), (Ok(()), None)));
        let error = -16;
        for (startup, expected) in [(Ok(()), Err(-16)), (Err(-19), Err(-19))] {
            let runtime_hold = Err(RuntimeHoldError::Retirement(RuntimeRetirement {
                startup,
                error,
                slot: 0,
                engine_retired: false,
            }));
            let (result, runtime_retirement) = level_status(STEPS_ALL, runtime_hold);

            assert_eq!(result, expected);
            let retirement = runtime_retirement.unwrap();
            assert_eq!(retirement.error, error);
            assert!(retirement.retains_hardware());
            assert_eq!(bar1_diagnostic_status(Ok(()), Err(retirement.error)), Err(error));
        }

        let retired = RuntimeRetirement {
            startup: Ok(()),
            error,
            slot: 0,
            engine_retired: true,
        };
        assert!(!retired.retains_hardware());
    }

    #[cfg(not(nv_rs_edu_guest))]
    #[test]
    fn ce_pce2lce_failure_records_runtime_startup_error() {
        use nv_rs_abi::NvStatus;
        use nv_rs_core::gpu::nvlink_gv100::GV100_PCE2LCE_TOPOLOGY_TABLE;
        use nv_rs_core::gpu::registers::RegisterIo;

        struct FailingRegs;
        impl RegisterIo for FailingRegs {
            fn read32(&mut self, _offset: u32) -> Result<u32, NvStatus> {
                Err(NvStatus::INVALID_ARGUMENT)
            }
            fn write32(&mut self, _offset: u32, _value: u32) -> Result<(), NvStatus> {
                Err(NvStatus::INVALID_ARGUMENT)
            }
        }

        let mut runtime_result = Ok(());
        assert!(matches!(level_status(STEPS_ALL, runtime_result), (Ok(()), None)));
        let mut regs = FailingRegs;
        let ce_ready = super::apply_gv100_ce_pce2lce_setup(
            &mut regs,
            &GV100_PCE2LCE_TOPOLOGY_TABLE[4],
            &mut runtime_result,
            |_| {},
        );
        assert!(!ce_ready);
        assert!(matches!(runtime_result, Err(RuntimeHoldError::Startup(-5))));
        assert!(matches!(level_status(STEPS_ALL, runtime_result), (Err(-5), None)));
    }
}

#[cfg(not(nv_rs_edu_guest))]
fn capture_pmu_vbios_if_stopped(io: &mut PmuIo<'_, '_>) {
    let pmu_stopped = io
        .registers
        .read32(acr_load::PMU_HALT_STATUS_REGISTER)
        .is_ok_and(|value| value == 0 || flcn::cpuctl_is_halted(value));
    if pmu_stopped {
        let captured = pmu_vbios_capture(io);
        // Stage 1: VBIOS capture failed (error code, see `pmu_vbios_capture`); 2 = not a
        // GV100, which is expected and not logged.
        if let Err(e) = captured.as_ref() {
            if *e != 2 {
                // SAFETY: the register lock keeps this PCI token valid.
                let gpu_id = unsafe { nv_rs_pci_gpu_id(io.registers.pci_token()) };
                // SAFETY: logging takes copied numeric arguments.
                unsafe { nv_rs_pmu_power_log(gpu_id, 1, *e, 0, 0) };
            }
        }
        *field!(io, pmu_vbios) = captured.ok();
        let authority = field!(io, pmu_vbios)
            .as_ref()
            .and_then(PmuVbios::tables)
            .and_then(|vb| gv100_pmu_tables::vbios_volt_authority(&vb));
        *field!(io, vbios_volt_bounds) = authority.map(|(bounds, _)| bounds);
        *field!(io, vbios_standard_pwm) = authority.is_some_and(|(_, standard)| standard);
    }
}

/// PMU InitLocked as far as it touches the device (`_nv051858rm`): the
/// subcontext count the instance block will carry, the zero fills of the
/// instance block and of the surface, and the two system-memory
/// allocations. Made after the ACR load (the original makes them before).
#[inline(never)]
fn init_locked(registers: &mut LockedGpuRegisters, parts: &mut Parts<'_>) -> bool {
    let (persist, fixed, plan) = (parts.persist, parts.fixed, parts.plan);
    // Nothing reads the state before this.
    unsafe { Persist::initialise(persist.as_ptr(), 0) };
    let mut io = PmuIo { registers, parts };
    // #136 / #484: capture the GV100 VBIOS now, while the PMU is confirmed stopped/halted
    // (reading the PROM while a PMU is running halts it on its next command, VFIO VM).
    // Used when `v100_pmu_power=1` or automatically as fallback when baseboard INA3221 is
    // absent; dropped immediately after `runtime_ina3221_init` when not needed.
    #[cfg(not(nv_rs_edu_guest))]
    capture_pmu_vbios_if_stopped(&mut io);
    // KernelFifo+170 (core `gr_fecs_start::subcontext_count`): the original
    // reads it once, before the FIFO load, and keeps the value.
    let subcontexts = match fecs::subcontext_count(&mut io, GV100_KFIFO_44D) {
        Ok(count) if count != 0 => count,
        _ => return false,
    };
    io.parts.notes.note(NOTE_SUBCONTEXTS, subcontexts);
    unsafe {
        (&raw mut (*persist.as_ptr()).space).write(pmu_bar2::Space::new(PAGE as u32, subcontexts))
    };
    let filled = field!(io, space).instance_block_zero(&mut io, plan, fixed.instance);
    io.parts.notes.note(
        NOTE_FILL_INSTANCE,
        status_code(filled.map(|()| NvStatus::OK)),
    );
    if filled.is_err() {
        return false;
    }
    let filled = field!(io, space).surface_zero(&mut io, plan, fixed.surface, fixed.surface_bytes);
    io.parts.notes.note(
        NOTE_FILL_SURFACE,
        status_code(filled.map(|()| NvStatus::OK)),
    );
    if filled.is_err() {
        return false;
    }
    let Some(dma) = io.parts.dma.as_deref_mut() else {
        return false;
    };
    let buffer = system_memory(dma, BUFFER_BYTES);
    let second = system_memory(dma, SECOND_BYTES);
    *field!(io, buffer) = buffer;
    *field!(io, second) = second;
    let (Some(buffer), Some(second)) = (buffer, second) else {
        return false;
    };
    io.parts
        .notes
        .note(NOTE_BUFFER_BUS, (buffer.1.address >> 12) as u32);
    io.parts
        .notes
        .note(NOTE_SECOND_BUS, (second.1.address >> 12) as u32);
    true
}

/// The part that runs inside the Graphics level, with Graphics loaded.
struct Start<'a, 'b> {
    parts: &'a mut Parts<'b>,
    descriptor: &'a [u8; ls::BOOT_DESCRIPTOR_BYTES],
    #[cfg(not(nv_rs_edu_guest))]
    firmware: Option<&'a LoadedPack>,
    #[cfg(not(nv_rs_edu_guest))]
    nvdec_wpr_addr: Option<u64>,
    steps: u32,
    /// A Falcon start was attempted.
    ran: bool,
    runtime_result: Result<(), RuntimeHoldError>,
}

#[cfg(not(nv_rs_edu_guest))]
const NVENC_UCODE_DESC: u32 = 0x114_acd0;
#[cfg(not(nv_rs_edu_guest))]
const NVENC_SEGMENTS_DESC: u32 = 0x114_ae08;

/// Staging address for GV100 NVENC ucode at the top of the internal allocator window
/// (`cursor = top - 48 MiB`, inside the 48 MiB top guard above `[vram_floor, cursor)`).
/// Uses `gv100_vram_window_live` so all runtime kernel callers share one window source.
#[cfg(not(nv_rs_edu_guest))]
fn nvenc_ucode_vram(vram_usable: u64) -> u64 {
    let (cursor, _, _) = crate::rmapi_engine::gv100_vram_window_live(vram_usable);
    cursor
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn pramin_copy_bytes(regs: &mut LockedGpuRegisters, vram_phys: u64, src: &[u8]) {
    let saved = RegisterIo::read32(regs, 0x1700).unwrap_or(0);
    let mut off = 0usize;
    let mut cur_win = u32::MAX;
    while off < src.len() {
        let addr = vram_phys + off as u64;
        let win = (addr >> 16) as u32;
        if win != cur_win {
            let _ = RegisterIo::write32(regs, 0x1700, win);
            cur_win = win;
        }
        let b0 = src[off];
        let b1 = if off + 1 < src.len() { src[off + 1] } else { 0 };
        let b2 = if off + 2 < src.len() { src[off + 2] } else { 0 };
        let b3 = if off + 3 < src.len() { src[off + 3] } else { 0 };
        let w = u32::from_le_bytes([b0, b1, b2, b3]);
        let _ = RegisterIo::write32(regs, 0x70_0000 + ((addr & 0xffff) as u32), w);
        off += 4;
    }
    let _ = RegisterIo::write32(regs, 0x1700, saved);
    let _ = RegisterIo::write32(regs, 0x7_0000, 1);
    let _ = RegisterIo::read32(regs, 0x7_0000);
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_nvdec_boot(io: &mut PmuIo<'_, '_>, nvdec_wpr_addr: u64) {
    // NVDEC is optional and has no required NOTE_STEPS bit.
    if io.budget_spent() {
        return;
    }
    let notes = Notes(io.registers.pci_token());
    let base = flcn::NVDEC_BASE; // 0x84000
                                 // Ensure NVDEC0 PMC enable bit (bit 15) is set and reset Falcon (slot_128) before LSFM.
    if let Ok(pmc) = RegisterIo::read32(io.registers, 0x200) {
        if pmc & (1 << 15) == 0 {
            let _ = RegisterIo::write32(io.registers, 0x200, pmc | (1 << 15));
            unsafe { nv_rs_os_busy_us(10) };
        }
    }
    if let Ok(rst) = RegisterIo::read32(io.registers, base + ls::ENGINE_RESET) {
        let _ = RegisterIo::write32(io.registers, base + ls::ENGINE_RESET, rst | 1);
        let _ = RegisterIo::write32(io.registers, base + ls::ENGINE_RESET, rst & !1);
    }
    for _ in 0..10_000 {
        if io.budget_spent() {
            return;
        }
        let v = RegisterIo::read32(io.registers, base + flcn::DMACTL).unwrap_or(u32::MAX);
        if v == u32::MAX {
            return;
        }
        if v & 0x6 == 0 {
            break;
        }
        unsafe { nv_rs_os_busy_us(1) };
    }
    // `_nv028391rm` -> `_nv043191rm`: PMU LSFM bootstrap request for FALCON_NVDEC (id = 4).
    if io.budget_spent() {
        return;
    }
    let lsfm_res = <PmuIo<'_, '_> as ls::Io>::lsfm_request(io, wpr_blob::FALCON_NVDEC, 0, 0);
    notes.note(0x5649_0001, status_code(lsfm_res));
    if lsfm_res != Ok(NvStatus::OK) {
        return;
    }
    // Once bootstrapped, finish the existing start sequence without a new abort point.
    // SAFETY: the busy delay takes only a bounded microsecond count.
    unsafe { nv_rs_os_busy_us(1) };
    let _ = RegisterIo::write32(io.registers, base + ls::IRQMSET, 0xffd2);
    let _ = RegisterIo::write32(io.registers, base + ls::IRQDEST, 0xfff2);
    // `_nv028401rm` (LS segment-table start): wait DMATRFCMD not-full (bit 0 == 0),
    // program DMATRFBASE/BASE1 with WPR image phys, DMATRFMOFFS=0, DMATRFFBOFFS=0, start CPU.
    for _ in 0..10_000 {
        let v = RegisterIo::read32(io.registers, base + 0x118).unwrap_or(u32::MAX);
        if v == u32::MAX {
            return;
        }
        if v & 1 == 0 {
            break;
        }
        unsafe { nv_rs_os_busy_us(1) };
    }
    let _ = RegisterIo::write32(io.registers, base + 0x110, (nvdec_wpr_addr >> 8) as u32);
    let _ = RegisterIo::write32(
        io.registers,
        base + 0x128,
        ((nvdec_wpr_addr >> 40) & 0x1ff) as u32,
    );
    let _ = RegisterIo::write32(io.registers, base + 0x114, 0);
    let _ = RegisterIo::write32(io.registers, base + 0x11c, 0);
    if let Err(err) = nv_rs_core::gpu::falcon_cpu::start(io.registers, base) {
        notes.note(0x5649_0002, 0x8000_0000 | err.0);
        return;
    }
    if let Ok(itfen) = RegisterIo::read32(io.registers, base + flcn::ITFEN) {
        let _ = RegisterIo::write32(io.registers, base + flcn::ITFEN, itfen | 3);
    }
    unsafe { nv_rs_os_busy_us(50) };
    let after = RegisterIo::read32(io.registers, base + flcn::CPUCTL).unwrap_or(0);
    notes.note(0x5649_0002, after);
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_nvenc_boot_one(
    regs: &mut LockedGpuRegisters,
    base: u32,
    ucode_vram: u64,
    os_code_off: u32,
    os_code_size: u32,
    os_data_off: u32,
) -> u32 {
    // Pulse ENGINE_RESET (base + 0x3c0) and wait for IMEM/DMEM scrub completion (DMACTL bits 2:1).
    if let Ok(rst) = RegisterIo::read32(regs, base + ls::ENGINE_RESET) {
        let _ = RegisterIo::write32(regs, base + ls::ENGINE_RESET, rst | 1);
        let _ = RegisterIo::write32(regs, base + ls::ENGINE_RESET, rst & !1);
    }
    for _ in 0..10_000 {
        let v = RegisterIo::read32(regs, base + flcn::DMACTL).unwrap_or(u32::MAX);
        if v == u32::MAX {
            return u32::MAX;
        }
        if v & 0x6 == 0 {
            break;
        }
        unsafe { nv_rs_os_busy_us(1) };
    }
    // `_nv028747rm` + `_nv046360rm`: NVENC FBIF base is `base + 0x800` (not `base + 0x600`).
    // Set FBIF_CTL (+0x824) |= 0x80 (ALLOW_PHYS_NO_CTX), DMACTL (+0x10c) = 0, and
    // FBIF_TRANSCFG(6) (+0x818) = LOCAL_FB (0) | PHYSICAL (4).
    if let Ok(ctl) = RegisterIo::read32(regs, base + 0x824) {
        let _ = RegisterIo::write32(regs, base + 0x824, ctl | 0x80);
    }
    let _ = RegisterIo::write32(regs, base + flcn::DMACTL, 0);
    if let Ok(tc) = RegisterIo::read32(regs, base + 0x818) {
        let _ = RegisterIo::write32(regs, base + 0x818, (tc & !3) | 4);
    }
    // `_nv028400rm`: wait DMATRFCMD not-full, set DMATRFBASE/BASE1.
    for _ in 0..10_000 {
        let v = RegisterIo::read32(regs, base + 0x118).unwrap_or(u32::MAX);
        if v == u32::MAX {
            return u32::MAX;
        }
        if v & 1 == 0 {
            break;
        }
        unsafe { nv_rs_os_busy_us(1) };
    }
    let _ = RegisterIo::write32(regs, base + 0x110, (ucode_vram >> 8) as u32);
    let _ = RegisterIo::write32(regs, base + 0x128, ((ucode_vram >> 40) & 0x1ff) as u32);
    // Transfer OS DMEM (256 bytes, ctx=6, DMEM -> 0x6600).
    let _ = RegisterIo::write32(regs, base + 0x114, 0);
    let _ = RegisterIo::write32(regs, base + 0x11c, os_data_off);
    let _ = RegisterIo::write32(regs, base + 0x118, 0x6600);
    for _ in 0..10_000 {
        let v = RegisterIo::read32(regs, base + 0x118).unwrap_or(u32::MAX);
        if v == u32::MAX {
            return u32::MAX;
        }
        if v & 2 != 0 {
            break;
        }
        unsafe { nv_rs_os_busy_us(1) };
    }
    // Transfer OS IMEM in 256-byte chunks (ctx=6, IMEM -> 0x6610).
    let aligned_code = (os_code_size + 0xff) & !0xff;
    let mut off = 0u32;
    while off < aligned_code {
        let _ = RegisterIo::write32(regs, base + 0x114, off);
        let _ = RegisterIo::write32(regs, base + 0x11c, os_code_off.wrapping_add(off));
        let _ = RegisterIo::write32(regs, base + 0x118, 0x6610);
        for _ in 0..10_000 {
            let v = RegisterIo::read32(regs, base + 0x118).unwrap_or(u32::MAX);
            if v == u32::MAX {
                return u32::MAX;
            }
            if v & 2 != 0 {
                break;
            }
            unsafe { nv_rs_os_busy_us(1) };
        }
        off += 0x100;
    }
    let _ = RegisterIo::write32(regs, base + ls::IRQMSET, 0xfff2);
    let _ = RegisterIo::write32(regs, base + ls::IRQDEST, 0xfff2);
    let _ = RegisterIo::write32(regs, base + 0x104, 0); // BOOTVEC = 0
    if let Err(err) = nv_rs_core::gpu::falcon_cpu::start(regs, base) {
        return 0x8000_0000 | err.0;
    }
    if let Ok(itfen) = RegisterIo::read32(regs, base + flcn::ITFEN) {
        let _ = RegisterIo::write32(regs, base + flcn::ITFEN, itfen | 3);
    }
    unsafe { nv_rs_os_busy_us(50) };
    RegisterIo::read32(regs, base + flcn::CPUCTL).unwrap_or(0)
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_nvlink_boot(regs: &mut LockedGpuRegisters, firmware: &LoadedPack) -> bool {
    use nv_rs_core::gpu::nvlink_gv100;
    if !unsafe { nv_rs_nvlink_enabled() } {
        return false;
    }
    if !nvlink_gv100::has_nvlink_ioctrl(regs) {
        return false;
    }
    let Ok(pack) = firmware.pack() else {
        return false;
    };
    let (Some(hdr_rec), Some(img_rec)) = (
        pack.descriptor(nvlink_gv100::MINION_HEADER_DESC),
        pack.descriptor(nvlink_gv100::MINION_UCODE_DESC),
    ) else {
        return false;
    };
    let Some(ws_store) =
        Storage::zeroed(core::mem::size_of::<Workspace>()).filter(|s| s.aligned_for::<Workspace>())
    else {
        return false;
    };
    let workspace = unsafe { &mut *ws_store.pointer.cast::<Workspace>().as_ptr() };
    let hdr_len = hdr_rec.header.decoded_size as usize;
    let img_len = img_rec.header.decoded_size as usize;
    let Some(hdr_store) = Storage::zeroed(hdr_len.max(64)) else {
        return false;
    };
    let hdr_buf = unsafe {
        core::slice::from_raw_parts_mut(hdr_store.pointer.cast::<u8>().as_ptr(), hdr_len)
    };
    if firmware_unpack::unpack(
        hdr_rec.header,
        hdr_rec.stored,
        hdr_buf,
        workspace,
        firmware_unpack::Limits {
            max_output: hdr_len,
            max_blocks: 4096,
            max_symbols: 1 << 24,
        },
    )
    .is_err()
        || hdr_len < 44
    {
        return false;
    }
    let Some(img_store) = Storage::zeroed(img_len.max(4096)) else {
        return false;
    };
    let img_buf = unsafe {
        core::slice::from_raw_parts_mut(img_store.pointer.cast::<u8>().as_ptr(), img_len)
    };
    if firmware_unpack::unpack(
        img_rec.header,
        img_rec.stored,
        img_buf,
        workspace,
        firmware_unpack::Limits {
            max_output: img_len,
            max_blocks: 4096,
            max_symbols: 1 << 24,
        },
    )
    .is_err()
    {
        return false;
    }
    let rep = nvlink_gv100::boot_minion_and_init_links(regs, hdr_buf, img_buf, |us| unsafe {
        nv_rs_os_busy_us(us);
    });
    let gpu_id = unsafe { nv_rs_pci_gpu_id(regs.pci_token()) };
    unsafe {
        nv_rs_nvlink_boot_log(
            gpu_id,
            rep.minion_booted,
            rep.minion_status,
            u32::from(rep.dlcmd_ok_mask),
            u32::from(rep.safe_mask),
            rep.diag_cmd0_pll,
            rep.diag_cmd0_phy,
        );
    }
    rep.minion_booted
}

#[cfg(not(nv_rs_edu_guest))]
const NVENC_FALCON_BASES: [u32; 3] = [0x1c_8000, 0x1c_c000, 0x1d_0000];

#[cfg(not(nv_rs_edu_guest))]
fn video_engine_present(records: &[EngineRecord], descriptor: u32) -> bool {
    records
        .iter()
        .any(|record| record.descriptor() == descriptor)
}

#[cfg(not(nv_rs_edu_guest))]
fn runtime_video_mask(records: &[EngineRecord], skip_nvdec: bool) -> u32 {
    use nv_rs_core::gpu::video_falcon::VideoEngine;
    const NVENC: u32 = nv_rs_core::rmapi::channel::ENGDESC_NVENC;
    [
        (flcn::NVDEC_ENGINE, VideoEngine::Nvdec0),
        (NVENC, VideoEngine::Nvenc0),
        (NVENC | 1, VideoEngine::Nvenc1),
        (NVENC | 2, VideoEngine::Nvenc2),
    ]
    .into_iter()
    .filter(|&(_, engine)| !skip_nvdec || engine != VideoEngine::Nvdec0)
    .filter(|(descriptor, _)| video_engine_present(records, *descriptor))
    .fold(VideoEngine::Sec2.bit(), |mask, (_, engine)| mask | engine.bit())
}

/// Order of `pmu_pmgr::VIDEO_IDLE`.
#[cfg(not(nv_rs_edu_guest))]
fn idle_counted_video_engines(records: &[EngineRecord]) -> [bool; 4] {
    const NVENC: u32 = nv_rs_core::rmapi::channel::ENGDESC_NVENC;
    [flcn::NVDEC_ENGINE, NVENC, NVENC | 1, NVENC | 2]
        .map(|descriptor| video_engine_present(records, descriptor))
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_nvenc_boot_all(
    regs: &mut LockedGpuRegisters,
    firmware: &LoadedPack,
    vram_usable: u64,
    records: &[EngineRecord],
) {
    let nvenc = nv_rs_core::rmapi::channel::ENGDESC_NVENC;
    let present = core::array::from_fn::<_, 3, _>(|index| {
        video_engine_present(records, nvenc | index as u32)
    });
    if !present.contains(&true) {
        return;
    }
    let notes = Notes(regs.pci_token());
    let Ok(pack) = firmware.pack() else {
        return;
    };
    let (Some(seg_rec), Some(img_rec)) = (
        pack.descriptor(NVENC_SEGMENTS_DESC),
        pack.descriptor(NVENC_UCODE_DESC),
    ) else {
        notes.note(0x5649_000f, 1);
        return;
    };
    let Some(ws_store) =
        Storage::zeroed(core::mem::size_of::<Workspace>()).filter(|s| s.aligned_for::<Workspace>())
    else {
        return;
    };
    let workspace = unsafe { &mut *ws_store.pointer.cast::<Workspace>().as_ptr() };
    let seg_len = seg_rec.header.decoded_size as usize;
    let img_len = img_rec.header.decoded_size as usize;
    let Some(seg_store) = Storage::zeroed(seg_len.max(64)) else {
        return;
    };
    let seg_buf = unsafe {
        core::slice::from_raw_parts_mut(seg_store.pointer.cast::<u8>().as_ptr(), seg_len)
    };
    if firmware_unpack::unpack(
        seg_rec.header,
        seg_rec.stored,
        seg_buf,
        workspace,
        firmware_unpack::Limits {
            max_output: seg_len,
            max_blocks: 4096,
            max_symbols: 1 << 24,
        },
    )
    .is_err()
        || seg_len < 16
    {
        notes.note(0x5649_000f, 2);
        return;
    }
    let word = |at: usize| {
        u32::from_le_bytes([
            seg_buf[at],
            seg_buf[at + 1],
            seg_buf[at + 2],
            seg_buf[at + 3],
        ])
    };
    let os_code_off = word(0);
    let os_code_size = word(4);
    let os_data_off = word(8);
    drop(seg_store);

    let Some(img_store) = Storage::zeroed(img_len.max(4096)) else {
        return;
    };
    let img_buf = unsafe {
        core::slice::from_raw_parts_mut(img_store.pointer.cast::<u8>().as_ptr(), img_len)
    };
    if firmware_unpack::unpack(
        img_rec.header,
        img_rec.stored,
        img_buf,
        workspace,
        firmware_unpack::Limits {
            max_output: img_len,
            max_blocks: 4096,
            max_symbols: 1 << 24,
        },
    )
    .is_err()
    {
        notes.note(0x5649_000f, 3);
        return;
    }
    let ucode_vram = nvenc_ucode_vram(vram_usable);
    pramin_copy_bytes(regs, ucode_vram, img_buf);
    drop(img_store);
    drop(ws_store);

    for (idx, (base, present)) in NVENC_FALCON_BASES.into_iter().zip(present).enumerate() {
        if !present {
            continue;
        }
        let cpuctl = runtime_nvenc_boot_one(
            regs,
            base,
            ucode_vram,
            os_code_off,
            os_code_size,
            os_data_off,
        );
        notes.note(0x5649_0010 + idx as u32, cpuctl);
    }
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_video_unload(regs: &mut LockedGpuRegisters, records: &[EngineRecord]) {
    let nvenc = nv_rs_core::rmapi::channel::ENGDESC_NVENC;
    let encoders = NVENC_FALCON_BASES
        .into_iter()
        .enumerate()
        .rev()
        .map(|(index, base)| (nvenc | index as u32, base));
    for (descriptor, base) in encoders.chain([(
        nv_rs_core::gpu::nvdec_hs_run::NVDEC_ENGINE,
        flcn::NVDEC_BASE,
    )]) {
        if !video_engine_present(records, descriptor) {
            continue;
        }
        let _ = RegisterIo::write32(regs, base + 0x14, 0xffff_ffff); // IRQMCLR
        if let Ok(itfen) = RegisterIo::read32(regs, base + flcn::ITFEN) {
            let _ = RegisterIo::write32(regs, base + flcn::ITFEN, itfen & !3);
        }
        if let Ok(rst) = RegisterIo::read32(regs, base + ls::ENGINE_RESET) {
            let _ = RegisterIo::write32(regs, base + ls::ENGINE_RESET, rst | 1);
            let _ = RegisterIo::write32(regs, base + ls::ENGINE_RESET, rst & !1);
        }
    }
}

#[cfg(not(nv_rs_edu_guest))]
struct RegsGoldenIo<'a>(&'a mut LockedGpuRegisters);

#[cfg(not(nv_rs_edu_guest))]
impl nv_rs_core::gpu::gr_golden::Io for RegsGoldenIo<'_> {
    fn read32(&mut self, offset: u32) -> u32 {
        RegisterIo::read32(self.0, offset).unwrap_or(0)
    }
    fn write32(&mut self, offset: u32, value: u32) {
        let _ = RegisterIo::write32(self.0, offset, value);
    }
    fn delay_us(&mut self, microseconds: u32) {
        unsafe { nv_rs_os_busy_us(microseconds) };
    }
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_gr_reset_and_reload(
    regs: &mut LockedGpuRegisters,
    parts: &mut Parts<'_>,
    loaded: &gr_bringup::Loaded<'_>,
    reload: &mut gr_bringup::GrReloadState<'_>,
) -> bool {
    if !reload.reset_and_reload(regs) {
        return false;
    }
    let mut reset_io = PmuIo {
        registers: regs,
        parts,
    };
    *field!(reset_io, fecs) = ls::LsFalcon::gv100_fecs();
    *field!(reset_io, gpccs) = ls::LsFalcon::gv100_gpccs();
    *field!(reset_io, sizes) = fecs::State::new(fecs::GV100_BUFFERS);
    *field!(reset_io, budget) = Some(level_guard::Budget::start(
        crate::clock::LinuxClock.monotonic_ns(),
        reset_io.parts.fixed.default_us,
    ));
    let fecs_ok = fecs_discover(&mut reset_io, loaded);
    *field!(reset_io, budget) = None;
    // Clear PFIFO TRIGGER_MMU_FAULT (0x2a30) before running FECS golden init.
    let _ = RegisterIo::write32(reset_io.registers, 0x2a30, 0);
    if fecs_ok {
        let mut golden_io = RegsGoldenIo(reset_io.registers);
        if let Some((scratch_inst, global_cbs)) = crate::rmapi_engine::golden_reset_params() {
            let out = nv_rs_core::gpu::gr_golden::create_golden_diag(
                &mut golden_io,
                scratch_inst,
                &loaded.golden,
                &global_cbs,
            );
            let pci = reset_io.registers.pci_token();
            Notes(pci).note(0x474f_0011, out.status.0);
            Notes(pci).note(0x474f_0012, out.step);
        }
    }
    let _ = RegisterIo::write32(reset_io.registers, 0x40_0100, 0xffff_ffff);
    if let Ok(ctl) = RegisterIo::read32(reset_io.registers, 0x40_0500) {
        let _ = RegisterIo::write32(reset_io.registers, 0x40_0500, ctl | 1);
    }
    fecs_ok
}

impl gr_bringup::WhileLoaded for Start<'_, '_> {
    #[inline(never)]
    fn run(
        &mut self,
        guard: &mut LockedGpuRegisters,
        loaded: &gr_bringup::Loaded<'_>,
        reload: &mut gr_bringup::GrReloadState<'_>,
    ) {
        #[cfg(nv_rs_edu_guest)]
        let _ = reload;
        if self.steps & STEP_FILLS == 0 {
            return;
        }
        let notes = Notes(guard.pci_token());
        let mut io = PmuIo {
            registers: guard,
            parts: self.parts,
        };
        // (Review note N2.) The starts are optional: together they get
        // `Budget::INTERVALS` default intervals of wall-clock time. Every
        // wait they start ends at that point at the latest, and a start
        // that would begin after it is not made. The teardown that follows
        // is not under the budget: each of its waits keeps its own interval.
        *field!(io, budget) = Some(level_guard::Budget::start(
            crate::clock::LinuxClock.monotonic_ns(),
            io.parts.fixed.default_us,
        ));
        // A SEC2 start that was begun counts as a started SEC2 for the
        // teardown, whatever it returned: the CPU may run although the
        // started byte (Falcon+582) was never stored.
        let mut sec2_attempted = false;
        if pmu_load(&mut io) {
            self.steps |= STEP_PMU_LOAD;
            if io.budget_left(STEP_INIT) && wait_init(&mut io) {
                self.steps |= STEP_INIT;
                self.ran = true;
                if io.budget_left(STEP_SEC2) {
                    sec2_attempted = true;
                    if sec2_start(&mut io, self.descriptor) {
                        self.steps |= STEP_SEC2;
                        if io.budget_left(STEP_FECS) && fecs_discover(&mut io, loaded) {
                            self.steps |= STEP_FECS;
                            #[cfg(not(nv_rs_edu_guest))]
                            if unsafe { nv_rs_runtime_engines() } {
                                run_runtime_engines(
                                    &mut io,
                                    self.nvdec_wpr_addr,
                                    self.firmware,
                                    loaded,
                                    reload,
                                    &mut self.runtime_result,
                                );
                            }
                        }
                    }
                }
                drain(&mut io);
            }
        }
        *field!(io, budget) = None;
        notes.registers(io.registers, &READBACK, NOTE_READBACK);
        // OBJSEC2 Unload precedes Graphics StateUnload in the original's
        // unload order (SEC2 is loaded after Graphics).
        if field!(io, sec2).started() || sec2_attempted {
            if sec2_unload(&mut io) {
                self.steps |= STEP_SEC2_UNLOAD;
            }
        } else {
            self.steps |= STEP_SEC2_UNLOAD;
        }
    }
}

// The EDU fixture excludes the entire GV100 runtime tick, including P8 polling.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn run_runtime_engines(
    io: &mut PmuIo<'_, '_>,
    nvdec_wpr_addr: Option<u64>,
    firmware: Option<&LoadedPack>,
    loaded: &gr_bringup::Loaded<'_>,
    reload: &mut gr_bringup::GrReloadState<'_>,
    runtime_result: &mut Result<(), crate::bar1_bringup::RuntimeHoldError>,
) {
                                static DBI_STATE: core::sync::atomic::AtomicU8 =
                                    core::sync::atomic::AtomicU8::new(DbiAttempt::UNUSED);
                                let pci = io.registers.pci_token();
                                // SAFETY: the locked register owner holds the live PCI token.
                                let dbi = if unsafe { nv_rs_v100_disable_dbi(pci) } {
                                    match DbiAttempt::claim(&DBI_STATE, || effective_v100_hbm_ndiv(pci).ndiv) {
                                        Ok(claim) => Some(claim),
                                        Err(stage) => {
                                            io.parts.notes.note(0x4442_49ff, stage);
                                            *runtime_result = Err(RuntimeHoldError::Startup(-5));
                                            return;
                                        }
                                    }
                                } else {
                                    None
                                };
                                // SEC2 already sent the region request. The only LPQ
                                // publication here is the optional NVDEC bootstrap.
                                if let Some(nvdec_wpr_addr) = nvdec_wpr_addr {
                                    *field!(io, nvdec_pending) = true;
                                    runtime_nvdec_boot(io, nvdec_wpr_addr);
                                }
                                // The later video pass can start an LS Falcon on its own.
                                // Suppress that retry only if time ran out before publication.
                                let skip_nvdec = core::mem::take(field!(io, nvdec_pending))
                                    && io.budget_spent();
                                // NVDEC was the last start sharing the level budget.
                                // Runtime waits use their own intervals even if NVDEC
                                // was absent, skipped, or returned early.
                                *field!(io, budget) = None;
                                let mut nvlink_ready = false;
                                if let Some(firmware) = firmware {
                                    runtime_nvenc_boot_all(
                                        io.registers,
                                        firmware,
                                        io.parts.computed.usable,
                                        io.parts.records,
                                    );
                                    nvlink_ready = runtime_nvlink_boot(io.registers, firmware);
                                }
                                let main_ctx_size = u64::from(field!(io, sizes).sizes[0]);
                                let plan = io.parts.plan;
                                let computed = io.parts.computed;
                                let default_us = io.parts.fixed.default_us;
                                let parts_ptr: *mut Parts<'_> = io.parts;
                                let mut on_gr_reset = |regs: &mut LockedGpuRegisters| {
                                    runtime_gr_reset_and_reload(
                                        regs,
                                        unsafe { &mut *parts_ptr },
                                        loaded,
                                        reload,
                                    )
                                };
                                // 1) Initialize GV100 hardware PMU idle counters (GR + FB/LTC).
                                pmu_pmgr::init_hw_idle_counters(io.registers);
                                pmu_pmgr::init_video_idle_counters(
                                    io.registers,
                                    idle_counted_video_engines(io.parts.records),
                                );

                                // If a probe-time fuse read failed transiently while a verified
                                // GV100 recovery record waited for this die, claim it now.
                                io.registers.try_claim_retained_gv100_recovery();

                                // 2) Probe live hardware board power via GV100 PMGR HW I2C INA3221
                                //    (scan active pull-up ports 0 & 2, 7-bit addrs 0x40..=0x43) and
                                //    upload VFE + PMGR BOARDOBJGRP tables (`runtime_pmu_power_bringup`)
                                //    BEFORE `RM_PMU_UNIT_VOLT` so PMU prerequisites load in stock order
                                //    (`VFE -> PMGR -> VOLT`, `#543`, `#353`).
                                let ina3221_loc = runtime_ina3221_init(io.registers);
                                #[cfg(nv_rs_edu_guest)]
                                let vbios_vf: Option<
                                    nv_rs_core::gpu::gv100_pmu_tables::Gv100VbiosVfProfile,
                                > = None;
                                #[cfg(not(nv_rs_edu_guest))]
                                let vbios_vf = publish_vbios_limits_and_vf(io);

                                // 3) RM_PMU_UNIT_VOLT (0x0e) Level-3 HS dynamic V/F scaling
                                //    (enabled by default via `v100_pmu_volt=1` using each card's
                                //    own VBIOS V/F profile, or explicit `v100_p0_volt_uv`). Run
                                //    VOLT startup BEFORE optional PMGR table upload/polling so a
                                //    PMGR timeout cannot poison VOLT's shared FBQ transport. If
                                //    PMU VOLT load or the mandatory pre-SET `VOLT_RAIL`
                                //    `GET_STATUS` gate fails, falls back safely to the boot-rail
                                //    GPC cap, with 555 MHz for a low or unknown rail (SD-200).
                                let boot_volt_cap = {
                                    let (pwm0, pwm1) = read_vid0_pwm_with_retry(io.registers);
                                    nv_rs_core::gpu::gv100_p0_boost::boot_volt_max_gpc_ndiv_for_pwm(
                                        pwm0, pwm1,
                                    )
                                };
                                // SAFETY: `nv_rs_v100_p0_volt_uv` takes no argument and only reads a
                                // load-time module parameter.
                                let override_uv =
                                    pmu_volt::override_volt_uv(unsafe { nv_rs_v100_p0_volt_uv() });
                                let auto_volt_enabled = unsafe { nv_rs_v100_pmu_volt() };
                                let (req_gpc, startup_volt_uv) = compute_startup_gpc_and_volt(
                                    io.registers.pci_token(),
                                    vbios_vf,
                                    override_uv,
                                    auto_volt_enabled,
                                    boot_volt_cap,
                                    *field!(io, vbios_volt_bounds),
                                );
                                // Snapshot hardware P0 baseline (clocks + boot `VID0_PWM_1` 0x43)
                                // BEFORE PMU VOLT modifies `VID0_PWM_1` so teardown restores the
                                // true boot rail and `restore_gv100_p0` matches it cleanly.
                                let retained_p0 = io.registers.retained_gv100_p0();
                                let mut p0_state = RuntimeP0State {
                                    baseline: retained_p0.or_else(|| {
                                        nv_rs_core::gpu::gv100_p0_boost::snapshot_gv100_p0_baseline(
                                            io.registers,
                                        )
                                    }),
                                    touched: retained_p0.is_some(),
                                    boost_dirty: retained_p0.is_some(),
                                    pending_pmu_volt: io.registers.retained_gv100_pmu_volt(),
                                    pmu_volt_loaded: false,
                                    start_volt_missed: false,
                                    start_volt_tries: 0,
                                    start_volt_pacing: pmu_volt::VoltAskPacing::new(),
                                    restore: None,
                                    clamp_notice:
                                        nv_rs_core::gpu::gv100_p0_boost::P0GpcClampNotice::new(),
                                    card: None,
                                    start_ndiv: req_gpc,
                                    no_curve_said: 0,
                                    gpc_limit: nv_rs_core::gpu::gv100_p0_boost::no_curve_gpc_limit(
                                        override_uv != 0,
                                        vbios_vf.map(|vf| vf.boost_gpc_mhz),
                                    ),
                                };
                                let (mut volt_raised, live_volt_uv) =
                                    runtime_startup_pmu_volt_and_pmgr(
                                        io,
                                        startup_volt_uv,
                                        ina3221_loc.is_some(),
                                        &mut p0_state,
                                        runtime_result,
                                    );
                                // Gate the initial boost above `boot_volt_cap` on the verified
                                // live voltage meeting `start_gpc`'s full V/F requirement, matching
                                // the slow retune path so a lower voltage override cannot admit
                                // an unsupported high NDIV at startup.
                                // 0 writes no clock: a failed fan start ends in the teardown.
                                let start_gpc = if runtime_result.is_ok() { req_gpc } else { 0 };
                                let start_gpc =
                                    startup_gpc_within_power_cap(io, ina3221_loc.is_some(), start_gpc);
                                let asked_gpc = start_gpc;
                                #[cfg(not(nv_rs_edu_guest))]
                                let start_gpc = cap_on_rail(
                                    io.registers,
                                    p0_state.card.as_ref(),
                                    start_gpc,
                                    p0_state.pmu_volt_loaded,
                                    live_volt_uv,
                                    p0_state.gpc_limit,
                                );
                                let startup_volt_supports_req =
                                    rail_supports_ndiv(volt_raised, live_volt_uv, start_gpc);
                                let mut p0_boost_khz = None;
                                let gpc_step = runtime_startup_p0_boost(
                                    io.registers,
                                    start_gpc,
                                    startup_volt_supports_req,
                                    boot_volt_cap,
                                    &mut p0_state,
                                    &mut p0_boost_khz,
                                );
                                let on_card = p0_state.clamp_notice.lowered_on_card(
                                    asked_gpc, start_gpc, &gpc_step,
                                );
                                if gpc_step.report_clamp || on_card {
                                    log_p0_gpc_clamp(
                                        io.registers.pci_token(),
                                        req_gpc,
                                        gpc_step.notice_ndiv(
                                            p0_state.restore.as_ref().map(|st| st.cur_gpc_ndiv),
                                        ),
                                    );
                                }
                                if let Some((gpc_from_khz, gpc_to_khz, xbar_to_khz)) = p0_boost_khz
                                {
                                    unsafe {
                                        nv_rs_p0_boost_log(gpc_from_khz, gpc_to_khz, xbar_to_khz);
                                    }
                                }
                                let xve_id = io.registers.read32(0x0008_8000).unwrap_or(0);
                                runtime_init_tick_aux(
                                    io,
                                    ina3221_loc,
                                    vbios_vf,
                                    xve_id,
                                    gpc_step.applied,
                                    live_volt_uv,
                                    runtime_result.is_ok(),
                                );
                                // SAFETY: `Persist.tick_aux` was initialized by
                                // `runtime_init_tick_aux` above and is accessed exclusively
                                // through `tick_aux` for the remainder of `run_runtime_engines`.
                                let tick_aux: &mut TickAux =
                                    unsafe { (*io.parts.persist.as_ptr()).tick_aux.assume_init_mut() };
                                // SAFETY: the locked registers hold a live PCI lease.
                                let gpu_id = unsafe { nv_rs_pci_gpu_id(io.registers.pci_token()) };
                                let hbm_unknown = crate::rmapi_node::hbm_clock_unknown(gpu_id);
                                let hbm_verified = tick_aux.hbm_session.is_clock_verified(hbm_unknown)
                                    && io.registers.retained_gv100_hbm().is_none();
                                let hbm_ecc =
                                    // SAFETY: startup has seeded the separate history for this hold.
                                    unsafe { (*io.parts.persist.as_ptr()).hbm_ecc.assume_init_mut() };
                                let dbi_selected = dbi.is_some();
                                let mut on_tick = |regs: &mut LockedGpuRegisters, tick_aux: &mut TickAux| {
                                    let tick_start_ns = crate::clock::LinuxClock.monotonic_ns();
                                    // Stock divergence SD-5183: poll raw GR/CE and FB busy counts
                                    // in P8 when channels or peer sessions can submit work.
                                    let idle_poll = tick_aux.idle_poll_deadline_ns != 0;
                                    let hw_active = idle_poll
                                        && !tick_aux.wake_pending
                                        && crate::rmapi_node::gpu_idle_poll_demand(gpu_id)
                                        && tick_aux.idle_wake_watch.activity(regs);
                                    let early =
                                        idle_poll && tick_start_ns < tick_aux.idle_poll_deadline_ns;
                                    if early && !hw_active {
                                        return;
                                    }
                                    #[cfg(not(nv_rs_edu_guest))]
                                    set_parts_budget(parts_ptr, p0_state.tick_budget());
                                    let this_gpu_id = unsafe { nv_rs_pci_gpu_id(regs.pci_token()) };
                                    #[cfg(not(nv_rs_edu_guest))]
                                    {
                                        let mut pio = PmuIo {
                                            registers: &mut *regs,
                                            // SAFETY: `parts_ptr` stays valid for the whole hold, and no other
                                            // borrow of the parts is live at the start of a tick.
                                            parts: unsafe { &mut *parts_ptr },
                                        };
                                        runtime_take_messages(&mut pio, this_gpu_id);
                                        clear_pmu_volt_if_transport_failed(
                                            parts_ptr,
                                            &mut p0_state.pmu_volt_loaded,
                                            tick_aux,
                                        );
                                    }
                                    let (gpc_lock, cur_lock_epoch) =
                                        crate::rmapi_node::gpu_locked_gpc_clocks(this_gpu_id);
                                    let lock_changed =
                                        cur_lock_epoch != tick_aux.last_clock_lock_epoch;
                                    if lock_changed {
                                        tick_aux.last_clock_lock_epoch = cur_lock_epoch;
                                    }
                                    let is_1hz_tick = !early && tick_aux.tick_pace.start();
                                    let mut work_us = tick_aux.busy_watch.work_us_since_last(regs);
                                    let target_pl_mw =
                                        crate::rmapi_node::gpu_power_limit_mw(this_gpu_id);
                                    let reported_pl_mw =
                                        crate::rmapi_node::gpu_reported_power_cap_mw(
                                            this_gpu_id,
                                            [0x140, 0, 0],
                                            xve_id,
                                        );
                                    let effective_pl_mw = if target_pl_mw != 0 {
                                        target_pl_mw
                                    } else {
                                        reported_pl_mw
                                    };
                                    let wake_now = hw_active || tick_aux.wake_pending;
                                    if is_1hz_tick || lock_changed || wake_now {
                                    // Live sysfs & voltage-cap P0 retuning: only run while the
                                    // idle governor is Active so a LowPower idle GPU (555 MHz /
                                    // NDIV 74) is never woken or ramped by a derated PWM cap or
                                    // deferred sysfs/nvidia-smi request; any changed request is
                                    // picked up on the first Active tick after activity resumes.
                                    let new_gpc = if tick_aux.idle_gov.mode()
                                        == pmu_pmgr::IdlePstateMode::Active
                                    {
                                        let (vbios_vmin, vbios_vmax) = runtime_vbios_volt_bounds(parts_ptr);
                                        // An explicit `CAP_SYS_ADMIN` RMAPI clock-lock floor above
                                        // `AUTO_OPEN_LOOP_MAX_GPC_NDIV` (e.g. `nvidia-smi -lgc
                                        // 1425,1425` or `1530,1530`) acts as an explicit root
                                        // opt-in (matching `v100_p0_gpc_ndiv=190`/`204`), while
                                        // ranges with floor <= `AUTO_OPEN_LOOP_MAX_GPC_NDIV` (e.g.
                                        // `1290,1530`) preserve the automatic open-loop ceiling.
                                        // All targets remain bounded below by live V/F rail
                                        // voltage, thermal tier, and `-pl`.
                                        let asked_new_req_gpc = gpc_lock.live_request(
                                            effective_v100_p0_gpc_ndiv(regs.pci_token(), vbios_vf),
                                            p0_state.restore.is_some(),
                                        );
                                        // Stock divergence SD-5479: without the curve of the die, not above the
                                        // VBIOS boost clock of the card.
                                        let raw_new_req_gpc = asked_new_req_gpc.min(p0_state.gpc_limit);
                                        #[cfg(not(nv_rs_edu_guest))]
                                        if p0_state.card.is_none()
                                            && override_uv == 0
                                            && asked_new_req_gpc > nv_rs_core::gpu::gv100_p0_boost::AUTO_OPEN_LOOP_MAX_GPC_NDIV
                                            && p0_state.no_curve_said != asked_new_req_gpc
                                        {
                                            p0_state.no_curve_said = asked_new_req_gpc;
                                            // SAFETY: the logger consumes only scalar values.
                                            unsafe {
                                                nv_rs_pmu_power_log(
                                                    this_gpu_id,
                                                    28,
                                                    u32::from(asked_new_req_gpc),
                                                    u32::from(raw_new_req_gpc),
                                                    vbios_vf.map_or(0, |vf| vf.boost_gpc_mhz),
                                                )
                                            };
                                        }
                                        #[cfg(not(nv_rs_edu_guest))]
                                        if is_1hz_tick
                                            && !volt_raised
                                            && p0_state.pmu_volt_loaded
                                        {
                                            let ndiv = cap_ndiv_for_pmu_volt_ceiling(
                                                raw_new_req_gpc,
                                                override_uv,
                                                vbios_vmax,
                                                boot_volt_cap,
                                                p0_state.card.as_ref(),
                                            );
                                            if ndiv > boot_volt_cap
                                                && retry_startup_volt(
                                                    regs,
                                                    parts_ptr,
                                                    (u64::from(vbios_vmin) << 32)
                                                        | u64::from(vbios_vmax),
                                                    (u64::from(override_uv) << 32)
                                                        | u64::from(ndiv),
                                                    &mut p0_state,
                                                    &mut tick_aux.live_volt_uv,
                                                )
                                            {
                                                volt_raised = true;
                                                tick_aux
                                                    .power_cap_gov
                                                    .follow_late_raise(boot_volt_cap);
                                            }
                                        }
                                        #[cfg(not(nv_rs_edu_guest))]
                                        if transport_has_failed(parts_ptr) {
                                            active_pwm_allows_retune(
                                                regs, boot_volt_cap, 0, true, raw_new_req_gpc,
                                                &mut tick_aux.wake_fallback_cap,
                                            );
                                        } else if is_1hz_tick
                                            && tick_aux.wake_fallback_cap != u16::MAX
                                            && volt_raised
                                            && p0_state.pmu_volt_loaded
                                        {
                                            // A wake ran on the PWM cap because the PMU did
                                            // not answer. Lift the cap once it confirms the
                                            // voltage again; the retune below then restores
                                            // the requested clock. `VoltAskPacing` spaces
                                            // the requests out while it stays silent.
                                            let full_ndiv = cap_ndiv_for_pmu_volt_ceiling(
                                                raw_new_req_gpc,
                                                override_uv,
                                                vbios_vmax,
                                                boot_volt_cap,
                                                p0_state.card.as_ref(),
                                            )
                                            .min(active_safety_ndiv_cap(
                                                tick_aux.power_cap_gov.ceiling(effective_pl_mw),
                                                p0_state.restore.as_ref(),
                                            ));
                                            if runtime_pmu_volt_ensure_for_ndiv(
                                                regs,
                                                parts_ptr,
                                                (u64::from(vbios_vmin) << 32)
                                                    | u64::from(vbios_vmax),
                                                (u64::from(override_uv) << 32)
                                                    | u64::from(full_ndiv),
                                                &mut p0_state.pending_pmu_volt,
                                                &mut tick_aux.live_volt_uv,
                                                p0_state.card.as_ref(),
                                            ) {
                                                tick_aux.wake_fallback_cap = u16::MAX;
                                                // Also raise the fabric clocks again when the
                                                // GPC clock is already the requested one.
                                                p0_state.boost_dirty = true;
                                            }
                                        }
                                        let new_req_gpc = if volt_raised && p0_state.pmu_volt_loaded {
                                            cap_ndiv_for_pmu_volt_ceiling(
                                                raw_new_req_gpc,
                                                override_uv,
                                                vbios_vmax,
                                                boot_volt_cap,
                                                p0_state.card.as_ref(),
                                            )
                                            .min(tick_aux.wake_fallback_cap)
                                        } else {
                                            raw_new_req_gpc.min(tick_aux.wake_fallback_cap)
                                        };
                                        let pl_capping = effective_pl_mw != 0
                                            && tick_aux.applied_gpc_ndiv < tick_aux.last_target_gpc;
                                        if pl_capping
                                            && new_req_gpc == tick_aux.last_req_gpc
                                            && !p0_state.boost_dirty
                                        {
                                            tick_aux.last_target_gpc
                                        } else {
                                        tick_aux.last_req_gpc = new_req_gpc;
                                        let boost_active = p0_state.restore.is_some();
                                        let tick_volt_cap = {
                                            let (pwm0, pwm1) = read_vid0_pwm_pair(regs);
                                            nv_rs_core::gpu::gv100_p0_boost::boot_volt_max_gpc_ndiv_for_pwm(
                                                pwm0, pwm1,
                                            )
                                            .min(boot_volt_cap)
                                        };
                                        let mut retune_khz = None;
                                        let mut retune_saved = None;
                                        let mut retune_failed = false;
                                        // Never write above the active board-power governor cap or
                                        // saved software thermal tier ceiling on a direct retune
                                        // (e.g. a lock-floor raise while `-pl` / TDP capping or
                                        // Warm/Hot thermal throttling is active): keep `new_req_gpc`
                                        // separately so the governor/thermal loops recover once
                                        // power and thermal headroom allow.
                                        let immediate_cap = active_safety_ndiv_cap(
                                            tick_aux.power_cap_gov.ceiling(effective_pl_mw),
                                            p0_state.restore.as_ref(),
                                        );
                                        let (immediate_req_gpc, safety_capped_target) =
                                            nv_rs_core::gpu::gv100_p0_boost::request_under_safety_cap(
                                                new_req_gpc,
                                                volt_raised,
                                                tick_volt_cap,
                                                immediate_cap,
                                            );
                                        // Gate clocks above the boot-voltage clamp on the rail
                                        // actually applied now, not solely the startup flag, so
                                        // a sysfs write after a power-cap voltage downstep cannot
                                        // apply a clock above what the live rail supports.
                                        let live_volt_supports_req = rail_supports_ndiv(
                                            volt_raised,
                                            tick_aux.live_volt_uv,
                                            immediate_req_gpc,
                                        );
                                        let gpc_step = p0_state.clamp_notice.retune_with_cap_dirty(
                                            immediate_req_gpc,
                                            live_volt_supports_req,
                                            tick_volt_cap,
                                            tick_aux.applied_gpc_ndiv,
                                            boost_active,
                                            p0_state.boost_dirty,
                                            |ndiv| {
                                                if !regs.reserve_gv100_recovery_slot() {
                                                    return None;
                                                }
                                                if p0_state.baseline.is_none() {
                                                    p0_state.baseline = regs.retained_gv100_p0().or_else(|| {
                                                        nv_rs_core::gpu::gv100_p0_boost::snapshot_gv100_p0_baseline(
                                                            regs,
                                                        )
                                                    });
                                                }
                                                if p0_state.baseline.is_none() {
                                                    retune_failed = true;
                                                    if !p0_state.touched && p0_state.pending_pmu_volt.is_none() {
                                                        regs.release_clean_gv100_recovery_slot();
                                                    }
                                                    return None;
                                                }
                                                // Apply the live V/F voltage prerequisite before
                                                // any clock increase on PMU-managed hardware.
                                                #[cfg(not(nv_rs_edu_guest))]
                                                if volt_raised
                                                    && p0_state.pmu_volt_loaded
                                                    && ndiv > tick_aux.applied_gpc_ndiv
                                                {
                                                    let ok = runtime_pmu_volt_ensure_for_ndiv(
                                                        regs,
                                                        parts_ptr,
                                                        (u64::from(vbios_vmin) << 32)
                                                            | u64::from(vbios_vmax),
                                                        (u64::from(override_uv) << 32)
                                                            | u64::from(ndiv),
                                                        &mut p0_state.pending_pmu_volt,
                                                        &mut tick_aux.live_volt_uv,
                                                        p0_state.card.as_ref(),
                                                    );
                                                    let pmu_failed = transport_has_failed(parts_ptr);
                                                    let margin_uv = nv_rs_core::gpu::gv100_p0_boost::unconfirmed_rail_margin_uv(
                                                        ok, pmu_failed,
                                                    );
                                                    if let Some(margin_uv) = margin_uv
                                                        && !active_pwm_allows_retune(
                                                            regs, boot_volt_cap, margin_uv, pmu_failed, ndiv,
                                                            &mut tick_aux.wake_fallback_cap,
                                                        )
                                                    {
                                                        retune_failed = true;
                                                        return None;
                                                    }
                                                }
                                                // SD-5031: not above what the rail, as it is now, carries.
                                                #[cfg(not(nv_rs_edu_guest))]
                                                let ndiv = cap_on_rail(
                                                    regs,
                                                    p0_state.card.as_ref(),
                                                    ndiv,
                                                    p0_state.pmu_volt_loaded,
                                                    tick_aux.live_volt_uv,
                                                    p0_state.gpc_limit,
                                                );
                                                let was_p0_touched = p0_state.touched;
                                                p0_state.touched = true;
                                                match runtime_boost_with_pwm_cap(regs, ndiv, tick_aux.wake_fallback_cap, p0_state.card.as_ref()) {
                                                    nv_rs_core::gpu::gv100_p0_boost::P0BoostStatus::Boosted {
                                                        saved,
                                                        gpc_from_khz,
                                                        gpc_to_khz,
                                                        xbar_to_khz,
                                                    } => {
                                                        let eff = saved.cur_gpc_ndiv;
                                                        retune_saved = Some(saved);
                                                        if !saved.gpc_request_confirmed(regs) {
                                                            retune_failed = true;
                                                            return None;
                                                        }
                                                        retune_khz = Some((
                                                            gpc_from_khz,
                                                            gpc_to_khz,
                                                            xbar_to_khz,
                                                        ));
                                                        Some(eff)
                                                    }
                                                    nv_rs_core::gpu::gv100_p0_boost::P0BoostStatus::Disabled
                                                    | nv_rs_core::gpu::gv100_p0_boost::P0BoostStatus::NotGv100(_)
                                                    | nv_rs_core::gpu::gv100_p0_boost::P0BoostStatus::InvalidTarget(_) => {
                                                        retune_failed = true;
                                                        if !was_p0_touched
                                                            && p0_state.pending_pmu_volt.is_none()
                                                        {
                                                            p0_state.touched = false;
                                                            regs.release_clean_gv100_recovery_slot();
                                                        }
                                                        None
                                                    }
                                                    nv_rs_core::gpu::gv100_p0_boost::P0BoostStatus::NafllNotReady(_) => {
                                                        retune_failed = true;
                                                        None
                                                    }
                                                }
                                            },
                                        );
                                        if gpc_step.retuned {
                                            tick_aux.applied_gpc_ndiv = gpc_step.applied;
                                            p0_state.boost_dirty = false;
                                            // A lower clock takes the rail down with it, after the clock as in stock
                                            // (step 0xd of `_nv050280rm`). The power-limit block of this tick does
                                            // it once the clock reads back, and tries again after a failure.
                                            if volt_raised && p0_state.pmu_volt_loaded {
                                                let rail_uv = runtime_rail_uv_for_ndiv(
                                                    (vbios_vmin, vbios_vmax),
                                                    override_uv,
                                                    p0_state.pending_pmu_volt.as_ref(),
                                                    gpc_step.applied,
                                                    p0_state.card.as_ref(),
                                                );
                                                tick_aux.pending_volt_drop_uv =
                                                    waiting_volt_drop(rail_uv, tick_aux.live_volt_uv);
                                            }
                                            if let Some(ref mut st) = p0_state.restore {
                                                st.max_gpc_ndiv = gpc_step.applied;
                                                st.cur_gpc_ndiv = gpc_step.applied;
                                                if let Some(saved) = retune_saved {
                                                    st.cur_vid_duty = saved.cur_vid_duty;
                                                }
                                            } else if let Some(saved) = retune_saved {
                                                p0_state.restore = Some(RuntimeP0State::restore_with_baseline(
                                                    saved, p0_state.baseline,
                                                ));
                                            }
                                        } else if retune_failed {
                                            p0_state.boost_failed(regs, retune_saved);
                                        }
                                        // Only after the write succeeded, or when the active
                                        // boost already sits at the cap: never before (#367).
                                        // A skipped write names the live clock, which a hot
                                        // thermal tick may have lowered below the cap.
                                        let on_card = p0_state.clamp_notice.lowered_on_card(
                                            raw_new_req_gpc,
                                            CardRail::cap(
                                                p0_state.card.as_ref(),
                                                raw_new_req_gpc,
                                                volt_ceiling_uv(override_uv, vbios_vmax),
                                            ),
                                            &gpc_step,
                                        );
                                        if gpc_step.report_clamp || on_card {
                                            log_p0_gpc_clamp(
                                                regs.pci_token(),
                                                if on_card { raw_new_req_gpc } else { immediate_req_gpc },
                                                gpc_step.notice_ndiv(
                                                    p0_state.restore.as_ref().map(|st| st.cur_gpc_ndiv),
                                                ),
                                            );
                                        }
                                        if let Some((gpc_from_khz, gpc_to_khz, xbar_to_khz)) =
                                            retune_khz
                                        {
                                            unsafe {
                                                nv_rs_p0_boost_log(
                                                    gpc_from_khz,
                                                    gpc_to_khz,
                                                    xbar_to_khz,
                                                );
                                            }
                                        }
                                        // Keep the board-power / thermal-tier / live-voltage
                                        // safety clamp on the immediate retune above, but
                                        // preserve the configured target so the governor and
                                        // thermal loops can ramp up once headroom allows.
                                        if let Some(target) = safety_capped_target {
                                            target
                                        } else if volt_raised
                                            && p0_state.pmu_volt_loaded
                                            && !live_volt_supports_req
                                        {
                                            new_req_gpc
                                        } else if gpc_step.retuned {
                                            gpc_step.applied
                                        } else {
                                            gpc_step.target
                                        }
                                        }
                                    } else {
                                        tick_aux.last_target_gpc
                                    };
                                    tick_aux.last_target_gpc = new_gpc;
                                    // Peek hardware idle counters WITHOUT resetting them yet so
                                    // the HBM pre-write check observes every busy cycle from the
                                    // previous 1 Hz boundary straight through the PLL write with
                                    // no read-to-reset blind window; reset right after the HBM step.
                                    let (hw_idle_sample, hw_util) = if is_1hz_tick {
                                        let sample = pmu_pmgr::peek_hw_idle_counters(regs);
                                        let u = sample.map(|s| pmu_pmgr::HwUtil {
                                            gpu_pct: s.gpu_pct,
                                            mem_pct: s.mem_pct,
                                            video: pmu_pmgr::peek_video_idle_counters(regs),
                                        });
                                        tick_aux.last_hw_util = u;
                                        (sample, u)
                                    } else {
                                        (None, tick_aux.last_hw_util)
                                    };
                                    let cur_activity_epoch =
                                        crate::rmapi_node::gpu_activity_epoch(this_gpu_id);
                                    let activity_seen =
                                        cur_activity_epoch != tick_aux.last_activity_epoch;
                                    tick_aux.last_activity_epoch = cur_activity_epoch;
                                    if is_1hz_tick {
                                    let hbm_activity_seen =
                                        cur_activity_epoch != tick_aux.last_hbm_activity_epoch;
                                    tick_aux.last_hbm_activity_epoch = cur_activity_epoch;
                                    report_hbm_ecc_backoff(
                                        regs,
                                        hbm_ecc,
                                        this_gpu_id,
                                        tick_aux.hbm_session.backoff.active_ndiv,
                                    );
                                    // Adaptive HBM2 auto-backoff on genuine memory-subsystem instability
                                    // (FBPA DRAM ECC SBE/DBE, ECC poison Xid, CE scrub timeout) plus
                                    // bidirectional live sysfs tuning — including explicit re-application
                                    // of the same NDIV value after a backoff (#260).
                                    //
                                    // Never write `HBMPLL_COEFF_MC` (`0x98BC98`) while GR or FB/HBM
                                    // is active: queue changes and apply them on the first strictly
                                    // quiescent 1 Hz tick, re-checking activity epoch, `PGRAPH_STATUS`,
                                    // and raw PMU busy counters right before the coefficient write.
                                    let cur_epoch =
                                        crate::rmapi_node::hbm_instability_epoch(this_gpu_id);
                                    let pci_token = regs.pci_token();
                                    let cur_hbm_snap = effective_v100_hbm_ndiv(pci_token);
                                    let user_wrote_hbm = tick_aux.hbm_write_tracker.observe(cur_hbm_snap);
                                    // Observe the raw generation even when the request is refused.
                                    // Never queue a live NDIV change on the selected BDF.
                                    if dbi_selected {
                                        if user_wrote_hbm && cur_hbm_snap.ndiv != 0 {
                                            // SAFETY: regs holds the live PCI token for this tick.
                                            unsafe {
                                                nv_rs_bringup_note(pci_token, 0x4442_4902, u32::from(cur_hbm_snap.ndiv));
                                            }
                                        }
                                    } else if user_wrote_hbm {
                                        let _ = tick_aux
                                            .hbm_deferred
                                            .record_user_write(cur_hbm_snap.ndiv, &mut tick_aux.hbm_session);
                                    } else {
                                        tick_aux
                                            .hbm_deferred
                                            .record_user_request(cur_hbm_snap.ndiv, &mut tick_aux.hbm_session);
                                    }
                                    if cur_epoch != tick_aux.seen_instability_epoch {
                                        tick_aux.seen_instability_epoch = cur_epoch;
                                        let reasons =
                                            crate::rmapi_node::take_hbm_instability_reasons(
                                                this_gpu_id,
                                            );
                                        tick_aux
                                            .hbm_deferred
                                            .record_instability(&mut tick_aux.hbm_session, reasons);
                                    }
                                    let hbm_quiescent =
                                        nv_rs_core::gpu::hbm_clock::is_gv100_engines_idle(
                                            regs,
                                            hw_idle_sample,
                                            hbm_activity_seen,
                                        );
                                    if !hbm_quiescent {
                                        tick_aux.hbm_deferred.observe_busy_tick();
                                    }
                                    let active_quiesce = !hbm_quiescent
                                        && tick_aux
                                            .hbm_deferred
                                            .needs_active_quiesce(&tick_aux.hbm_session);
                                    let inherited_clock_unknown =
                                        crate::rmapi_node::hbm_clock_unknown(this_gpu_id);
                                    if inherited_clock_unknown
                                        && !tick_aux.hbm_session.is_clock_verified(true)
                                    {
                                        let _ = tick_aux.hbm_session.resurvey_inherited_unknown(regs);
                                    }
                                    let clock_verified =
                                        tick_aux.hbm_session.is_clock_verified(inherited_clock_unknown);
                                    crate::rmapi_node::set_hbm_clock_unknown(
                                        this_gpu_id,
                                        !clock_verified,
                                    );
                                    // Retry any previously unconfirmed PFIFO scheduler restore
                                    // or unknown-clock guard (including one inherited from a
                                    // prior runtime teardown) under `nv_rs_rmapi_node_trylock`
                                    // once the HBM clock is verified.
                                    if crate::rmapi_node::hbm_sched_held_mask(this_gpu_id) != 0
                                        && clock_verified
                                        && unsafe { nv_rs_rmapi_node_trylock() } != 0
                                    {
                                        restore_hbm_pfifo_sched(regs, pci_token, this_gpu_id, 1);
                                        unsafe { nv_rs_rmapi_node_unlock() };
                                    }
                                    // Hold RMAPI admission (`nv_rs_rmapi_node_trylock`) and pause
                                    // all runlists of the card in `NV_PFIFO_SCHED_DISABLE` (`0x2630`)
                                    // across the survey + PLL write + lock + readback window so
                                    // neither RMAPI work nor direct userspace doorbells can start
                                    // VRAM traffic while `HBMPLL_COEFF_MC` is being reprogrammed.
                                    // If a step leaves the PLL in `ClockUnknown`, keep both
                                    // HBM-added bits (`sched_pause_mask`) and the full runlist
                                    // guard (`sched_guard_mask`) recorded in retained per-GPU
                                    // state until a subsequent quiesced rollback verifies the clock.
                                    let can_start_hw_step =
                                        crate::rmapi_node::hbm_sched_held_mask(this_gpu_id) == 0
                                            || tick_aux.hbm_session.state
                                                == nv_rs_core::gpu::hbm_clock::HbmSessionState::ClockUnknown;
                                    let mut quiesce_abort: Option<(
                                        nv_rs_core::gpu::hbm_clock::HbmQuiesceAbortReason,
                                        u32,
                                    )> = None;
                                    let deferred_out = if tick_aux
                                        .hbm_deferred
                                        .has_pending_hw_step(&tick_aux.hbm_session)
                                    {
                                        if !can_start_hw_step {
                                            if active_quiesce {
                                                quiesce_abort = Some((
                                                    nv_rs_core::gpu::hbm_clock::HbmQuiesceAbortReason::SchedHeld,
                                                    crate::rmapi_node::hbm_sched_held_mask(this_gpu_id),
                                                ));
                                            }
                                            None
                                        } else if !(hbm_quiescent || active_quiesce) {
                                            None
                                        } else if !crate::rmapi_node::reserve_hbm_instability_slot(
                                            this_gpu_id,
                                        ) {
                                            if active_quiesce {
                                                quiesce_abort = Some((
                                                    nv_rs_core::gpu::hbm_clock::HbmQuiesceAbortReason::InstabilitySlotBusy,
                                                    0,
                                                ));
                                            }
                                            None
                                        } else if {
                                            // SAFETY: `nv_rs_rmapi_node_trylock` is a non-blocking C mutex_trylock helper paired with `nv_rs_rmapi_node_unlock` on the else branch.
                                            let locked = unsafe { nv_rs_rmapi_node_trylock() };
                                            locked == 0
                                        } {
                                            if active_quiesce {
                                                quiesce_abort = Some((
                                                    nv_rs_core::gpu::hbm_clock::HbmQuiesceAbortReason::RmapiLockBusy,
                                                    0,
                                                ));
                                            }
                                            None
                                        } else {
                                            let existing_owned =
                                                crate::rmapi_node::hbm_sched_pause_mask(
                                                    this_gpu_id,
                                                );
                                            let pause =
                                                nv_rs_core::gpu::hbm_clock::pause_gv100_runlists(
                                                    regs,
                                                );
                                            if let (Some(runlists), Some(added_bits)) =
                                                (pause.runlists, pause.added)
                                            {
                                                if added_bits != 0 {
                                                    crate::rmapi_node::set_hbm_sched_pause_mask(
                                                        this_gpu_id,
                                                        existing_owned | added_bits,
                                                    );
                                                }
                                                crate::rmapi_node::set_hbm_sched_guard_mask(
                                                    this_gpu_id,
                                                    runlists,
                                                );
                                            }
                                            let paused = pause.paused;
                                            let mut last_pgraph_status = 0u32;
                                            let mut pgraph_read_failed = false;
                                            let drained = if paused && active_quiesce {
                                                // Under sustained load (#1538), wait with PFIFO
                                                // runlists paused for in-flight GR work to drain
                                                // (up to 250 ms on urgent DBE, 50 ms on SBE), then
                                                // reset PMU idle counters so `is_gv100_pre_write_quiescent`
                                                // verifies silence before touching the HBM PLL.
                                                let max_polls: u32 =
                                                    if tick_aux.hbm_deferred.dbe_urgent {
                                                        2500
                                                    } else {
                                                        500
                                                    };
                                                let mut ok = false;
                                                for _ in 0..max_polls {
                                                    let Ok(st) = regs.read32(
                                                        nv_rs_core::gpu::ctxsw_dump::NV_PGRAPH_STATUS,
                                                    ) else {
                                                        last_pgraph_status = u32::MAX;
                                                        pgraph_read_failed = true;
                                                        break;
                                                    };
                                                    last_pgraph_status = st;
                                                    if nv_rs_core::gpu::bar0_poll::is_pri_fault_word(
                                                        st,
                                                    ) {
                                                        pgraph_read_failed = true;
                                                        break;
                                                    }
                                                    if st == 0 {
                                                        ok = true;
                                                        break;
                                                    }
                                                    unsafe { nv_rs_os_busy_us(100) };
                                                }
                                                if ok {
                                                    work_us = work_us.saturating_add(tick_aux.busy_watch.reset_hw_idle_counters(regs));
                                                    unsafe { nv_rs_os_busy_us(100) };
                                                }
                                                ok
                                            } else {
                                                paused
                                            };
                                            let out = if drained {
                                                tick_aux.hbm_deferred.poll_and_apply_quiesced(
                                                    &mut tick_aux.hbm_session,
                                                    regs,
                                                    true,
                                                    |io, phase| {
                                                        if matches!(
                                                            phase,
                                                            nv_rs_core::gpu::hbm_clock::HbmWritePhase::Target
                                                        ) && (dbi_selected
                                                            || crate::rmapi_node::hbm_instability_epoch(
                                                                this_gpu_id,
                                                            ) != cur_epoch
                                                            || effective_v100_hbm_ndiv(pci_token)
                                                                != cur_hbm_snap)
                                                        {
                                                            return false;
                                                        }
                                                        crate::rmapi_node::gpu_activity_epoch(
                                                            this_gpu_id,
                                                        ) == cur_activity_epoch
                                                            && nv_rs_core::gpu::hbm_clock::is_gv100_pre_write_quiescent(io)
                                                    },
                                                    |us| unsafe { nv_rs_os_busy_us(us) },
                                                )
                                            } else {
                                                None
                                            };
                                            if active_quiesce && out.is_none() {
                                                quiesce_abort = Some(if !paused {
                                                    (
                                                        nv_rs_core::gpu::hbm_clock::HbmQuiesceAbortReason::SchedDisableFailed,
                                                        pause.readback.unwrap_or(u32::MAX),
                                                    )
                                                } else if pgraph_read_failed {
                                                    (
                                                        nv_rs_core::gpu::hbm_clock::HbmQuiesceAbortReason::PgraphStatusReadFailed,
                                                        last_pgraph_status,
                                                    )
                                                } else if !drained {
                                                    (
                                                        nv_rs_core::gpu::hbm_clock::HbmQuiesceAbortReason::PgraphDrainTimeout,
                                                        last_pgraph_status,
                                                    )
                                                } else {
                                                    (
                                                        nv_rs_core::gpu::hbm_clock::HbmQuiesceAbortReason::PreWriteBusy,
                                                        0,
                                                    )
                                                });
                                            }
                                            let clock_unknown = !tick_aux.hbm_session
                                                .is_clock_verified(inherited_clock_unknown);
                                            crate::rmapi_node::set_hbm_clock_unknown(
                                                this_gpu_id,
                                                clock_unknown,
                                            );
                                            if !clock_unknown {
                                                restore_hbm_pfifo_sched(
                                                    regs,
                                                    pci_token,
                                                    this_gpu_id,
                                                    1,
                                                );
                                            }
                                            unsafe { nv_rs_rmapi_node_unlock() };
                                            out
                                        }
                                    } else {
                                        tick_aux.hbm_deferred.poll_and_apply_quiesced(
                                            &mut tick_aux.hbm_session,
                                            regs,
                                            false,
                                            |_, _| false,
                                            |us| unsafe { nv_rs_os_busy_us(us) },
                                        )
                                    };
                                    if let Some((reason, detail)) = quiesce_abort {
                                        if let Some(streak) =
                                            tick_aux.hbm_deferred.record_quiesce_abort(reason)
                                        {
                                            // SAFETY: pure integer arguments to C pr_warn logger.
                                            unsafe {
                                                nv_rs_hbm_clock_quiesce_abort_log(
                                                    this_gpu_id,
                                                    reason as u32,
                                                    u32::from(
                                                        tick_aux.hbm_session.backoff.active_ndiv,
                                                    ),
                                                    detail,
                                                    u32::from(tick_aux.hbm_deferred.dbe_urgent),
                                                    streak,
                                                );
                                            }
                                        }
                                    } else if deferred_out.is_some() || !active_quiesce {
                                        tick_aux.hbm_deferred.clear_quiesce_abort();
                                    }
                                    tick_aux.live_mclk_khz = tick_aux.hbm_session.current_khz;
                                    // A live step that did not end in a verified new clock, and a
                                    // sysfs write dropped by a write-inhibited session, are logged
                                    // instead of vanishing (#399).
                                    if let Some(out) = deferred_out {
                                        if out.write_inhibited_user_write {
                                            log_hbm_outcome(
                                                &tick_aux.hbm_session,
                                                nv_rs_core::gpu::hbm_clock::HbmOutcome::WriteInhibited,
                                                out.requested_ndiv,
                                            );
                                        } else if let nv_rs_core::gpu::hbm_clock::HbmUnlockStatus::Unlocked {
                                            from,
                                            to,
                                            lock_us,
                                        } = out.status
                                        {
                                            unsafe {
                                                if out.backoff_reason_mask != 0 {
                                                    nv_rs_hbm_clock_backoff_log(
                                                        from.khz(),
                                                        to.khz(),
                                                        u32::from(from.ndiv()),
                                                        u32::from(to.ndiv()),
                                                        lock_us,
                                                        out.backoff_reason_mask,
                                                    );
                                                } else {
                                                    nv_rs_hbm_clock_log(
                                                        from.khz(),
                                                        to.khz(),
                                                        u32::from(from.ndiv()),
                                                        u32::from(to.ndiv()),
                                                        lock_us,
                                                    );
                                                }
                                            }
                                        } else {
                                            log_hbm_outcome(
                                                &tick_aux.hbm_session,
                                                tick_aux.hbm_session.outcome(out.status),
                                                out.requested_ndiv,
                                            );
                                        }
                                    }
                                    }
                                    #[cfg(not(nv_rs_edu_guest))]
                                    clear_pmu_volt_if_transport_failed(
                                        parts_ptr,
                                        &mut p0_state.pmu_volt_loaded,
                                        tick_aux,
                                    );
                                    if hw_idle_sample.is_some() {
                                        work_us = work_us.saturating_add(tick_aux.busy_watch.reset_hw_idle_counters(regs));
                                    }
                                    // Built-in headless idle P-state governor (#169/#397): step
                                    // GPC (and LOGIC rail when PMU VOLT is active) down to P8
                                    // low-power idle (`300 MHz / 650 mV` w/ V/F, or `555 MHz`
                                    // boot-rail) after `idle_pstate_delay_s` of 0% utilization
                                    // and wake immediately on hardware utilization or RM activity.
                                    let util_pct = hw_util.map_or(100, |u| u.gpu_pct);
                                    let vf_active = volt_raised && p0_state.pmu_volt_loaded;
                                    let (_, idle_vbios_vmax) = runtime_vbios_volt_bounds(parts_ptr);
                                    let base_idle_ndiv = pmu_pmgr::idle_gpc_ndiv_for_khz_with_vf(
                                        unsafe { nv_rs_idle_pstate_gpc_khz() },
                                        vf_active,
                                    );
                                    // The parameter or a clock lock may ask for more than the cap
                                    // allows (SD-186). A cap that falls between two of these
                                    // one-second steps counts from the next one.
                                    let req_idle_ndiv =
                                        gpc_lock.clamp_idle_ndiv(base_idle_ndiv, vf_active);
                                    let in_low_power = tick_aux.idle_gov.mode()
                                        == pmu_pmgr::IdlePstateMode::LowPower;
                                    let idle_thermal_cap = if let Some(ref mut st) = p0_state.restore {
                                        // A board enters LowPower only in a 1 Hz tick without load, and then the
                                        // thermal guard below skips that tick. A busy board is left to the guard.
                                        if in_low_power
                                            || (is_1hz_tick
                                                && util_pct == 0
                                                && req_idle_ndiv
                                                    > nv_rs_core::gpu::gv100_p0_boost::MIN_SAFE_GPC_NDIV)
                                        {
                                            nv_rs_core::gpu::gv100_p0_boost::sample_gv100_thermal_tier(
                                                regs,
                                                st,
                                                in_low_power,
                                            )
                                            .max_gpc_ndiv()
                                        } else {
                                            st.tier.max_gpc_ndiv()
                                        }
                                    } else {
                                        u16::MAX
                                    };
                                    let idle_ndiv = tick_aux
                                        .power_cap_gov
                                        .power_capped_idle_ndiv(effective_pl_mw, req_idle_ndiv)
                                        .min(idle_thermal_cap);
                                    let wake_cap = active_safety_ndiv_cap(
                                        tick_aux.power_cap_gov.ceiling(effective_pl_mw),
                                        p0_state.restore.as_ref(),
                                    );
                                    let active_ndiv_target = gpc_lock.clamp_active_ndiv(
                                        tick_aux.applied_gpc_ndiv.max(
                                            nv_rs_core::gpu::gv100_p0_boost::MIN_SAFE_GPC_NDIV,
                                        ),
                                    );
                                    let active_ndiv_raw = active_ndiv_target.min(wake_cap);
                                    let active_ndiv = if vf_active {
                                        cap_ndiv_for_pmu_volt_ceiling(
                                            active_ndiv_raw,
                                            override_uv,
                                            idle_vbios_vmax,
                                            boot_volt_cap,
                                            p0_state.card.as_ref(),
                                        )
                                        .min(tick_aux.wake_fallback_cap)
                                    } else {
                                        nv_rs_core::gpu::gv100_p0_boost::clamp_p0_gpc_ndiv_for_volt_cap(
                                            active_ndiv_raw,
                                            false,
                                            boot_volt_cap,
                                        )
                                        .0
                                        .min(tick_aux.wake_fallback_cap)
                                    };
                                    let idle_enabled = unsafe { nv_rs_idle_pstate() }
                                        && !gpc_lock.prevent_low_power_idle();
                                    if p0_state.restore.is_some() {
                                        let mut idle_applied: Option<(pmu_pmgr::IdlePstateMode, u16, u32)> = None;
                                        let mut idle_failed = false;
                                        let mut idle_state_copy = p0_state.restore;
                                        let _ = tick_aux.idle_gov.tick_tracking_live_ndiv_paced(
                                            idle_enabled,
                                            unsafe { nv_rs_idle_pstate_delay_s() },
                                            util_pct,
                                            activity_seen || hw_active || tick_aux.wake_pending,
                                            idle_ndiv,
                                            active_ndiv,
                                            is_1hz_tick,
                                            p0_state.restore.as_mut().map(|st| &mut st.cur_gpc_ndiv),
                                            |mode, target_ndiv| {
                                                p0_state.touched = true;
                                                match mode {
                                                    pmu_pmgr::IdlePstateMode::LowPower => {
                                                        // Cancel any stale deferred idle voltage
                                                        // reduction whenever entering LowPower or
                                                        // changing the idle clock target.
                                                        tick_aux.pending_idle_volt_uv = 0;
                                                        tick_aux.pending_idle_volt_ndiv = 0;
                                                        // Ramp clocks DOWN first, then lower rail voltage
                                                        // and optionally step PCIe to Gen1 (#397).
                                                        // Use `set_gv100_idle_clocks` for all P8 targets
                                                        // `<= MIN_SAFE_GPC_NDIV` (including 555 MHz / 74)
                                                        // so P0 fabric clocks never run on the 650 mV rail.
                                                        // Select a single voltage target for a P0-style
                                                        // idle override (> NDIV 74) and reuse it both
                                                        // before and after the clock change, preserving
                                                        // the separate low-voltage policy for default
                                                        // P8 clocks (<= NDIV 74).
                                                        let (vbios_vmin, vbios_vmax) =
                                                            runtime_vbios_volt_bounds(parts_ptr);
                                                        let mut post_idle_volt_uv: Option<u32> = None;
                                                        let clk_ok = if target_ndiv
                                                            <= nv_rs_core::gpu::gv100_p0_boost::MIN_SAFE_GPC_NDIV
                                                        {
                                                            post_idle_volt_uv = Some(
                                                                pmu_pmgr::idle_target_volt_uv(
                                                                    target_ndiv,
                                                                    vbios_vmin,
                                                                    vbios_vmax,
                                                                ),
                                                            );
                                                            if let Some((cur_ndiv, cur_duty)) =
                                                                runtime_apply_p8_clock(
                                                                    regs,
                                                                    &mut idle_state_copy,
                                                                    target_ndiv,
                                                                )
                                                            {
                                                                idle_applied = Some((
                                                                    mode, cur_ndiv, cur_duty,
                                                                ));
                                                                true
                                                            } else {
                                                                idle_failed = true;
                                                                false
                                                            }
                                                        } else {
                                                            // When a live idle override targets above the P8 floor
                                                            // (> NDIV 74), raise the LOGIC rail BEFORE raising clocks
                                                            // from 650 mV using one consistent voltage target, and
                                                            // cap against the verified rail ceiling so a static
                                                            // boot-rail cap is accepted without spinning every tick.
                                                            let mut idle_volt_up_ok = true;
                                                            let eff_idle_ndiv = if volt_raised && p0_state.pmu_volt_loaded {
                                                                let volt_ceil = volt_ceiling_uv(override_uv, vbios_vmax);
                                                                let capped_ndiv = cap_ndiv_for_pmu_volt_ceiling(
                                                                    target_ndiv,
                                                                    override_uv,
                                                                    vbios_vmax,
                                                                    boot_volt_cap,
                                                                    p0_state.card.as_ref(),
                                                                );
                                                                let base_floor = p0_state.pending_pmu_volt
                                                                    .map_or(vbios_vmin, |p| {
                                                                        p.target_uv.max(vbios_vmin)
                                                                    })
                                                                    .min(vbios_vmax);
                                                                let p0_idle_v = if override_uv != 0 {
                                                                    volt_ceil
                                                                } else {
                                                                    pmu_pmgr::idle_target_volt_uv(
                                                                        capped_ndiv,
                                                                        base_floor,
                                                                        vbios_vmax,
                                                                    )
                                                                    .max(CardRail::floor_uv(p0_state.card.as_ref(), capped_ndiv).min(volt_ceil))
                                                                };
                                                                post_idle_volt_uv = Some(p0_idle_v);
                                                                #[cfg(not(nv_rs_edu_guest))]
                                                                if tick_aux.live_volt_uv
                                                                    .is_none_or(|cur_v| p0_idle_v > cur_v)
                                                                {
                                                                    idle_volt_up_ok =
                                                                        runtime_pmu_volt_ensure_for_ndiv(
                                                                            regs,
                                                                            parts_ptr,
                                                                            (u64::from(vbios_vmin)
                                                                                << 32)
                                                                                | u64::from(
                                                                                    vbios_vmax,
                                                                                ),
                                                                            (u64::from(override_uv)
                                                                                << 32)
                                                                                | u64::from(
                                                                                    capped_ndiv,
                                                                                ),
                                                                            &mut p0_state.pending_pmu_volt,
                                                                            &mut tick_aux.live_volt_uv,
                                                                            p0_state.card.as_ref(),
                                                                        );
                                                                }
                                                                capped_ndiv
                                                            } else {
                                                                #[cfg(not(nv_rs_edu_guest))]
                                                                if transport_has_failed(parts_ptr) {
                                                                    if let Some(hw_cap) =
                                                                        wake_pwm_fallback_cap(
                                                                            regs,
                                                                            boot_volt_cap,
                                                                            0,
                                                                        )
                                                                    {
                                                                        tick_aux.wake_fallback_cap =
                                                                            tick_aux
                                                                                .wake_fallback_cap
                                                                                .min(hw_cap);
                                                                        target_ndiv.min(
                                                                            tick_aux
                                                                                .wake_fallback_cap,
                                                                        )
                                                                    } else {
                                                                        idle_volt_up_ok = false;
                                                                        0
                                                                    }
                                                                } else {
                                                                    let (pwm0, pwm1) = read_vid0_pwm_pair(regs);
                                                                    let rail_cap =
                                                                        nv_rs_core::gpu::gv100_p0_boost::boot_volt_max_gpc_ndiv_for_pwm(
                                                                            pwm0, pwm1,
                                                                        )
                                                                        .min(boot_volt_cap);
                                                                    target_ndiv.min(rail_cap)
                                                                }
                                                                #[cfg(nv_rs_edu_guest)]
                                                                {
                                                                    let (pwm0, pwm1) = read_vid0_pwm_pair(regs);
                                                                    let rail_cap =
                                                                        nv_rs_core::gpu::gv100_p0_boost::boot_volt_max_gpc_ndiv_for_pwm(
                                                                            pwm0, pwm1,
                                                                        )
                                                                        .min(boot_volt_cap);
                                                                    target_ndiv.min(rail_cap)
                                                                }
                                                            };
                                                            if !idle_volt_up_ok {
                                                                idle_failed = true;
                                                                false
                                                            } else if eff_idle_ndiv
                                                                <= nv_rs_core::gpu::gv100_p0_boost::MIN_SAFE_GPC_NDIV
                                                            {
                                                                // Keep XBAR/NVD/SYS on P8 clocks when capped at or
                                                                // below 555 MHz (e.g. 650 mV failed-transport rail).
                                                                if let Some((cur_ndiv, cur_duty)) =
                                                                    runtime_apply_p8_clock(
                                                                        regs,
                                                                        &mut idle_state_copy,
                                                                        eff_idle_ndiv,
                                                                    )
                                                                {
                                                                    idle_applied = Some((
                                                                        mode, cur_ndiv, cur_duty,
                                                                    ));
                                                                    true
                                                                } else {
                                                                    idle_failed = true;
                                                                    false
                                                                }
                                                            } else if let Some((cur_ndiv, cur_duty)) =
                                                                runtime_apply_idle_boost(
                                                                    regs,
                                                                    eff_idle_ndiv,
                                                                    p0_state.card.as_ref(),
                                                                )
                                                            {
                                                                let gpc_readback =
                                                                    nv_rs_core::gpu::gv100_p0_boost::read_gv100_gpc_nafll_ndiv(
                                                                        regs,
                                                                    );
                                                                let target_verified = if volt_raised
                                                                    && p0_state.pmu_volt_loaded
                                                                {
                                                                    cur_ndiv == eff_idle_ndiv
                                                                        && gpc_readback
                                                                            == Some(eff_idle_ndiv)
                                                                } else {
                                                                    gpc_readback == Some(cur_ndiv)
                                                                };
                                                                if !target_verified {
                                                                    idle_failed = true;
                                                                    false
                                                                } else {
                                                                    idle_applied = Some((
                                                                        mode,
                                                                        cur_ndiv,
                                                                        cur_duty,
                                                                    ));
                                                                    true
                                                                }
                                                            } else {
                                                                idle_failed = true;
                                                                false
                                                            }
                                                        };
                                                        if clk_ok {
                                                            #[cfg(not(nv_rs_edu_guest))]
                                                            if volt_raised && p0_state.pmu_volt_loaded {
                                                                if let Some(idle_v) = post_idle_volt_uv {
                                                                    let mut pio = PmuIo {
                                                                        registers: &mut *regs,
                                                                        parts: unsafe { &mut *parts_ptr },
                                                                    };
                                                                    if !field!(pio, transport).has_failed() {
                                                                        if tick_aux.live_volt_uv
                                                                            .is_none_or(|cur_v| cur_v > idle_v)
                                                                        {
                                                                            tick_aux.live_volt_uv =
                                                                                runtime_pmu_volt_step_live(
                                                                                    &mut pio,
                                                                                    tick_aux.live_volt_uv,
                                                                                    idle_v,
                                                                                );
                                                                        }
                                                                        if tick_aux.live_volt_uv
                                                                            .is_none_or(|v| v > idle_v)
                                                                            && !field!(pio, transport)
                                                                                .has_failed()
                                                                        {
                                                                            if let Some((_, applied_ndiv, _)) =
                                                                                idle_applied
                                                                            {
                                                                                tick_aux.pending_idle_volt_ndiv =
                                                                                    applied_ndiv;
                                                                                tick_aux.pending_idle_volt_uv =
                                                                                    idle_v;
                                                                            }
                                                                        }
                                                                    }
                                                                }
                                                            }
                                                            #[cfg(not(nv_rs_edu_guest))]
                                                            if unsafe { nv_rs_idle_pcie_gen() }
                                                                && tick_aux.saved_idle_pcie_gen.is_none()
                                                                && crate::adapter_start::allows_idle_pcie_gen_downshift(
                                                                    regs.pci_token(),
                                                                )
                                                                && regs.reserve_gv100_recovery_slot()
                                                            {
                                                                match step_idle_pcie_speed(
                                                                    regs,
                                                                    nv_rs_core::gpu::pcie_bif::PcieSpeed::Gen1,
                                                                    true,
                                                                    false,
                                                                ) {
                                                                    Ok((before, after)) if before > after => {
                                                                        tick_aux.saved_idle_pcie_gen =
                                                                            Some(before);
                                                                        regs.retain_idle_pcie_gen(before);
                                                                    }
                                                                    Err(Some(prior))
                                                                        if prior
                                                                            > nv_rs_core::gpu::pcie_bif::PcieSpeed::Gen1 =>
                                                                    {
                                                                        // Retrain may have completed at Gen1
                                                                        // despite a read/poll error: retain prior
                                                                        // speed so wake/teardown restores it.
                                                                        tick_aux.saved_idle_pcie_gen =
                                                                            Some(prior);
                                                                        regs.retain_idle_pcie_gen(prior);
                                                                    }
                                                                    _ => {}
                                                                }
                                                            }
                                                        }
                                                        clk_ok
                                                    }
                                                    pmu_pmgr::IdlePstateMode::Active => {
                                                        // Cancel any deferred idle voltage reduction
                                                        // as soon as wake starts.
                                                        tick_aux.pending_idle_volt_uv = 0;
                                                        tick_aux.pending_idle_volt_ndiv = 0;
                                                        // Restore PCIe speed (retaining saved speed until
                                                        // readback confirms restoration), raise LOGIC rail
                                                        // voltage FIRST (gated by GET_STATUS), then ramp clocks UP.
                                                        #[cfg(not(nv_rs_edu_guest))]
                                                        if let Some(orig_speed) = tick_aux.saved_idle_pcie_gen {
                                                            if let Ok((_, after)) =
                                                                step_idle_pcie_speed(
                                                                    regs, orig_speed, false, false,
                                                                )
                                                            {
                                                                if after >= orig_speed {
                                                                    tick_aux.saved_idle_pcie_gen = None;
                                                                    regs.clear_retained_idle_pcie_gen();
                                                                }
                                                            }
                                                        }
                                                        let (vbios_vmin, vbios_vmax) =
                                                            runtime_vbios_volt_bounds(parts_ptr);
                                                        let mut wake_ndiv =
                                                            if volt_raised && p0_state.pmu_volt_loaded {
                                                                cap_ndiv_for_pmu_volt_ceiling(
                                                                    target_ndiv,
                                                                    override_uv,
                                                                    vbios_vmax,
                                                                    boot_volt_cap,
                                                                    p0_state.card.as_ref(),
                                                                )
                                                            } else {
                                                                nv_rs_core::gpu::gv100_p0_boost::clamp_p0_gpc_ndiv_for_volt_cap(
                                                                    target_ndiv,
                                                                    volt_raised,
                                                                    boot_volt_cap,
                                                                )
                                                                .0
                                                            };
                                                        let mut wake_volt_ok = true;
                                                        let mut wake_use_p8_fabric = false;
                                                        let mut wake_unconfirmed = false;
                                                        #[cfg(not(nv_rs_edu_guest))]
                                                        {
                                                            if volt_raised && p0_state.pmu_volt_loaded {
                                                                wake_volt_ok = runtime_pmu_volt_ensure_for_ndiv(
                                                                    regs,
                                                                    parts_ptr,
                                                                    (u64::from(vbios_vmin) << 32)
                                                                        | u64::from(vbios_vmax),
                                                                    (u64::from(override_uv) << 32)
                                                                        | u64::from(wake_ndiv),
                                                                    &mut p0_state.pending_pmu_volt,
                                                                    &mut tick_aux.live_volt_uv,
                                                                    p0_state.card.as_ref(),
                                                                );
                                                                if wake_volt_ok
                                                                    && wake_ndiv > boot_volt_cap
                                                                    && !rail_supports_ndiv(
                                                                        volt_raised,
                                                                        tick_aux.live_volt_uv,
                                                                        wake_ndiv,
                                                                    )
                                                                {
                                                                    wake_volt_ok = false;
                                                                }
                                                                if wake_volt_ok {
                                                                    tick_aux.wake_fallback_cap =
                                                                        u16::MAX;
                                                                }
                                                            }
                                                            // Whenever PMU FBQ has permanently failed
                                                            // (including after an earlier tick cleared
                                                            // `pmu_volt_loaded`), require a verified live
                                                            // hardware VID0 PWM cap (`Nominal` or
                                                            // `Derated`, capping a 650 mV idle rail at
                                                            // 555 MHz / NDIV 74) and carry it forward.
                                                            // Reject `Unknown` samples (`None`) so a read
                                                            // glitch never clocks above a low rail.
                                                            //
                                                            // The same holds when the PMU did not confirm
                                                            // the voltage but has not halted (a timeout
                                                            // does not fail the transport): waiting for it
                                                            // would leave a busy GPU at idle clocks.
                                                            let pmu_failed = transport_has_failed(parts_ptr);
                                                            if let Some(margin_uv) =
                                                                nv_rs_core::gpu::gv100_p0_boost::unconfirmed_rail_margin_uv(
                                                                    wake_volt_ok,
                                                                    pmu_failed,
                                                                )
                                                            {
                                                                wake_unconfirmed = !pmu_failed;
                                                                if let Some(hw_cap) =
                                                                    wake_pwm_fallback_cap(
                                                                        regs,
                                                                        boot_volt_cap,
                                                                        margin_uv,
                                                                    )
                                                                {
                                                                    tick_aux.wake_fallback_cap =
                                                                        tick_aux
                                                                            .wake_fallback_cap
                                                                            .min(hw_cap);
                                                                    wake_ndiv =
                                                                        wake_ndiv.min(tick_aux.wake_fallback_cap);
                                                                    wake_use_p8_fabric = wake_ndiv
                                                                        <= nv_rs_core::gpu::gv100_p0_boost::MIN_SAFE_GPC_NDIV;
                                                                    wake_volt_ok = true;
                                                                } else {
                                                                    wake_volt_ok = false;
                                                                }
                                                            }
                                                        }
                                                        #[cfg(not(nv_rs_edu_guest))]
                                                        let wake_ndiv = cap_on_rail(
                                                            regs,
                                                            p0_state.card.as_ref(),
                                                            wake_ndiv,
                                                            p0_state.pmu_volt_loaded,
                                                            tick_aux.live_volt_uv,
                                                            p0_state.gpc_limit,
                                                        );
                                                        if !wake_volt_ok {
                                                            tick_aux.wake_pending = true;
                                                            idle_failed = true;
                                                            false
                                                        } else if let Some((cur_ndiv, cur_duty)) =
                                                            if wake_use_p8_fabric {
                                                                // Keep XBAR, NVD, and SYS at or below NDIV 74
                                                                // on a 650 mV failed-transport rail rather than
                                                                // letting P0 boost raise fabric clocks to NDIV 106.
                                                                runtime_apply_p8_clock(
                                                                    regs,
                                                                    &mut idle_state_copy,
                                                                    wake_ndiv,
                                                                )
                                                            } else {
                                                                runtime_apply_idle_boost(
                                                                    regs, wake_ndiv, p0_state.card.as_ref(),
                                                                )
                                                            }
                                                        {
                                                            if nv_rs_core::gpu::gv100_p0_boost::read_gv100_gpc_nafll_ndiv(regs)
                                                                == Some(cur_ndiv)
                                                            {
                                                                tick_aux.wake_pending = false;
                                                                if wake_unconfirmed {
                                                                    // The capped clock is the one in
                                                                    // effect: no retune until the PMU
                                                                    // answers and lifts the cap.
                                                                    tick_aux.applied_gpc_ndiv = cur_ndiv;
                                                                }
                                                                idle_applied =
                                                                    Some((mode, cur_ndiv, cur_duty));
                                                                true
                                                            } else {
                                                                tick_aux.wake_pending = true;
                                                                idle_failed = true;
                                                                false
                                                            }
                                                        } else {
                                                            tick_aux.wake_pending = true;
                                                            idle_failed = true;
                                                            false
                                                        }
                                                    }
                                                }
                                            },
                                        );
                                        if let Some(ref mut st) = p0_state.restore {
                                            if let Some((mode, cur_ndiv, duty)) = idle_applied {
                                                st.cur_gpc_ndiv = cur_ndiv;
                                                st.cur_vid_duty = duty;
                                                if mode == pmu_pmgr::IdlePstateMode::Active {
                                                    p0_state.boost_dirty = false;
                                                    if gpc_lock.is_active() {
                                                        tick_aux.applied_gpc_ndiv = cur_ndiv;
                                                        let full_target = gpc_lock.clamp_active_ndiv(
                                                            tick_aux.last_target_gpc.max(cur_ndiv),
                                                        );
                                                        let safe_max = if vf_active {
                                                            cap_ndiv_for_pmu_volt_ceiling(
                                                                full_target,
                                                                override_uv,
                                                                idle_vbios_vmax,
                                                                boot_volt_cap,
                                                                p0_state.card.as_ref(),
                                                            )
                                                        } else {
                                                            nv_rs_core::gpu::gv100_p0_boost::clamp_p0_gpc_ndiv_for_volt_cap(
                                                                full_target,
                                                                false,
                                                                boot_volt_cap,
                                                            )
                                                            .0
                                                        };
                                                        // SD-5479: the thermal ticks write up to this ceiling.
                                                        st.max_gpc_ndiv = safe_max.min(p0_state.gpc_limit);
                                                        tick_aux.last_target_gpc = full_target;
                                                    }
                                                }
                                            } else if idle_failed {
                                                p0_state.boost_failed(regs, None);
                                            }
                                        }
                                        // Retry any unfinished P8 idle voltage reduction without
                                        // reapplying the clocks while verified idle clocks still
                                        // permit the lower target voltage.
                                        #[cfg(not(nv_rs_edu_guest))]
                                        if tick_aux.idle_gov.mode() == pmu_pmgr::IdlePstateMode::LowPower
                                            && volt_raised
                                            && p0_state.pmu_volt_loaded
                                            && tick_aux.pending_idle_volt_uv != 0
                                        {
                                            let still_pending = retry_pending_idle_volt_drop(
                                                regs,
                                                parts_ptr,
                                                p0_state.restore.as_ref().map(|st| st.cur_gpc_ndiv),
                                                tick_aux.pending_idle_volt_ndiv,
                                                tick_aux.pending_idle_volt_uv,
                                                &mut tick_aux.live_volt_uv,
                                            );
                                            if !still_pending {
                                                tick_aux.pending_idle_volt_uv = 0;
                                                tick_aux.pending_idle_volt_ndiv = 0;
                                            }
                                        }
                                    }
                                    // Only run P0 thermal restoration while Active so it never
                                    // fights IdlePstateGovernor in LowPower mode (#169), and cap
                                    // thermal Full-tier restore to the active power-cap ceiling so
                                    // thermal restoration never overshoots `-pl` (#853).
                                    if is_1hz_tick
                                        && tick_aux.idle_gov.mode() == pmu_pmgr::IdlePstateMode::Active
                                    {
                                        tick_aux.wake_pending = false;
                                        tick_aux.pending_idle_volt_uv = 0;
                                        tick_aux.pending_idle_volt_ndiv = 0;
                                        // Retry any deferred idle PCIe link restoration while Active.
                                        #[cfg(not(nv_rs_edu_guest))]
                                        if let Some(orig_speed) = tick_aux.saved_idle_pcie_gen {
                                            if let Ok((_, after)) =
                                                step_idle_pcie_speed(regs, orig_speed, false, false)
                                            {
                                                if after >= orig_speed {
                                                    tick_aux.saved_idle_pcie_gen = None;
                                                    regs.clear_retained_idle_pcie_gen();
                                                }
                                            }
                                        }
                                        if let Some(ref mut st) = p0_state.restore {
                                            let saved_max = st.max_gpc_ndiv;
                                            let mut eff_max =
                                                saved_max.min(tick_aux.wake_fallback_cap);
                                            #[cfg(not(nv_rs_edu_guest))]
                                            if tick_aux.wake_fallback_cap < u16::MAX
                                                && unsafe {
                                                    (*(*parts_ptr).persist.as_ptr())
                                                        .transport
                                                        .has_failed()
                                                }
                                            {
                                                eff_max = match wake_pwm_fallback_cap(
                                                    regs,
                                                    boot_volt_cap,
                                                    0,
                                                ) {
                                                    Some(hw_cap) => eff_max.min(hw_cap),
                                                    None => eff_max.min(st.cur_gpc_ndiv),
                                                };
                                            }
                                            if effective_pl_mw != 0 && tick_aux.applied_gpc_ndiv > 0 {
                                                eff_max = eff_max.min(tick_aux.applied_gpc_ndiv);
                                            }
                                            eff_max = nv_rs_core::gpu::gv100_p0_boost::clamp_p0_gpc_ndiv_for_volt_cap(
                                                eff_max,
                                                volt_raised,
                                                boot_volt_cap,
                                            )
                                            .0;
                                            // SD-200: recovery must obey a pending lower request
                                            // without applying its voltage before confirmation.
                                            let pending_descent = p0_state.boost_dirty
                                                && new_gpc != 0 && new_gpc < saved_max;
                                            if pending_descent {
                                                eff_max = eff_max.min(new_gpc);
                                            }
                                            // SD-5479: this tick writes without `cap_on_rail`.
                                            eff_max = eff_max.min(p0_state.gpc_limit);
                                            // A failed power read while idle lowered only this cap.
                                            eff_max = eff_max.min(
                                                tick_aux.power_cap_gov.ceiling(effective_pl_mw),
                                            );
                                            st.max_gpc_ndiv = eff_max;
                                            st.fabric_cap = nv_rs_core::gpu::gv100_p0_boost::fallback_fabric_cap(
                                                tick_aux.wake_fallback_cap,
                                            );
                                            // The rail goes up before the clock: the power cap or the next
                                            // retune raises both.
                                            p0_state.boost_dirty |=
                                                nv_rs_core::gpu::gv100_p0_boost::thermal_tick_gv100_p0_on_rail(
                                                    regs,
                                                    st,
                                                    volt_raised,
                                                    tick_aux.live_volt_uv,
                                                    pending_descent,
                                                    p0_state.card.as_ref(),
                                                    // SAFETY: a busy wait has no memory-safety precondition.
                                                    |us| unsafe { nv_rs_os_busy_us(us) },
                                                );
                                            st.max_gpc_ndiv = saved_max;
                                        }
                                    }
                                    } // end 1 Hz slow-path tick
                                    // SD-5479: the governor's target, its voltage request and its comparison with
                                    // the live clock all stay at the limit that `cap_on_rail` writes.
                                    let new_gpc_raw = if gpc_lock.is_active() {
                                        gpc_lock.clamp_active_ndiv(tick_aux.last_target_gpc)
                                    } else {
                                        tick_aux.last_target_gpc
                                    }
                                    .min(p0_state.gpc_limit);
                                    let new_gpc = if volt_raised && p0_state.pmu_volt_loaded {
                                        new_gpc_raw.min(tick_aux.wake_fallback_cap)
                                    } else {
                                        nv_rs_core::gpu::gv100_p0_boost::clamp_p0_gpc_ndiv_for_volt_cap(
                                            new_gpc_raw,
                                            false,
                                            boot_volt_cap,
                                        )
                                        .0
                                        .min(tick_aux.wake_fallback_cap)
                                    };
                                    let hw_util = tick_aux.last_hw_util;
                                    let mut tick_limit_mw = effective_pl_mw;
                                    let mut inputs_unwatched = false;
                                    let mut power_not_asked = false;
                                    let mut read_failed = false;
                                    let hw_power_mw = ina3221_loc
                                        .and_then(|(port, addr)| {
                                            runtime_ina3221_poll(regs, port, addr)
                                        })
                                        .or_else(|| {
                                            // #136: the PMU's PWR_DEVICE copy-out, once
                                            // `runtime_pmu_power_bringup` succeeded. The input
                                            // limits are checked only here, not when an INA3221
                                            // gave the total.
                                            #[cfg(not(nv_rs_edu_guest))]
                                            {
                                                let mut pio = PmuIo {
                                                    registers: &mut *regs,
                                                    parts: unsafe { &mut *parts_ptr },
                                                };
                                                // Too little time is not a failed read. A failure from
                                                // before still counts (SD-186).
                                                power_not_asked = pmu_power_read_has_no_time(&mut pio);
                                                let reading =
                                                    if power_not_asked { None } else { pmu_power_read(&mut pio) };
                                                inputs_unwatched =
                                                    board_inputs_unwatched(&mut pio, ina3221_loc.is_some());
                                                let floor_holds = inputs_unwatched && effective_pl_mw != 0;
                                                // What is asked for now: while the card is idle, `last_req_gpc` is older.
                                                let req_gpc = if floor_holds {
                                                    gpc_lock.live_request(
                                                        effective_v100_p0_gpc_ndiv(pio.registers.pci_token(), vbios_vf),
                                                        p0_state.restore.is_some(),
                                                    )
                                                } else {
                                                    0
                                                };
                                                pmu_log_power_floor(&mut pio, floor_holds, req_gpc);
                                                let Some(mw) = reading else {
                                                    // Nor is a read that the deadline of the tick cut short, until
                                                    // the next one (SD-47).
                                                    power_not_asked |= field!(pio, power_pacing).is_cut();
                                                    read_failed = field!(pio, power_pacing).has_failed()
                                                        && !field!(pio, power_pacing).is_cut();
                                                    return None;
                                                };
                                                tick_limit_mw =
                                                    pmu_check_input_limits(&mut pio, tick_limit_mw, mw);
                                                Some(mw)
                                            }
                                            #[cfg(nv_rs_edu_guest)]
                                            None
                                        });
                                    #[cfg(not(nv_rs_edu_guest))]
                                    clear_pmu_volt_if_transport_failed(
                                        parts_ptr,
                                        &mut p0_state.pmu_volt_loaded,
                                        tick_aux,
                                    );
                                    // Live `nvidia-smi -pl` & default VBIOS TDP power-limit
                                    // enforcement (#136): closed-loop GPC NAFLL stepping with
                                    // INA3221/PMU power, or proportional open-loop GPC cap when
                                    // no sensor is present and `-pl` is below `max_tdp_mw`.
                                    let clock_active =
                                        tick_aux.idle_gov.mode() == pmu_pmgr::IdlePstateMode::Active;
                                    let power_capping = effective_pl_mw != 0 && clock_active;
                                    let thermal_cap = p0_state.restore
                                        .as_ref()
                                        .map_or(u16::MAX, |st| st.tier.max_gpc_ndiv());
                                    #[cfg(not(nv_rs_edu_guest))]
                                    {
                                        let mut pio = PmuIo {
                                            registers: &mut *regs,
                                            // SAFETY: `parts_ptr` points to this worker's live `Parts`.
                                            parts: unsafe { &mut *parts_ptr },
                                        };
                                        tick_limit_mw = runtime_hbm_temp_and_limit(
                                            &mut pio,
                                            this_gpu_id,
                                            tick_limit_mw,
                                            hw_power_mw,
                                            power_capping && !inputs_unwatched && !power_not_asked,
                                        );
                                    }
                                    // Also while idle: the next wake starts at this cap, and a
                                    // retry can block this thread for seconds (SD-186).
                                    let unwatched_cap = inputs_unwatched
                                        .then(|| tick_aux.power_cap_gov.tick_without_reading(new_gpc));
                                    let read_err = if power_not_asked { read_failed } else { hw_power_mw.is_none() };
                                    let gov = &mut tick_aux.power_cap_gov;
                                    let power_cap = if !power_capping {
                                        if effective_pl_mw != 0 && unwatched_cap.is_none() && read_err {
                                            gov.skip_read_with_work(effective_pl_mw, new_gpc, true, 0);
                                        }
                                        u16::MAX
                                    } else if let Some(cap) = unwatched_cap {
                                        cap
                                    } else if power_not_asked {
                                        // Not read: the cap stays, unless the last read failed.
                                        gov.skip_read_with_work(effective_pl_mw, new_gpc, read_failed, work_us)
                                    } else {
                                        gov.tick_with_work(tick_limit_mw, new_gpc, hw_power_mw, work_us)
                                    };
                                    #[cfg(not(nv_rs_edu_guest))]
                                    {
                                        let is_p8_low_power = tick_aux.idle_gov.mode()
                                            == pmu_pmgr::IdlePstateMode::LowPower
                                            && p0_state.restore.as_ref().is_some_and(|st| {
                                                st.cur_gpc_ndiv
                                                    <= nv_rs_core::gpu::gv100_p0_boost::MIN_SAFE_GPC_NDIV
                                            });
                                        // An idle GPU has no reason, also if the cap lowers its
                                        // clock (SD-186).
                                        let reasons = if clock_active {
                                            tick_aux.power_cap_gov
                                                .clock_reasons(new_gpc, power_cap, thermal_cap)
                                        } else {
                                            0
                                        };
                                        // The clock of the interval that ends now.
                                        let live_gpc = if clock_active {
                                            p0_state.restore
                                                .as_ref()
                                                .map_or(tick_aux.applied_gpc_ndiv, |st| st.cur_gpc_ndiv)
                                        } else {
                                            u16::MAX
                                        };
                                        let now_ns = crate::clock::LinuxClock.monotonic_ns();
                                        crate::rmapi_node::add_live_power_cap_time(
                                            this_gpu_id,
                                            tick_aux.power_cap_gov.count_capped_ns(
                                                now_ns,
                                                live_gpc,
                                                power_cap,
                                                reasons,
                                                hw_power_mw.is_some(),
                                                vbios_vf.map_or(0, |vf| vf.rated_gpc_mhz),
                                            ),
                                        );
                                        // Integrate board energy from worker power readings (stock divergence SD-3278).
                                        crate::rmapi_node::add_live_energy_mj(
                                            this_gpu_id,
                                            tick_aux.energy.record(now_ns, hw_power_mw),
                                        );
                                        crate::rmapi_node::set_live_clock_state(
                                            this_gpu_id,
                                            is_p8_low_power,
                                            reasons,
                                        );
                                    }
                                    unsafe {
                                        nv_rs_rmapi_update_power_telemetry(
                                            this_gpu_id,
                                            u8::from(
                                                tick_aux.idle_gov.mode()
                                                    == pmu_pmgr::IdlePstateMode::LowPower,
                                            ),
                                            tick_aux.idle_gov.transitions(),
                                            tick_aux.idle_gov.total_idle_secs(),
                                            reported_pl_mw,
                                        );
                                    }
                                    if power_capping {
                                        let pl_gpc = power_cap.min(thermal_cap);
                                        if hw_power_mw.is_some() {
                                            tick_aux.power_cap_gov.clamp_closed_loop_cap(pl_gpc);
                                        }
                                        let live_gpc = p0_state.restore
                                            .as_ref()
                                            .map_or(tick_aux.applied_gpc_ndiv, |st| st.cur_gpc_ndiv);
                                        let base_volt_floor = p0_state.pending_pmu_volt
                                            .map_or(pmu_volt::MIN_SAFE_VOLT_UV, |p| p.target_uv);
                                        if pl_gpc != live_gpc
                                            && pl_gpc > 0
                                            && regs.reserve_gv100_recovery_slot()
                                        {
                                            if p0_state.baseline.is_none() {
                                                p0_state.baseline = regs.retained_gv100_p0().or_else(|| {
                                                    nv_rs_core::gpu::gv100_p0_boost::snapshot_gv100_p0_baseline(
                                                        regs,
                                                    )
                                                });
                                            }
                                            if p0_state.baseline.is_none() {
                                                p0_state.boost_dirty = true;
                                                if !p0_state.touched && p0_state.pending_pmu_volt.is_none() {
                                                    regs.release_clean_gv100_recovery_slot();
                                                }
                                            } else {
                                                let was_p0_touched = p0_state.touched;
                                                p0_state.touched = true;
                                                let prev_gpc = live_gpc;
                                                let (vbios_vmin, vbios_vmax) =
                                                    runtime_vbios_volt_bounds(parts_ptr);
                                                let eff_pl_gpc = if volt_raised && p0_state.pmu_volt_loaded {
                                                    cap_ndiv_for_pmu_volt_ceiling(
                                                        pl_gpc,
                                                        override_uv,
                                                        vbios_vmax,
                                                        boot_volt_cap,
                                                        p0_state.card.as_ref(),
                                                    )
                                                    .min(tick_aux.wake_fallback_cap)
                                                } else {
                                                    nv_rs_core::gpu::gv100_p0_boost::clamp_p0_gpc_ndiv_for_volt_cap(
                                                        pl_gpc,
                                                        volt_raised,
                                                        boot_volt_cap,
                                                    )
                                                    .0
                                                    .min(tick_aux.wake_fallback_cap)
                                                };
                                                // V/F scaling under `-pl`: raise voltage BEFORE raising
                                                // frequency on ramp-up; lower voltage AFTER lowering
                                                // frequency on ramp-down (#543, #853).
                                                let desired_volt_uv = if volt_raised && p0_state.pmu_volt_loaded {
                                                    runtime_rail_uv_for_ndiv(
                                                        (vbios_vmin, vbios_vmax),
                                                        override_uv,
                                                        p0_state.pending_pmu_volt.as_ref(),
                                                        eff_pl_gpc,
                                                        p0_state.card.as_ref(),
                                                    )
                                                } else {
                                                    None
                                                };
                                                let mut volt_up_ok = true;
                                                if eff_pl_gpc > prev_gpc {
                                                    if volt_raised && p0_state.pmu_volt_loaded {
                                                        #[cfg(not(nv_rs_edu_guest))]
                                                        {
                                                            volt_up_ok = runtime_pmu_volt_ensure_for_ndiv(
                                                                regs,
                                                                parts_ptr,
                                                                (u64::from(vbios_vmin) << 32)
                                                                    | u64::from(vbios_vmax),
                                                                (u64::from(override_uv) << 32)
                                                                    | u64::from(eff_pl_gpc),
                                                                &mut p0_state.pending_pmu_volt,
                                                                &mut tick_aux.live_volt_uv,
                                                                p0_state.card.as_ref(),
                                                            );
                                                        }
                                                        // The rail can still be that of an even higher clock.
                                                        tick_aux.pending_volt_drop_uv =
                                                            waiting_volt_drop(desired_volt_uv, tick_aux.live_volt_uv);
                                                    }
                                                    // When PMU FBQ has permanently failed (with or
                                                    // without `pmu_volt_loaded` still set), authorize
                                                    // power-cap recovery ONLY up to a freshly verified
                                                    // live hardware PWM ceiling; reject `Unknown`
                                                    // samples and targets above that ceiling.
                                                    // A PMU that only did not answer is bounded the
                                                    // same way for this step (with the margin of its
                                                    // unanswered request). That leaves a lasting cap only
                                                    // at 555 MHz, where the fabric clocks have to stay at
                                                    // P8 until the PMU confirms the voltage.
                                                    #[cfg(not(nv_rs_edu_guest))]
                                                    let pmu_failed = transport_has_failed(parts_ptr);
                                                    #[cfg(not(nv_rs_edu_guest))]
                                                    if let Some(margin_uv) =
                                                        nv_rs_core::gpu::gv100_p0_boost::unconfirmed_rail_margin_uv(
                                                            volt_up_ok,
                                                            pmu_failed,
                                                        )
                                                    {
                                                        volt_up_ok = active_pwm_allows_retune(
                                                            regs, boot_volt_cap, margin_uv, pmu_failed, eff_pl_gpc,
                                                            &mut tick_aux.wake_fallback_cap,
                                                        );
                                                    }
                                                    if volt_raised
                                                        && p0_state.pmu_volt_loaded
                                                        && eff_pl_gpc > boot_volt_cap
                                                        && !rail_supports_ndiv(
                                                            volt_raised,
                                                            tick_aux.live_volt_uv,
                                                            eff_pl_gpc,
                                                        )
                                                    {
                                                        volt_up_ok = false;
                                                    }
                                                }
                                                let boost_target = if volt_up_ok { eff_pl_gpc } else { prev_gpc }
                                                    .min(tick_aux.wake_fallback_cap);
                                                #[cfg(not(nv_rs_edu_guest))]
                                                let boost_target = cap_on_rail(
                                                    regs,
                                                    p0_state.card.as_ref(),
                                                    boost_target,
                                                    p0_state.pmu_volt_loaded,
                                                    tick_aux.live_volt_uv,
                                                    p0_state.gpc_limit,
                                                );
                                                if (!volt_up_ok || eff_pl_gpc < pl_gpc)
                                                    && hw_power_mw.is_some()
                                                {
                                                    tick_aux.power_cap_gov.clamp_closed_loop_cap(boost_target);
                                                }
                                                match runtime_boost_with_pwm_cap(regs, boost_target, tick_aux.wake_fallback_cap, p0_state.card.as_ref()) {
                                                    nv_rs_core::gpu::gv100_p0_boost::P0BoostStatus::Boosted {
                                                        saved,
                                                        ..
                                                    } => {
                                                        let eff_gpc = saved.cur_gpc_ndiv;
                                                        if !saved.gpc_request_confirmed(regs) {
                                                            p0_state.boost_failed(regs, Some(saved));
                                                        } else {
                                                            tick_aux.applied_gpc_ndiv = eff_gpc;
                                                            p0_state.boost_dirty = false;
                                                            if eff_gpc < prev_gpc {
                                                                if let (Some(cur_v), Some(dst_v)) =
                                                                    (tick_aux.live_volt_uv, desired_volt_uv)
                                                                {
                                                                    if dst_v < cur_v {
                                                                        #[cfg(not(nv_rs_edu_guest))]
                                                                        {
                                                                            let mut pio = PmuIo {
                                                                                registers: &mut *regs,
                                                                                parts: unsafe { &mut *parts_ptr },
                                                                            };
                                                                            tick_aux.live_volt_uv =
                                                                                runtime_pmu_volt_step_live(
                                                                                    &mut pio,
                                                                                    Some(cur_v),
                                                                                    dst_v,
                                                                                );
                                                                        }
                                                                        if tick_aux.live_volt_uv.is_some_and(|v| v <= dst_v) {
                                                                            tick_aux.pending_volt_drop_uv = None;
                                                                        } else {
                                                                            tick_aux.pending_volt_drop_uv = Some(dst_v);
                                                                        }
                                                                    }
                                                                }
                                                            }
                                                            if let Some(ref mut st) = p0_state.restore {
                                                                st.cur_gpc_ndiv = eff_gpc;
                                                                st.cur_vid_duty = saved.cur_vid_duty;
                                                                st.max_gpc_ndiv =
                                                                    st.max_gpc_ndiv.max(eff_gpc);
                                                            } else {
                                                                p0_state.restore = Some(RuntimeP0State::restore_with_baseline(
                                                                    saved, p0_state.baseline,
                                                                ));
                                                            }
                                                        }
                                                    }
                                                    nv_rs_core::gpu::gv100_p0_boost::P0BoostStatus::Disabled
                                                    | nv_rs_core::gpu::gv100_p0_boost::P0BoostStatus::NotGv100(_)
                                                    | nv_rs_core::gpu::gv100_p0_boost::P0BoostStatus::InvalidTarget(_) => {
                                                        p0_state.boost_dirty = true;
                                                        if !was_p0_touched
                                                            && p0_state.pending_pmu_volt.is_none()
                                                        {
                                                            p0_state.touched = false;
                                                            regs.release_clean_gv100_recovery_slot();
                                                        }
                                                    }
                                                    nv_rs_core::gpu::gv100_p0_boost::P0BoostStatus::NafllNotReady(_) => {
                                                        p0_state.boost_failed(regs, None);
                                                    }
                                                }
                                            }
                                        } else if let Some(drop_v) = tick_aux.pending_volt_drop_uv {
                                            // Retry an incomplete post-downstep voltage reduction
                                            // even when NDIV is unchanged, provided the verified
                                            // live clock still permits `drop_v`.
                                            if volt_raised && p0_state.pmu_volt_loaded {
                                                let hw_gpc = nv_rs_core::gpu::gv100_p0_boost::read_gv100_gpc_nafll_ndiv(regs);
                                                let min_safe_v =
                                                    pmu_volt::target_volt_uv_for_ndiv(live_gpc)
                                                        .max(base_volt_floor)
                                                        .max(CardRail::floor_uv(p0_state.card.as_ref(), live_gpc));
                                                if drop_v < min_safe_v
                                                    || tick_aux.live_volt_uv.is_some_and(|v| v <= drop_v)
                                                {
                                                    tick_aux.pending_volt_drop_uv = None;
                                                } else if hw_gpc != Some(live_gpc) {
                                                    // Live hardware clock is unconfirmed or differs
                                                    // from `live_gpc`: keep current rail and retry clock.
                                                    p0_state.boost_failed(regs, None);
                                                } else {
                                                    #[cfg(not(nv_rs_edu_guest))]
                                                    {
                                                        let mut pio = PmuIo {
                                                            registers: &mut *regs,
                                                            parts: unsafe { &mut *parts_ptr },
                                                        };
                                                        tick_aux.live_volt_uv = runtime_pmu_volt_step_live(
                                                            &mut pio,
                                                            tick_aux.live_volt_uv,
                                                            drop_v,
                                                        );
                                                    }
                                                    if tick_aux.live_volt_uv.is_some_and(|v| v <= drop_v) {
                                                        tick_aux.pending_volt_drop_uv = None;
                                                    }
                                                }
                                            } else {
                                                tick_aux.pending_volt_drop_uv = None;
                                            }
                                        }
                                    }
                                    // Over the limit: the next tick comes after 50 ms (stock
                                    // divergence SD-186).
                                    let fast = power_capping && tick_aux.power_cap_gov.wants_fast_tick();
                                    runtime_hwmon_die_temperature(regs, this_gpu_id);
                                    #[cfg(not(nv_rs_edu_guest))]
                                    clear_pmu_volt_if_transport_failed(
                                        parts_ptr,
                                        &mut p0_state.pmu_volt_loaded,
                                        tick_aux,
                                    );
                                    #[cfg(not(nv_rs_edu_guest))]
                                    {
                                        let halted = with_parts_transport(
                                            parts_ptr, pmu_fbq::Transport::is_falcon_halted,
                                        );
                                        runtime_gv100_thermal_status(regs, this_gpu_id, !halted);
                                    }
                                    // SAFETY: `regs` retains the live PCI handle. Parked ticks
                                    // use trylock so an RM ioctl waiting for this worker can proceed.
                                    unsafe {
                                        crate::rmapi_node::update_live_telemetry(
                                            regs.pci_token(),
                                            tick_aux.live_mclk_khz,
                                            hw_util,
                                            hw_power_mw.map(Into::into),
                                            tick_aux.live_volt_uv,
                                            false,
                                        );
                                    }
                                    // Last, because a query without an answer waits for seconds: the clock of this tick
                                    // is set by now, and its values are published.
                                    #[cfg(not(nv_rs_edu_guest))]
                                    {
                                        // The query adds nothing to a tick that has already waited for a slow PMU: a GR
                                        // reset or an HSHUB update waits 5 s for this thread.
                                        let budget = level_guard::Budget::lasting(tick_start_ns, TICK_PMU_US);
                                        set_parts_budget(parts_ptr, Some(budget));
                                        {
                                            let mut pio = PmuIo {
                                                registers: &mut *regs,
                                                // SAFETY: only this worker uses `Parts`, which outlives
                                                // the runtime. No other borrow is live here, and this one
                                                // ends with the block.
                                                parts: unsafe { &mut *parts_ptr },
                                            };
                                            // A query without its full time could end as an open request,
                                            // which stops the power reads (SD-186).
                                            if is_1hz_tick && !pmu_tick_is_short(&mut pio) {
                                                runtime_pmu_fan_status(&mut pio);
                                            }
                                            runtime_clock_notice(&mut pio, this_gpu_id, tick_aux.live_mclk_khz, false);
                                        }
                                        // The query can find the PMU halted.
                                        clear_pmu_volt_if_transport_failed(
                                            parts_ptr,
                                            &mut p0_state.pmu_volt_loaded,
                                            tick_aux,
                                        );
                                    }
                                    #[cfg(not(nv_rs_edu_guest))]
                                    set_parts_budget(parts_ptr, None);
                                    let poll_idle_next = nvlink_ready
                                        && !tick_aux.wake_pending
                                        && tick_aux.idle_gov.mode() == pmu_pmgr::IdlePstateMode::LowPower
                                        && crate::rmapi_node::gpu_idle_poll_demand(this_gpu_id);
                                    let pace_changed = tick_aux.tick_pace.set_fast(fast);
                                    if pace_changed || idle_poll != poll_idle_next {
                                        // SAFETY: `regs` retains the live PCI handle, and this is the
                                        // runtime worker.
                                        unsafe {
                                            nv_rs_runtime_set_short_wait(regs.pci_token(), fast, poll_idle_next)
                                        };
                                    }
                                    tick_aux.idle_poll_deadline_ns = if poll_idle_next {
                                        // Board-management RPCs can move FB_BUSY and the 1 Hz
                                        // sampler resets the counters. Start after both.
                                        tick_aux.idle_wake_watch.rebaseline(regs);
                                        crate::clock::LinuxClock
                                            .monotonic_ns()
                                            .saturating_add(
                                                u64::from(tick_aux.tick_pace.interval_us()) * 1_000,
                                            )
                                    } else {
                                        0
                                    };
                                };
                                let mut on_hshub_update = |regs: &mut LockedGpuRegisters,
                                                           c0: u32,
                                                           c1: u32,
                                                           c2: u32,
                                                           _c6: u32|
                                 -> bool {
                                    runtime_hshub_update(regs, parts_ptr, c0, c1, c2)
                                };
                                let fan_alive = pmu_fan_startup_pmu_alive(io);
                                let ce_ready = runtime_prepare_ce_and_video(
                                    io,
                                    nvlink_ready,
                                    skip_nvdec,
                                    hbm_verified,
                                    fan_alive,
                                    runtime_result,
                                );
                                #[cfg(not(nv_rs_edu_guest))]
                                let ce_ready = v100_dbi_startup(
                                    ce_ready,
                                    runtime_result,
                                    |submitted| {
                                        let Some(claim) = dbi else { return Ok(()) };
                                        claim.run(submitted, |verify, sent| {
                                            v100_dbi_workaround(io, main_ctx_size, verify, sent)
                                        }).inspect_err(|&stage| io.parts.notes.note(0x4442_49ff, stage))
                                    },
                                    || tick_aux.hbm_session.refuse_unconfirmed_precharge(),
                                );
                                if ce_ready {
                                    let now = crate::clock::LinuxClock.monotonic_ns();
                                    crate::rmapi_node::add_live_energy_mj(
                                        gpu_id,
                                        tick_aux.energy.record_startup_interval(now),
                                    );
                                    let on_active = |registers: &mut LockedGpuRegisters| {
                                        // SAFETY: only this worker uses `Parts`, which outlives the
                                        // runtime, and no other borrow is live where this is called.
                                        let parts = unsafe { &mut *parts_ptr };
                                        let mut pio = PmuIo { registers, parts };
                                        runtime_pmu_fan_on_active(&mut pio)
                                    };
                                    *runtime_result = crate::bar1_bringup::run_runtime_hold(
                                        io.registers,
                                        plan,
                                        computed,
                                        default_us,
                                        main_ctx_size,
                                        nvlink_ready,
                                        &loaded.golden,
                                        &mut on_gr_reset,
                                        &on_active,
                                        &mut |regs| on_tick(regs, tick_aux),
                                        &mut on_hshub_update,
                                    );
                                }
                                if nvlink_ready {
                                    if nv_rs_core::gpu::nvlink_gv100::restore_gv100_ce_pce2lce_default(
                                        io.registers,
                                        |us| {
                                            // SAFETY: `nv_rs_os_busy_us` busy-waits the requested microseconds.
                                            unsafe { nv_rs_os_busy_us(us) }
                                        },
                                    )
                                    .is_err()
                                        && runtime_result.is_ok()
                                    {
                                        *runtime_result =
                                            Err(crate::bar1_bringup::RuntimeHoldError::Startup(-5));
                                    }
                                }
                                if nvlink_ready
                                    && io.registers.read32(0x001f_bc00).unwrap_or(
                                        nv_rs_core::gpu::nvlink_gv100::HSHUB_CONFIG0_ALL_PCIE,
                                    ) != nv_rs_core::gpu::nvlink_gv100::HSHUB_CONFIG0_ALL_PCIE
                                {
                                    let c6 = io.registers.read32(0x001f_bc18).unwrap_or(0);
                                    let _ = on_hshub_update(
                                        io.registers,
                                        nv_rs_core::gpu::nvlink_gv100::HSHUB_CONFIG0_ALL_PCIE,
                                        0,
                                        0,
                                        c6,
                                    );
                                }
                                runtime_hbm_teardown(io.registers, &mut tick_aux.hbm_session);
                                // SAFETY: the locked GPU registers provide the live PCI token.
                                #[cfg(not(nv_rs_edu_guest))]
                                crate::rmapi_node::end_live_state(unsafe {
                                    nv_rs_pci_gpu_id(io.registers.pci_token())
                                });
                                #[cfg(not(nv_rs_edu_guest))]
                                teardown_idle_pcie_gen(
                                    io.registers,
                                    &mut io.parts.notes,
                                    &mut tick_aux.saved_idle_pcie_gen,
                                );
                                teardown_gv100_p0_and_volt(
                                    io,
                                    p0_state.restore.as_ref(),
                                    p0_state.baseline.as_ref(),
                                    p0_state.touched,
                                    p0_state.pending_pmu_volt.as_ref(),
                                    p0_state.pmu_volt_loaded,
                                );
                                runtime_video_unload(io.registers, io.parts.records);
                                #[cfg(not(nv_rs_edu_guest))]
                                // SAFETY: GV100 runtime teardown has stopped polling; release any
                                // live ECC slot reclaimed after `nv_rs_rmapi_gpu_remove`.
                                unsafe {
                                    crate::rmapi_node::clear_live_ecc(io.registers.pci_token());
                                }
}

#[cfg(not(nv_rs_edu_guest))]
struct TickAux {
    tick_pace: nv_rs_core::gpu::thermal_power::TickPace,
    busy_watch: pmu_pmgr::BusyWatch,
    idle_wake_watch: pmu_pmgr::IdleWakeWatch,
    idle_poll_deadline_ns: u64,
    wake_pending: bool,
    wake_fallback_cap: u16,
    pending_idle_volt_ndiv: u16,
    last_target_gpc: u16,
    last_req_gpc: u16,
    pending_idle_volt_uv: u32,
    live_mclk_khz: u32,
    seen_instability_epoch: u32,
    last_activity_epoch: u32,
    last_hbm_activity_epoch: u32,
    last_clock_lock_epoch: u32,
    last_hw_util: Option<pmu_pmgr::HwUtil>,
    hbm_deferred: nv_rs_core::gpu::hbm_clock::HbmDeferredStep,
    saved_idle_pcie_gen: Option<nv_rs_core::gpu::pcie_bif::PcieSpeed>,
    idle_gov: pmu_pmgr::IdlePstateGovernor,
    power_cap_gov: nv_rs_core::gpu::thermal_power::PowerCapGovernor,
    energy: nv_rs_core::gpu::thermal_power::EnergyAccumulator,
    hbm_session: nv_rs_core::gpu::hbm_clock::HbmSession,
    hbm_write_tracker: nv_rs_core::gpu::hbm_clock::HbmWriteTracker,
    live_volt_uv: Option<u32>,
    applied_gpc_ndiv: u16,
    pending_volt_drop_uv: Option<u32>,
}

/// Matches nv_rs_hwmon_worker_channel. Both FFI calls take only scalars and
/// validate the session and one-shot ID under the adapter's slot lock.
#[cfg(not(nv_rs_edu_guest))]
#[derive(Clone, Copy)]
#[repr(u32)]
enum HwmonChannel {
    Hbm,
    Power,
    Die,
    Hotspot,
    MaxAlarm,
    PcieSlot,
    PcieExt,
}

#[cfg(not(nv_rs_edu_guest))]
impl HwmonChannel {
    fn publish(self, gpu_id: u32, id: u64, acquired_ns: u64, sample: Option<impl Into<i64>>) {
        if id != 0 {
            nv_rs_hwmon_worker_update(gpu_id, self, id, acquired_ns, sample.is_some(), sample.map_or(0, Into::into));
        }
    }

    fn pcie(rail: nv_rs_core::gpu::gv100_pmu_tables::PcieInputRail) -> Self {
        use nv_rs_core::gpu::gv100_pmu_tables::PcieInputRail;
        match rail {
            PcieInputRail::Slot => Self::PcieSlot,
            PcieInputRail::External => Self::PcieExt,
        }
    }
}

/// Samples the VBIOS GPU_AVG channel (TSENSE provider 5) for hwmon at the existing
/// telemetry refresh. RM facts and thermal policy retain their own inputs.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_hwmon_die_temperature(regs: &mut LockedGpuRegisters, gpu_id: u32) {
    use nv_rs_core::gpu::{
        hwmon_telemetry::fxp24_8_to_millic,
        thermal_power::gv100_tsense,
    };

    let acquisition = nv_rs_hwmon_worker_begin(gpu_id, HwmonChannel::Die);
    if acquisition == 0 {
        return;
    }
    let acquired_ns = crate::clock::LinuxClock.monotonic_ns();
    let temp_mc = gv100_tsense(5, |offset| regs.read32(offset).ok())
        .map(|temp| fxp24_8_to_millic(temp.0));
    HwmonChannel::Die.publish(gpu_id, acquisition, acquired_ns, temp_mc);
}

/// Sample GPU_MAX and the threshold-matched comparator on the existing worker tick.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_gv100_thermal_status(regs: &mut LockedGpuRegisters, gpu_id: u32, live: bool) {
    use nv_rs_core::{
        gpu::{hwmon_telemetry::fxp24_8_to_millic, thermal_power::gv100_tsense},
        rmapi::nvml_ctrl::{is_qualified_pcie_gv100, gv100_thermal1_alarm},
    };

    let live = match regs.device_id() {
        Ok(device) if is_qualified_pcie_gv100(device) => live && !regs.suspending(),
        Ok(_) => return,
        Err(_) => false,
    };
    // Unlike the hwmon-only die sample, GPU_MAX also feeds RM without hwmon
    // admission. Date this acquisition separately, including on a late PMU halt.
    let hotspot_id = nv_rs_hwmon_worker_begin(gpu_id, HwmonChannel::Hotspot);
    let alarm_id = nv_rs_hwmon_worker_begin(gpu_id, HwmonChannel::MaxAlarm);
    let acquired_ns = crate::clock::LinuxClock.monotonic_ns();
    // Provider 6 already includes hardware calibration. The ROM channel is identity-scaled.
    let hotspot = live.then(|| gv100_tsense(6, |offset| regs.read32(offset).ok())).flatten();
    crate::rmapi_node::set_live_gv100_hotspot(gpu_id, acquired_ns, hotspot);
    let alarm = (live && alarm_id != 0)
        .then(|| gv100_thermal1_alarm(|offset| regs.read32(offset as u32).ok()))
        .flatten();
    HwmonChannel::Hotspot.publish(
        gpu_id, hotspot_id, acquired_ns, hotspot.map(|temp| fxp24_8_to_millic(temp.0)),
    );
    HwmonChannel::MaxAlarm.publish(gpu_id, alarm_id, acquired_ns, alarm);
}

/// Reads and publishes the temperature of the HBM2. stock divergence SD-230: from the CPU.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_hbm_temperature(regs: &mut LockedGpuRegisters, gpu_id: u32) -> Option<u8> {
    use nv_rs_core::gpu::hbm_temperature as hbm;
    // SAFETY: a busy wait of a few microseconds in process context.
    let celsius = hbm::hottest_stack(regs, || unsafe { nv_rs_os_busy_us(hbm::READ_PAUSE_US) });
    crate::rmapi_node::set_live_hbm_celsius(gpu_id, celsius);
    celsius
}

/// Mirror the same acquisition to hwmon at startup and during each tick.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_hwmon_hbm_temperature(regs: &mut LockedGpuRegisters, gpu_id: u32) -> Option<u8> {
    let acquisition = nv_rs_hwmon_worker_begin(gpu_id, HwmonChannel::Hbm);
    // Date the oldest part of the complete reading, before touching the first stack.
    let acquired_ns = if acquisition == 0 {
        0
    } else {
        crate::clock::LinuxClock.monotonic_ns()
    };
    let celsius = runtime_hbm_temperature(regs, gpu_id);
    HwmonChannel::Hbm.publish(gpu_id, acquisition, acquired_ns, celsius);
    celsius
}

/// Reads HBM2 temperature once per tick (normally 200 ms, and 50 ms during a power downstep)
/// and applies the memory power limit while active (stock divergence SD-231).
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_hbm_temp_and_limit(
    io: &mut PmuIo<'_, '_>,
    gpu_id: u32,
    limit_mw: u32,
    power_mw: Option<u32>,
    active: bool,
) -> u32 {
    let celsius = runtime_hwmon_hbm_temperature(io.registers, gpu_id);
    if !active {
        return limit_mw;
    }
    field!(io, memory_power_limit).tick(limit_mw, power_mw, celsius)
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_init_tick_aux(
    io: &mut PmuIo<'_, '_>,
    ina3221_loc: Option<(u32, u8)>,
    vbios_vf: Option<nv_rs_core::gpu::gv100_pmu_tables::Gv100VbiosVfProfile>,
    xve_id: u32,
    applied_gpc_ndiv: u16,
    live_volt_uv: Option<u32>,
    goes_on: bool,
) {
    let precharged = goes_on && io.registers.device_id().is_ok_and(|id| runtime_hbm_precharge(io, id));
    // A fault during the first clock raise must be visible to the first tick.
    let history = init_hbm_ecc(field!(io, hbm_ecc));
    poll_and_publish_ecc(io.registers, history, true);
    let (hbm_session, hbm_write_tracker) =
        runtime_hbm_startup(io.registers, goes_on, precharged);
    // SAFETY: io holds the live PCI token for this worker.
    let init_gpu_id = unsafe { nv_rs_pci_gpu_id(io.registers.pci_token()) };
    if goes_on {
        runtime_clock_notice(io, init_gpu_id, hbm_session.current_khz, true);
    }
    let init_power_mw = ina3221_loc
        .and_then(|(port, addr)| runtime_ina3221_poll(io.registers, port, addr))
        .or_else(|| pmu_power_read(io));
    let live_volt_uv = live_volt_uv.filter(|_| !field!(io, transport).has_failed());
    let init_power_ns = crate::clock::LinuxClock.monotonic_ns();
    runtime_hwmon_die_temperature(io.registers, init_gpu_id);
    let halted = field!(io, transport).is_falcon_halted();
    runtime_gv100_thermal_status(io.registers, init_gpu_id, !halted);
    // SAFETY: Startup holds the RM API lock before parking, and io retains the live PCI handle.
    unsafe {
        crate::rmapi_node::update_live_telemetry(
            io.registers.pci_token(),
            hbm_session.current_khz,
            None,
            init_power_mw.map(Into::into),
            live_volt_uv,
            true,
        );
    }
    runtime_hwmon_hbm_temperature(io.registers, init_gpu_id);
    let default_pl_mw =
        crate::rmapi_node::gpu_default_power_limit_mw(init_gpu_id, [0x140, 0, 0], xve_id);
    let live_mclk_khz = hbm_session.current_khz;
    let last_req_gpc = effective_v100_p0_gpc_ndiv(io.registers.pci_token(), vbios_vf);
    let saved_idle_pcie_gen = io.registers.retained_idle_pcie_gen();
    // Stock's sum is 0 after GPU init (stock divergence SD-136); ours starts with the governor.
    crate::rmapi_node::reset_live_power_cap_time(init_gpu_id);
    // Integrated energy resets to 0 on a new runtime worker (stock divergence SD-3278).
    crate::rmapi_node::reset_live_energy_mj(init_gpu_id);
    let aux = field!(io, tick_aux).write(TickAux {
        tick_pace: nv_rs_core::gpu::thermal_power::TickPace::default(),
        busy_watch: pmu_pmgr::BusyWatch::default(),
        idle_wake_watch: pmu_pmgr::IdleWakeWatch::default(),
        idle_poll_deadline_ns: 0,
        wake_pending: false,
        wake_fallback_cap: u16::MAX,
        pending_idle_volt_ndiv: 0,
        last_target_gpc: applied_gpc_ndiv,
        last_req_gpc,
        pending_idle_volt_uv: 0,
        live_mclk_khz,
        seen_instability_epoch: crate::rmapi_node::hbm_instability_epoch(init_gpu_id),
        last_activity_epoch: crate::rmapi_node::gpu_activity_epoch(init_gpu_id),
        last_hbm_activity_epoch: crate::rmapi_node::gpu_activity_epoch(init_gpu_id),
        last_clock_lock_epoch: crate::rmapi_node::gpu_locked_gpc_clocks(init_gpu_id).1,
        last_hw_util: None,
        hbm_deferred: nv_rs_core::gpu::hbm_clock::HbmDeferredStep::new(),
        saved_idle_pcie_gen,
        idle_gov: pmu_pmgr::IdlePstateGovernor::new(),
        power_cap_gov: nv_rs_core::gpu::thermal_power::PowerCapGovernor::new(
            default_pl_mw,
            74,
            applied_gpc_ndiv,
        ),
        energy: nv_rs_core::gpu::thermal_power::EnergyAccumulator::new(
            init_power_ns, init_power_mw,
        ),
        hbm_session,
        hbm_write_tracker,
        live_volt_uv,
        applied_gpc_ndiv,
        pending_volt_drop_uv: None,
    });
    // Seed the floor after startup's first power read if no sensor watches input limits (SD-186).
    seed_power_cap_gov(io, ina3221_loc.is_some(), &mut aux.power_cap_gov, applied_gpc_ndiv);
    // Fill missing baselines without absorbing errors seen during the clock raise.
    poll_and_publish_ecc(io.registers, history, true);
}

#[cfg(not(nv_rs_edu_guest))]
struct RuntimeP0State {
    baseline: Option<nv_rs_core::gpu::gv100_p0_boost::SavedP0State>,
    touched: bool,
    boost_dirty: bool,
    pending_pmu_volt: Option<crate::gpu::PendingPmuVoltRestore>,
    pmu_volt_loaded: bool,
    /// This start sent a voltage and did not measure the raise.
    start_volt_missed: bool,
    /// How often `retry_startup_volt` may still try the voltage raise of this start. Above 0 only if this start sent
    /// a voltage and did not measure the raise. `pending_pmu_volt` does not show that: it can come from an earlier open.
    start_volt_tries: u8,
    start_volt_pacing: pmu_volt::VoltAskPacing,
    restore: Option<nv_rs_core::gpu::gv100_p0_boost::SavedP0State>,
    clamp_notice: nv_rs_core::gpu::gv100_p0_boost::P0GpcClampNotice,
    /// The curve of this card, if a clock above the automatic one counts it (SD-5031).
    card: Option<CardRail>,
    /// The clock that the start asks for.
    start_ndiv: u16,
    /// The request that the log named when it said that the curve is not used; 0: none.
    no_curve_said: u16,
    /// The highest GPC NDIV that this start writes: the VBIOS boost clock while neither the curve of the die nor
    /// `v100_p0_volt_uv` gives the rail, else `u16::MAX` (`no_curve_gpc_limit`, stock divergence SD-5479).
    gpc_limit: u16,
}

#[cfg(not(nv_rs_edu_guest))]
impl RuntimeP0State {
    fn restore_with_baseline(
        saved: nv_rs_core::gpu::gv100_p0_boost::SavedP0State,
        baseline: Option<nv_rs_core::gpu::gv100_p0_boost::SavedP0State>,
    ) -> nv_rs_core::gpu::gv100_p0_boost::SavedP0State {
        match baseline {
            Some(base) => saved.with_baseline(base),
            None => saved,
        }
    }

    /// Keep a first unconfirmed boost under the thermal guard and retry the request on a later tick.
    fn boost_failed(
        &mut self,
        regs: &mut LockedGpuRegisters,
        attempted: Option<nv_rs_core::gpu::gv100_p0_boost::SavedP0State>,
    ) {
        self.boost_dirty = true;
        if self.restore.is_none() && let Some(saved) = attempted {
            self.restore = Some(Self::restore_with_baseline(saved, self.baseline));
        }
        if let Some(ref mut saved) = self.restore {
            saved.sync_after_failed_boost(regs);
        }
    }

    /// The one deadline of a tick for all its PMU waits, if the start missed its voltage raise (stock divergence
    /// SD-47): the late raise, each voltage step that it then allows, and the power reading.
    fn tick_budget(&self) -> Option<level_guard::Budget> {
        self.start_volt_missed
            .then(|| level_guard::Budget::lasting(crate::clock::LinuxClock.monotonic_ns(), TICK_PMU_US))
    }
}

/// The second step of the voltage of the start (SD-5031). The PMU reads the speed fuse only after it got the
/// power groups, which go out after the first voltage. For a clock above the automatic one whose curve asks for
/// more than the first step set, raises the rail before the first write of that clock.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_startup_card_rail(
    io: &mut PmuIo<'_, '_>,
    st: &mut RuntimeP0State,
    live_volt_uv: &mut Option<u32>,
) {
    let Some((vbios_vmin, vbios_vmax)) = *field!(io, vbios_volt_bounds) else {
        return;
    };
    let ndiv = cap_ndiv_for_pmu_volt_ceiling(
        st.start_ndiv,
        0,
        vbios_vmax,
        nv_rs_core::gpu::gv100_p0_boost::BOOT_VOLT_MAX_GPC_NDIV,
        st.card.as_ref(),
    );
    if cap_on_rail(io.registers, st.card.as_ref(), ndiv, st.pmu_volt_loaded, *live_volt_uv, st.gpc_limit) == ndiv {
        return;
    }
    let parts_ptr: *mut Parts<'_> = io.parts;
    let _ = runtime_pmu_volt_ensure_for_ndiv(
        io.registers,
        parts_ptr,
        (u64::from(vbios_vmin) << 32) | u64::from(vbios_vmax),
        u64::from(ndiv),
        &mut st.pending_pmu_volt,
        live_volt_uv,
        st.card.as_ref(),
    );
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_startup_pmu_volt_and_pmgr(
    io: &mut PmuIo<'_, '_>,
    startup_volt_uv: u32,
    has_ina3221: bool,
    st: &mut RuntimeP0State,
    runtime_result: &mut Result<(), crate::bar1_bringup::RuntimeHoldError>,
) -> (bool, Option<u32>) {
    let (raised, mut live_volt_uv) = if startup_volt_uv != 0
        && st.baseline.is_some()
        && io.registers.reserve_gv100_recovery_slot()
    {
        if let Some(retained) = io.registers.retained_gv100_p0() {
            st.baseline = Some(retained);
            st.touched = true;
            st.boost_dirty = true;
        }
        if st.pending_pmu_volt.is_none() {
            st.pending_pmu_volt = io.registers.retained_gv100_pmu_volt();
        }
        let saved_target_uv = st.pending_pmu_volt.map(|p| p.target_uv)
            .or_else(|| st.baseline.and_then(|b| nv_rs_core::gpu::gv100_p0_boost::vid_pwm_to_rail_uv(b.vid_pwm0, b.vid_pwm1)));
        let fresh_baseline = st.baseline.as_ref().filter(|_| st.pending_pmu_volt.is_none());
        let outcome = runtime_pmu_volt_init_and_scale(io, startup_volt_uv, saved_target_uv, fresh_baseline);
        st.pmu_volt_loaded = outcome.loaded;
        if outcome.volt_ambig_or_changed {
            let target_uv = saved_target_uv.unwrap_or(outcome.orig_uv);
            let next_cur_uv = st.pending_pmu_volt.map_or(outcome.rollback_uv, |prev| {
                outcome.rollback_uv.max(prev.cur_uv)
            });
            let pending = crate::gpu::PendingPmuVoltRestore {
                cur_uv: next_cur_uv,
                target_uv,
            };
            st.pending_pmu_volt = Some(pending);
            io.registers.retain_gv100_pmu_volt(pending);
            if !outcome.raised {
                st.start_volt_missed = true;
                st.start_volt_tries = START_VOLT_TRIES;
            }
        } else if !st.touched && st.pending_pmu_volt.is_none() {
            io.registers.release_clean_gv100_recovery_slot();
        }
        (outcome.raised, outcome.verified_uv)
    } else {
        // Nothing was asked of the PMU: hwmon shows what the rail PWM is set to.
        (false, None)
    };
    // Before the optional power groups: their polls take seconds, and their failure must not cost the fan.
    let fan_ok = runtime_pmu_fan_start(io);
    let mut power = None;
    // SAFETY: the parameter getter takes no arguments and only reads a flag.
    if fan_ok && runtime_result.is_ok() && (unsafe { nv_rs_v100_pmu_power() } || !has_ina3221) {
        power = runtime_pmu_power_upload_groups(io);
    }
    let groups_clean = power.is_some() && *field!(io, replies_clean);
    log_card_rail(io, &mut st.card, groups_clean);
    // A fixed voltage is the user's pair of clock and rail (SD-5031).
    // SAFETY: the getter takes no arguments and only reads a load-time module parameter.
    if unsafe { nv_rs_v100_p0_volt_uv() } != 0 {
        st.card = None;
    }
    // Stock divergence SD-5479: with the curve of the die, no limit at the VBIOS boost clock.
    if st.card.is_some() {
        st.gpc_limit = u16::MAX;
    }
    if raised && fan_ok && runtime_result.is_ok() && pmu_fan_startup_pmu_alive(io) {
        runtime_startup_card_rail(io, st, &mut live_volt_uv);
    }
    // Stock divergence SD-219: the no-raise VOLT, CLK and PERF startup steps are opt-in.
    // SAFETY: the parameter getter takes no arguments and only reads a module flag.
    if power.is_some() && unsafe { nv_rs_v100_power_balance() } {
        runtime_pmu_volt_load_for_power(io);
        runtime_pmu_clk_load_groups(io);
        runtime_pmu_perf_load(io, groups_clean);
    }
    // stock divergence SD-135: the fan close stages its groups from the image again.
    if field!(io, fan).is_none() {
        drop(field!(io, pmu_vbios).take());
    }
    if let Some((mask, count, done)) = power {
        runtime_pmu_power_poll_status(io, mask, count, done);
    }
    if runtime_result.is_ok() && (!fan_ok || !pmu_fan_startup_pmu_alive(io)) {
        *runtime_result = Err(crate::bar1_bringup::RuntimeHoldError::Startup(-5));
        // No boost will mark it: if the voltage stays up, the next open needs the PWM from before.
        st.touched |= st.pending_pmu_volt.is_some();
    }
    (raised, live_volt_uv)
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_prepare_ce_and_video(
    io: &mut PmuIo<'_, '_>,
    nvlink_ready: bool,
    skip_nvdec: bool,
    hbm_verified: bool,
    fan_alive: bool,
    runtime_result: &mut Result<(), crate::bar1_bringup::RuntimeHoldError>,
) -> bool {
    // No client can use the GPU before this check. The video and NVLink processors run by then, as after a
    // failed fan start: they load from the memory that the PMU and the graphics engine already use.
    if runtime_result.is_ok() && (!hbm_verified || !fan_alive) {
        *runtime_result = Err(crate::bar1_bringup::RuntimeHoldError::Startup(-5));
    }
    // A failed start leaves the existing teardown to restore the saved clocks.
    if runtime_result.is_err() {
        return false;
    }
    if nvlink_ready {
        // Program the bring-up PCE2LCE map (record [0], as stock does
        // before NVLink training has found a peer). Training selects
        // the topology entry and rebonds with the CEs held in reset.
        let topo = &nv_rs_core::gpu::nvlink_gv100::GV100_PCE2LCE_TOPOLOGY_TABLE
            [nv_rs_core::gpu::nvlink_gv100::GV100_TOPO_BRINGUP_IDX];
        // Hold the CEs in reset if the map changes: a GPU handed over
        // warm from stock nvidia.ko has PCE 8 unassigned, and it only
        // joins LCE 3 if bonded while its CE is in reset (#134).
        if !apply_gv100_ce_pce2lce_setup(io.registers, topo, runtime_result, |us| unsafe {
            nv_rs_os_busy_us(us)
        }) {
            // Do not enter runtime hold with CE0..CE8 left disabled;
            // fall through to normal teardown so clocks/SEC2 unwind.
            return false;
        }
    } else if unsafe { nv_rs_nvlink_enabled() }
        && !nv_rs_core::gpu::nvlink_gv100::nvlink_is_fused_off(io.registers)
    {
        // Clear any prebonded entry-4 map when NVLink boot did not
        // succeed so LCE0/LCE1 keep valid PCE mappings.
        if nv_rs_core::gpu::nvlink_gv100::restore_gv100_ce_pce2lce_default(io.registers, |us| {
            // SAFETY: `nv_rs_os_busy_us` busy-waits the requested microseconds.
            unsafe { nv_rs_os_busy_us(us) }
        })
        .is_err()
        {
            *runtime_result = Err(crate::bar1_bringup::RuntimeHoldError::Startup(-5));
            return false;
        }
    }
    // Boot ACR-authenticated LS video/security Falcons (NVDEC/NVENC/SEC2).
    let video_mask = runtime_video_mask(io.parts.records, skip_nvdec);
    if let Ok(vrep) =
        nv_rs_core::gpu::video_falcon::boot_selected_video_engines(io.registers, video_mask)
    {
        io.parts.notes.note(0x5649_0001, vrep.ready_mask);
    }
    true
}

/// Runs a script of the PMU's sequencer (`RM_PMU_UNIT_SEQ`) and waits for its end, which stock does
/// in another way (stock divergence SD-193). `variable_bytes` is the size of the script's variables,
/// which the PMU clears first.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn run_pmu_sequence(io: &mut PmuIo<'_, '_>, words: &[u32], variable_bytes: u8) -> bool {
    let bytes = words.len() * 4;
    let Ok(size) = u8::try_from(bytes) else {
        return false;
    };
    // SAFETY: `io.registers` holds the locked live PCI handle for this GPU.
    let gpu_id = unsafe { nv_rs_pci_gpu_id(io.registers.pci_token()) };
    if pmu_acquire_fixed_surface(io, gpu_id, pmu_fbq::FixedSurface::SeqScript) != 0 {
        return false;
    }
    let stored = io.surface_at(0x0020_6f60, bytes).and_then(|at| {
        io.bar2_bytes(at, bytes, |i| (words[i >> 2] >> ((i & 3) * 8)) as u8)
    });
    if stored.is_err() {
        return false;
    }
    let mut rpc = [0u8; 0x20];
    rpc[1] = 0x02; // RM_PMU_UNIT_SEQ
    rpc[0x18] = size;
    rpc[0x1c] = variable_bytes;
    let (outcome, failed) = {
        let transport = field!(io, transport);
        let outcome = transport.execute_with_scratch_outcome(
            io,
            pmu_fbq::Queue::Low,
            &mut rpc,
            0,
            Some(pmu_fbq::FixedSurface::SeqScript),
        );
        (outcome, transport.has_failed())
    };
    pmu_finish_rpc_status(io, gpu_id, outcome.status) == 0
        && !failed
        && outcome.has_clean_caller_reply()
        && rpc[0x10] == 0
        && nv_rs_core::le::idx::u32(&rpc, 0x14) == 0
}

/// stock divergence SD-5459. Keep the live ECC history intact. Reject partial snapshots.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn v100_dbi_ecc_clean(regs: &mut LockedGpuRegisters) -> bool {
    let snap = nv_rs_core::gpu::hbm_clock::poll_gv100_fbpa_ecc(regs);
    snap.valid_subp_mask == u32::MAX && snap.total_sbe == 0 && snap.total_dbe == 0
}

// SD-5459. The immutable selector matches one BDF per module load. Claim
// it before runtime_init_tick_aux can start or restore an HBM clock.
#[cfg(not(nv_rs_edu_guest))]
struct DbiAttempt<'a> {
    state: &'a core::sync::atomic::AtomicU8,
    next: u8,
}

#[cfg(not(nv_rs_edu_guest))]
impl<'a> DbiAttempt<'a> {
    const UNUSED: u8 = 0;
    const BUSY: u8 = 1;
    const VERIFIED: u8 = 2;
    const PREFLIGHT_FAILED: u8 = 3;
    const UNCONFIRMED: u8 = 4;

    fn claim(state: &'a core::sync::atomic::AtomicU8, ndiv: impl FnOnce() -> u8) -> Result<Self, u32> {
        use core::sync::atomic::Ordering;
        let next = state.load(Ordering::Acquire);
        // In particular, a failed submission must stop even a changed
        // clock request before a new HbmSession can touch the PLL.
        if !matches!(next, Self::UNUSED | Self::VERIFIED)
            || state.compare_exchange(next, Self::BUSY, Ordering::AcqRel, Ordering::Acquire).is_err()
        {
            return Err(2);
        }
        let claim = Self { state, next };
        if ndiv() != 0 {
            return Err(1);
        }
        Ok(claim)
    }

    fn run(
        mut self,
        submitted: &mut bool,
        attempt: impl FnOnce(bool, &mut bool) -> Result<(), u32>,
    ) -> Result<(), u32> {
        let verify_only = self.next == Self::VERIFIED;
        // On re-entry a previous submission is already in effect.
        *submitted = verify_only;
        let result = attempt(verify_only, submitted);
        self.next = match result {
            Ok(()) => Self::VERIFIED,
            Err(_) if *submitted => Self::UNCONFIRMED,
            Err(_) => Self::PREFLIGHT_FAILED,
        };
        result
    }
}

#[cfg(not(nv_rs_edu_guest))]
impl Drop for DbiAttempt<'_> {
    fn drop(&mut self) {
        // A skipped trial (e.g. CE setup failed) leaves the old state intact.
        self.state.store(self.next, core::sync::atomic::Ordering::Release);
    }
}

#[cfg(all(test, not(nv_rs_edu_guest)))]
#[test]
fn v100_dbi_reopen_verifies_without_resubmitting_and_latches_failures() {
    use core::sync::atomic::AtomicU8;
    let state = AtomicU8::new(DbiAttempt::UNUSED);
    let claim = || DbiAttempt::claim(&state, || 0).unwrap();
    let first = claim();
    assert!(DbiAttempt::claim(&state, || panic!()).is_err());
    drop(first);
    let mut submitted = false;
    for expected in [false, true, true] {
        claim().run(&mut submitted, |verify, sent| {
            assert_eq!(verify, expected);
            assert_eq!(*sent, expected);
            *sent = true;
            Ok(())
        }).unwrap();
    }
    assert_eq!(claim().run(&mut submitted, |_, _| Err(5)), Err(5));
    assert!(submitted);
    assert!(DbiAttempt::claim(&state, || panic!()).is_err());

    for sent in [false, true] {
        let state = AtomicU8::new(DbiAttempt::UNUSED);
        let trial = DbiAttempt::claim(&state, || 0).unwrap();
        assert_eq!(trial.run(&mut submitted, |_, flag| {
            *flag = sent;
            Err(0x9a0300)
        }), Err(0x9a0300));
        assert_eq!(submitted, sent);
        for ndiv in [0, 65] {
            let mut read = false;
            let retry = DbiAttempt::claim(&state, || {
                read = true;
                ndiv
            });
            assert!(matches!(retry, Err(2)));
            assert!(!read);
        }
    }
}

// SD-5459. Once submitted, even a clean PMU reply needs good readbacks
// and a clean ECC snapshot before teardown can safely restore the clock.
#[cfg(not(nv_rs_edu_guest))]
fn v100_dbi_startup(
    ce_ready: bool,
    runtime_result: &mut Result<(), RuntimeHoldError>,
    attempt: impl FnOnce(&mut bool) -> Result<(), u32>,
    refuse_clock_writes: impl FnOnce(),
) -> bool {
    if !ce_ready {
        return false;
    }
    let mut submitted = false;
    if attempt(&mut submitted).is_err() {
        if submitted {
            refuse_clock_writes();
        }
        *runtime_result = Err(RuntimeHoldError::Startup(-5));
        return false;
    }
    true
}

#[cfg(all(test, not(nv_rs_edu_guest)))]
#[test]
fn v100_dbi_startup_preserves_ce_errors_and_inhibits_only_after_submission() {
    let mut result = Err(RuntimeHoldError::Startup(-22));
    assert!(!v100_dbi_startup(false, &mut result, |_| panic!(), || panic!()));
    assert!(matches!(result, Err(RuntimeHoldError::Startup(-22))));

    // Preflight and postflight can fail at the very same register.
    for (submitted, outcome) in [
        (false, Ok(())), (true, Ok(())),
        (false, Err(1)), (false, Err(2)), (false, Err(3)), (false, Err(0x9a0300)),
        (true, Err(4)), (true, Err(0x9a0300)), (true, Err(5)),
    ] {
        let mut result = Ok(());
        let mut inhibited = false;
        let ready = v100_dbi_startup(
            true,
            &mut result,
            |sent| {
                *sent = submitted;
                outcome
            },
            || inhibited = true,
        );
        assert_eq!(ready, outcome.is_ok());
        assert_eq!(inhibited, submitted && outcome.is_err());
        assert!(matches!(
            (result, outcome),
            (Ok(()), Ok(())) | (Err(RuntimeHoldError::Startup(-5)), Err(_))
        ));
    }
}

/// stock divergence SD-5459. Before client access, submit at most once per module load.
/// A failed PMU transaction may have partially applied. Never retry it, and refuse later clock writes.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn v100_dbi_workaround(
    io: &mut PmuIo<'_, '_>,
    main_ctx_size: u64,
    verify_only: bool,
    submitted: &mut bool,
) -> Result<(), u32> {
    use nv_rs_core::gpu::hbm_precharge as rp;
    let pci = io.registers.pci_token();
    if io.parts.computed.usable != 16 << 30 || main_ctx_size != 0x111800
        || effective_v100_hbm_ndiv(pci).ndiv != 0 {
        return Err(1);
    }
    // The live coefficient on every enabled FBPA, not the configured request, must be stock.
    // An earlier load may have raised the clock. An unreadable or disagreeing survey refuses too.
    let live = nv_rs_core::gpu::hbm_clock::survey_gv100_hbm_checked(io.registers).map_err(|_| 6u32)?;
    if live.ndiv() != nv_rs_core::gpu::hbm_clock::STOCK_V100_NDIV {
        return Err(6);
    }
    // VBIOS board configuration signatures (ROM offsets 0x8f41 and
    // 0x8ef3). Check whole words without inferring individual fields.
    // NV_PFB_FBPA_ECC_CONTROL bit 0 must still report ECC enabled.
    for (reg, mask, expected) in [
        (0x9a0200, u32::MAX, 0x06901800), (0x9a0204, u32::MAX, 0x02669000),
        (0x9a050c, 1, 1),
    ] {
        if !io.registers.read32(reg).is_ok_and(|v|
            !nv_rs_core::gpu::bar0_poll::is_pri_fault_word(v) && v & mask == expected) {
            return Err(reg);
        }
    }
    if !io.registers.read32(rp::FBPA_CONFIG0).is_ok_and(|v| rp::precharge_confirmed(true, v)) {
        return Err(rp::FBPA_CONFIG0);
    }
    for after in [false, true] {
        if verify_only && !after {
            continue;
        }
        for (reg, expected) in [
            (rp::V100_MR, if after { 0 } else { 3 }),
            (rp::V100_FBIO, if after { 0 } else { 0x101 }),
            (0x9a0390, 0x00c00529), (0x9a0394, 0x2098),
        ] {
            if io.registers.read32(reg).ok() != Some(expected) {
                return Err(reg);
            }
        }
        if !v100_dbi_ecc_clean(io.registers) {
            return Err(if after { 5 } else { 3 });
        }
        if !after {
            io.parts.notes.note(0x4442_4900, 1);
            *submitted = true;
            if !run_pmu_sequence(io, &rp::V100_DBI_SEQUENCE, rp::PRECHARGE_VARIABLE_BYTES) {
                return Err(4);
            }
        }
    }
    io.parts.notes.note(0x4442_4901, 1);
    Ok(())
}

/// Raises the precharge time of the HBM2 to stock's 20 clocks on the 16 GB Tesla V100 boards
/// (`_nv045929rm`), before a client uses the memory. As in stock a failure does not end the start.
/// Returns whether the memory clock may be changed: the time needs no change, or the PMU answered
/// with success and the time reads back.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_hbm_precharge(io: &mut PmuIo<'_, '_>, device_id: u16) -> bool {
    use nv_rs_core::gpu::hbm_precharge as rp;
    if !rp::stock_sets_precharge(device_id) {
        return true;
    }
    let config0 = io.registers.read32(rp::FBPA_CONFIG0).unwrap_or(u32::MAX);
    if !rp::needs_stock_precharge(config0) {
        return rp::precharge_confirmed(true, config0);
    }
    let done = run_pmu_sequence(io, &rp::PRECHARGE_SEQUENCE, rp::PRECHARGE_VARIABLE_BYTES);
    let after = io.registers.read32(rp::FBPA_CONFIG0).unwrap_or(u32::MAX);
    io.parts.notes.note(NOTE_HBM_PRECHARGE, after);
    if !done {
        io.parts.notes.note(NOTE_HBM_PRECHARGE_FAILED, config0);
    }
    rp::precharge_confirmed(done, after)
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_hshub_update(
    regs: &mut LockedGpuRegisters,
    parts_ptr: *mut Parts<'_>,
    c0: u32,
    c1: u32,
    c2: u32,
) -> bool {
    use nv_rs_core::gpu::{legacy_hal::readable_u32, nvlink_gv100 as nvl};

    // 0) Program `NV_PFB_FBHUB_PCIE_FLUSH_SYSMEM_ADDR (0x100c10)`
    // (`_nv041625rm`), HSHUB/FBHUB CG prod (`0x1facb0`, `0x100c98`),
    // and sync HSHUB MMU from FBHUB MMU (`_nv045984rm`).
    for (src, dst) in [
        (0x0010_0c80u32, 0x001f_ac80u32),
        (0x0010_0cc4u32, 0x001f_acc4u32),
        (0x0010_0cc8u32, 0x001f_acc8u32),
        (0x0010_0cccu32, 0x001f_acccu32),
    ] {
        if let Ok(v) = regs.read32(src) {
            let _ = regs.write32(dst, v);
        }
    }
    let _ = regs.write32(0x001f_acb0, 0x0000_4242);
    let _ = regs.write32(0x001f_acb4, 0x0000_0000);
    let _ = regs.write32(0x0010_0c98, 0x0000_4242);
    let _ = regs.write32(0x0010_0c9c, 0x0000_0000);

    let Ok(cur_ltcs) = regs.read32(nvl::FBHUB_NUM_ACTIVE_LTCS) else {
        return false;
    };
    let Ok(cur_ltcs2) = regs.read32(nvl::FBHUB_NUM_ACTIVE_LTCS2) else {
        return false;
    };
    if !readable_u32(cur_ltcs) || !readable_u32(cur_ltcs2) {
        return false;
    }
    let new_ltcs = (cur_ltcs & !nvl::USE_NVLINK_PEER_MASK) | nvl::use_nvlink_peer_bits(c0);

    let mut tmp_io = PmuIo {
        registers: regs,
        // SAFETY: This worker exclusively owns the live Parts for the duration of the RPCs.
        parts: unsafe { &mut *parts_ptr },
    };
    if let Some((_, mapping)) = *field!(tmp_io, buffer) {
        if tmp_io.registers.read32(0x0010_0c10).unwrap_or(0) == 0 {
            let _ = tmp_io
                .registers
                .write32(0x0010_0c10, (mapping.address >> 8) as u32);
        }
    }
    let saved_budget = *field!(tmp_io, budget);
    *field!(tmp_io, budget) = None;

    // `_nv035876rm` -> `_nv047574rm`: program the three GV100 HSHUB routing words.
    let mut rpc = nvl::hshub_update_rpc(c0, c1, c2);
    let transport = field!(tmp_io, transport);
    let hshub_ok = matches!(transport.execute(&mut tmp_io, &mut rpc), Ok(NvStatus::OK));

    // `_nv044684rm` -> `_nv047531rm`: update FBHUB/HSHUB via the PMU sequencer.
    let words: [u32; 6] = [
        0x0002_0041, // LTCS (opcode 0x41, size=2 dwords)
        new_ltcs,
        0x0002_0042, // LTCS2 (opcode 0x42, size=2 dwords)
        cur_ltcs2,
        0x0002_0016, // EXIT (opcode 0x16, size=2 dwords)
        0,
    ];
    let seq_ok = hshub_ok && run_pmu_sequence(&mut tmp_io, &words, 0);
    if seq_ok {
        nvl::sync_gpc_mmu_num_active_ltcs(tmp_io.registers);
    }

    *field!(tmp_io, budget) = saved_budget;
    seq_ok
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_startup_p0_boost(
    registers: &mut LockedGpuRegisters,
    req_gpc: u16,
    startup_volt_supports_req: bool,
    boot_volt_cap: u16,
    st: &mut RuntimeP0State,
    p0_boost_khz: &mut Option<(u32, u32, u32)>,
) -> nv_rs_core::gpu::gv100_p0_boost::P0GpcRetune {
    let mut unconfirmed = None;
    let step = st.clamp_notice.retune_with_cap(
        req_gpc,
        startup_volt_supports_req,
        boot_volt_cap,
        0,
        false,
        |ndiv| {
            if !registers.reserve_gv100_recovery_slot() {
                return None;
            }
            if let Some(retained) = registers.retained_gv100_p0() {
                st.baseline = Some(retained);
                st.touched = true;
            } else if st.baseline.is_none() {
                st.baseline =
                    nv_rs_core::gpu::gv100_p0_boost::snapshot_gv100_p0_baseline(registers);
            }
            if st.baseline.is_none() {
                st.boost_dirty = true;
                if !st.touched && st.pending_pmu_volt.is_none() {
                    registers.release_clean_gv100_recovery_slot();
                }
                return None;
            }
            let was_p0_touched = st.touched;
            st.touched = true;
            match nv_rs_core::gpu::gv100_p0_boost::boost_gv100_p0_on_card(
                registers,
                ndiv,
                u16::MAX,
                false,
                st.card.as_ref(),
                // SAFETY: a busy wait has no memory-safety precondition.
                |us| unsafe { nv_rs_os_busy_us(us) },
            ) {
                nv_rs_core::gpu::gv100_p0_boost::P0BoostStatus::Boosted {
                    saved,
                    gpc_from_khz,
                    gpc_to_khz,
                    xbar_to_khz,
                } => {
                    if !saved.gpc_request_confirmed(registers) {
                        unconfirmed = Some(saved);
                        return None;
                    }
                    let eff_ndiv = saved.cur_gpc_ndiv;
                    st.restore = Some(RuntimeP0State::restore_with_baseline(saved, st.baseline));
                    st.boost_dirty = false;
                    *p0_boost_khz = Some((gpc_from_khz, gpc_to_khz, xbar_to_khz));
                    Some(eff_ndiv)
                }
                nv_rs_core::gpu::gv100_p0_boost::P0BoostStatus::Disabled
                | nv_rs_core::gpu::gv100_p0_boost::P0BoostStatus::NotGv100(_)
                | nv_rs_core::gpu::gv100_p0_boost::P0BoostStatus::InvalidTarget(_) => {
                    st.boost_dirty = true;
                    if !was_p0_touched && st.pending_pmu_volt.is_none() {
                        st.touched = false;
                        registers.release_clean_gv100_recovery_slot();
                    }
                    None
                }
                nv_rs_core::gpu::gv100_p0_boost::P0BoostStatus::NafllNotReady(_) => {
                    st.boost_dirty = true;
                    None
                }
            }
        },
    );
    if unconfirmed.is_some() {
        st.boost_failed(registers, unconfirmed);
    }
    step
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_hbm_startup(
    registers: &mut LockedGpuRegisters,
    goes_on: bool,
    precharged: bool,
) -> (
    nv_rs_core::gpu::hbm_clock::HbmSession,
    nv_rs_core::gpu::hbm_clock::HbmWriteTracker,
) {
    use nv_rs_core::gpu::hbm_clock::{HbmSession, HbmUnlockStatus};

    let init_hbm_snap = effective_v100_hbm_ndiv(registers.pci_token());
    let device_id = registers.device_id().ok();
    // SAFETY: the locked GPU registers provide the live PCI token.
    let gpu_id = unsafe { nv_rs_pci_gpu_id(registers.pci_token()) };
    let retained = registers.retained_gv100_hbm();
    let may_change_clock = goes_on && precharged;
    // Stock divergence SD-5492: no raise without DRAM ECC. Read once per bring-up; the ECC
    // mode only changes with a reset.
    let ecc_guards_raise = nv_rs_core::gpu::hbm_clock::dram_ecc_guards_raise(
        RegisterIo::read32(registers, nv_rs_core::gpu::hbm_clock::FBPA_ECC_CONTROL)
            .unwrap_or(u32::MAX),
    );
    // A sysfs write can race the earlier DBI admission check. Keep the
    // surveyed baseline and allow retained-state recovery, never a new target.
    // SAFETY: registers holds the live PCI token for startup.
    let dbi_selected = unsafe { nv_rs_v100_disable_dbi(registers.pci_token()) };
    let requested = if may_change_clock && ecc_guards_raise && !dbi_selected {
        init_hbm_snap.ndiv
    } else {
        0
    };
    let needs_slot = requested != 0 || (may_change_clock && retained.is_some());
    let have_slot = !needs_slot || crate::rmapi_node::reserve_hbm_instability_slot(gpu_id);
    let target = if have_slot { requested } else { 0 };
    // SAFETY: this callback runs in the runtime worker and only busy-waits.
    let delay = |us| unsafe { nv_rs_os_busy_us(us) };
    let first_target = if retained.is_some() { 0 } else { target };
    let (mut hbm_session, mut init_hbm_st) = HbmSession::begin(registers, first_target, delay);
    if let (true, Some(base)) = (may_change_clock, retained) {
        hbm_session.baseline = Some(base);
        // Restore the original coefficient before applying a new request.
        if have_slot && hbm_session.restore(registers, delay) {
            registers.set_retained_gv100_hbm(None);
            // The restore read the original clock back. If the next survey fails, it changed nothing.
            crate::rmapi_node::set_hbm_clock_unknown(gpu_id, false);
            let partitions = hbm_session.enabled_fbpa_mask;
            (hbm_session, init_hbm_st) = HbmSession::begin(registers, target, delay);
            hbm_session.baseline = Some(base);
            // The teardown restores the clock on these partitions if it cannot read the fuses.
            hbm_session.enabled_fbpa_mask = hbm_session.enabled_fbpa_mask.or(partitions);
        } else {
            if !have_slot {
                hbm_session.state = nv_rs_core::gpu::hbm_clock::HbmSessionState::ClockUnknown;
                hbm_session.current_khz = 0;
            }
            init_hbm_st = HbmUnlockStatus::FailedUnverified { from: base };
        }
    }
    let capped_stranded_raise = hbm_session.set_backoff_device_id(device_id);
    // Stock divergence SD-5492: the teardown restores a capped stranded raise only through a slot,
    // so reserve one when no request already did. Nothing is written here.
    if may_change_clock && capped_stranded_raise && !needs_slot {
        crate::rmapi_node::reserve_hbm_instability_slot(gpu_id);
    }
    if !ecc_guards_raise {
        hbm_session.refuse_raises_without_ecc();
    }
    if !may_change_clock {
        // Stock divergence SD-193. A refused start must not leave a baseline for
        // teardown to write through a slot already held by an earlier session.
        hbm_session.refuse_unconfirmed_precharge();
    }
    if let HbmUnlockStatus::Unlocked {
        from,
        to,
        lock_us,
    } = init_hbm_st
    {
        unsafe {
            nv_rs_hbm_clock_log(
                from.khz(),
                to.khz(),
                u32::from(from.ndiv()),
                u32::from(to.ndiv()),
                lock_us,
            );
        }
    } else if goes_on {
        // Every other start outcome used to be silent (#399).
        log_hbm_outcome(
            &hbm_session,
            hbm_session.start_outcome(init_hbm_st),
            init_hbm_snap.ndiv,
        );
    }
    let hbm_write_tracker = nv_rs_core::gpu::hbm_clock::HbmWriteTracker::new(init_hbm_snap);
    (hbm_session, hbm_write_tracker)
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_hbm_teardown(
    registers: &mut LockedGpuRegisters,
    hbm_session: &mut nv_rs_core::gpu::hbm_clock::HbmSession,
) {
    let teardown_gpu_id = unsafe { nv_rs_pci_gpu_id(registers.pci_token()) };
    let inherited_clock_unknown = crate::rmapi_node::hbm_clock_unknown(teardown_gpu_id);
    // With no slot, startup and live reclocking left the coefficient alone.
    let restore = hbm_session.baseline
        .filter(|_| crate::rmapi_node::has_hbm_instability_slot(teardown_gpu_id));
    let hbm_verified = if let Some(base) = restore {
        let restored = hbm_session.restore(registers, |us| unsafe { nv_rs_os_busy_us(us) });
        registers.set_retained_gv100_hbm((!restored).then_some(base));
        if !restored {
            log_hbm_outcome(
                hbm_session,
                nv_rs_core::gpu::hbm_clock::HbmOutcome::ClockUnknown,
                base.ndiv(),
            );
        }
        restored
    } else {
        registers.retained_gv100_hbm().is_none()
            && hbm_session.is_clock_verified(inherited_clock_unknown)
    };
    crate::rmapi_node::set_hbm_clock_unknown(teardown_gpu_id, !hbm_verified);
    if hbm_verified
        && crate::rmapi_node::hbm_sched_held_mask(teardown_gpu_id) != 0
        && unsafe { nv_rs_rmapi_node_trylock() } != 0
    {
        restore_hbm_pfifo_sched(registers, registers.pci_token(), teardown_gpu_id, 4);
        unsafe { nv_rs_rmapi_node_unlock() };
    }
}

/// Logs the speed fuse of this die and what its own VBIOS curve asks for at 1290 and 1530 MHz (stage 24). With
/// `ask` the PMU, which has the VFE variables, is asked for the fuse, but only if its reply to each group was complete
/// and regular (stock divergence SD-28). Otherwise the curve uses the VBIOS default.
///
/// Leaves the curve in `slot` only if it uses the fuse of this die (SD-5031).
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn log_card_rail(io: &mut PmuIo<'_, '_>, slot: &mut Option<CardRail>, ask: bool) {
    // SAFETY: the locked GPU registers provide the live PCI token.
    let gpu_id = unsafe { nv_rs_pci_gpu_id(io.registers.pci_token()) };
    let card = slot.insert(CardRail::BLANK);
    let mut blank = false;
    let known = field!(io, pmu_vbios).as_ref().and_then(|cap| {
        let vb = cap.tables()?;
        let answered = ask && pmu_ask_vfe_vars(io, gpu_id, &vb);
        card.read(&vb, |index| {
            let at = gv100_pmu_tables::vfe_var_status_at(index).filter(|_| answered)?;
            let mut row = [0u8; gv100_pmu_tables::VFE_VAR_STATUS_ROW];
            let at = io.surface_at(at, row.len()).ok()?;
            io.bar2_read_bytes(at, &mut row).ok()?;
            let fuse = gv100_pmu_tables::VfeFuse::from_row(&row)?;
            // SAFETY: the logger consumes only scalar values.
            unsafe { nv_rs_pmu_power_log(gpu_id, 25, fuse.raw, fuse.value, fuse.version) };
            // For a blank fuse the PMU may give the VBIOS default in its place.
            blank = fuse.raw == 0;
            Some(fuse.value)
        })
    });
    if known.is_some() {
        let [base, highest] = [172, 204].map(|ndiv| card.curve_uv(ndiv).unwrap_or(0));
        // SAFETY: the logger consumes only scalar values.
        unsafe { nv_rs_pmu_power_log(gpu_id, 24, card.speed.into(), base, highest) };
    }
    if known != Some(true) || blank {
        *slot = None;
    }
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn publish_vbios_limits_and_vf(
    io: &mut PmuIo<'_, '_>,
) -> Option<gv100_pmu_tables::Gv100VbiosVfProfile> {
    // Publish VBIOS PWR_POLICY TGP limits and extract SKU-specific V/F clock &
    // voltage limits only after PMU boot succeeds (and before `pmu_vbios` is
    // consumed/dropped after VOLT startup).
    let pwr_gpu_id = unsafe { nv_rs_pci_gpu_id(io.registers.pci_token()) };
    let (has_tables, vbios_limits, parsed_vf, input_limits) = field!(io, pmu_vbios)
        .as_ref()
        .and_then(|cap| {
            let vb = cap.tables()?;
            Some((
                true,
                gv100_pmu_tables::pwr_policy_tgp_limits(&vb),
                gv100_pmu_tables::extract_vbios_vf_profile(&vb),
                gv100_pmu_tables::pwr_policy_input_limits(&vb),
            ))
        })
        .unwrap_or((false, None, None, Default::default()));
    *field!(io, input_limits) = input_limits;
    *field!(io, input_limits_unknown) = !has_tables;
    *field!(io, input_limit_logged) = false;
    let memory_policy = vbios_limits.and_then(|_| {
        crate::rmapi_node::vbios_memory_power_policy(field!(io, pmu_vbios).as_ref()?.bytes())
    });
    let (min_mw, _, max_mw) = vbios_limits.unwrap_or_default();
    *field!(io, memory_power_limit) =
        nv_rs_core::gpu::thermal_power::ThermalPowerLimit::new(memory_policy, min_mw, max_mw);
    for input in input_limits.iter().filter(|input| input.is_set()) {
        // SAFETY: the logger consumes only scalar values.
        unsafe {
            nv_rs_pmu_power_log(pwr_gpu_id, 22, input.channel.into(), input.limit_mw, (!input.sampled).into());
        };
    }
    if let Some((min_mw, default_mw, max_mw)) = vbios_limits {
        crate::rmapi_node::set_gpu_vbios_power_limits(pwr_gpu_id, min_mw, default_mw, max_mw);
    } else if has_tables {
        let xve_id = io.registers.read32(0x0008_8000).unwrap_or(0);
        crate::rmapi_node::clear_gpu_vbios_power_limits(pwr_gpu_id, [0x140, 0, 0], xve_id);
    }
    parsed_vf
}

/// Out-of-line wrapper around `set_gv100_idle_clocks` so low-rail P8 clock programming
/// keeps XBAR, NVD, and SYS at or below `MIN_SAFE_GPC_NDIV` without inflating `Start::run`'s stack.
#[inline(never)]
fn runtime_apply_p8_clock(
    regs: &mut LockedGpuRegisters,
    idle_state: &mut Option<nv_rs_core::gpu::gv100_p0_boost::SavedP0State>,
    target_ndiv: u16,
) -> Option<(u16, u32)> {
    let st = idle_state.as_mut()?;
    if nv_rs_core::gpu::gv100_p0_boost::set_gv100_idle_clocks(regs, st, target_ndiv, |us| {
        // SAFETY: `nv_rs_os_busy_us` is a safe kernel busy-wait helper for microsecond PLL settle.
        unsafe { nv_rs_os_busy_us(us) }
    }) {
        Some((st.cur_gpc_ndiv, st.cur_vid_duty))
    } else {
        None
    }
}

/// Out-of-line wrapper around `boost_gv100_p0` for idle/wake transitions so the large
/// `P0BoostStatus` return value does not inflate `Start::run`'s stack frame.
#[inline(never)]
fn runtime_apply_idle_boost(
    regs: &mut LockedGpuRegisters,
    target_ndiv: u16,
    card: Option<&CardRail>,
) -> Option<(u16, u32)> {
    match nv_rs_core::gpu::gv100_p0_boost::boost_gv100_p0_on_card(
        regs,
        target_ndiv,
        u16::MAX,
        false,
        card,
        // SAFETY: a busy wait has no memory-safety precondition.
        |us| unsafe { nv_rs_os_busy_us(us) },
    ) {
        nv_rs_core::gpu::gv100_p0_boost::P0BoostStatus::Boosted { saved, .. } => {
            Some((saved.cur_gpc_ndiv, saved.cur_vid_duty))
        }
        _ => None,
    }
}

#[cfg(not(nv_rs_edu_guest))]
fn idle_pcie_pex_fallback(
    before: nv_rs_core::gpu::pcie_bif::PcieSpeed,
    after: nv_rs_core::gpu::pcie_bif::PcieSpeed,
    target: nv_rs_core::gpu::pcie_bif::PcieSpeed,
    fallback: impl FnOnce() -> Result<
        nv_rs_core::gpu::pcie_bif::PcieSpeed,
        nv_rs_abi::NvStatus,
    >,
) -> Result<
    (
        nv_rs_core::gpu::pcie_bif::PcieSpeed,
        nv_rs_core::gpu::pcie_bif::PcieSpeed,
    ),
    Option<nv_rs_core::gpu::pcie_bif::PcieSpeed>,
> {
    if after == target {
        return Ok((before, after));
    }
    match fallback() {
        Ok(observed) => Ok((before, observed)),
        // The PEX command may have moved the link before failing its status
        // read or control restore: keep `before` as the restoration target.
        Err(_) => Err(Some(before)),
    }
}

#[cfg(not(nv_rs_edu_guest))]
fn clamp_idle_pcie_target(
    target: nv_rs_core::gpu::pcie_bif::PcieSpeed,
    upstream_max: nv_rs_core::gpu::pcie_bif::PcieSpeed,
) -> nv_rs_core::gpu::pcie_bif::PcieSpeed {
    target
        .min(upstream_max)
        .min(nv_rs_core::gpu::pcie_bif::PcieSpeed::Gen3)
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) fn step_idle_pcie_speed(
    regs: &mut LockedGpuRegisters,
    target: nv_rs_core::gpu::pcie_bif::PcieSpeed,
    require_gen2_upstream: bool,
    pex_fallback: bool,
) -> Result<
    (
        nv_rs_core::gpu::pcie_bif::PcieSpeed,
        nv_rs_core::gpu::pcie_bif::PcieSpeed,
    ),
    Option<nv_rs_core::gpu::pcie_bif::PcieSpeed>,
> {
    let upstream_raw = unsafe { nv_rs_pci_upstream_max_gen(regs.pci_token()) };
    if require_gen2_upstream && upstream_raw < 2 {
        return Err(None);
    }
    let bif = nv_rs_core::gpu::pcie_bif::PcieBifState::new(
        nv_rs_core::gpu::pcie_bif::PcieSpeed::Gen3,
    );
    let upstream_max = nv_rs_core::gpu::pcie_bif::resolve_upstream_max_speed(
        upstream_raw,
        nv_rs_core::gpu::pcie_bif::PcieSpeed::Gen3,
    );
    let target = clamp_idle_pcie_target(target, upstream_max);
    let (before, after) = bif
        .transition_link_speed_with_retrain_tracked(
            regs,
            target,
            upstream_max,
            pex_fallback,
            |us| {
                // SAFETY: `nv_rs_os_busy_us` only busy-waits for `us` microseconds and
                // takes no pointer or lock contract.
                unsafe { nv_rs_os_busy_us(us) }
            },
        )
        .map_err(|(_, prior)| prior)?;
    if pex_fallback {
        // The config-mirror retrain settled away from the target; on GP102 retry
        // the same link-change command through the bounded `_nv017105` sequence
        // (same path as the active-link override in adapter_start.rs).
        return idle_pcie_pex_fallback(before, after, target, || {
            bif.force_link_speed_with_pex(regs, target, |us| {
                // SAFETY: `nv_rs_os_busy_us` only busy-waits for `us` microseconds
                // and takes no pointer or lock contract.
                unsafe { nv_rs_os_busy_us(us) }
            })
        });
    }
    Ok((before, after))
}

#[cfg(all(test, not(nv_rs_edu_guest)))]
mod idle_pcie_fallback_tests {
    use super::{clamp_idle_pcie_target, idle_pcie_pex_fallback};
    use nv_rs_core::gpu::pcie_bif::PcieSpeed;

    #[test]
    fn idle_pcie_target_is_clamped_to_upstream_and_pex_range() {
        assert_eq!(clamp_idle_pcie_target(PcieSpeed::Gen3, PcieSpeed::Gen2), PcieSpeed::Gen2);
        assert_eq!(clamp_idle_pcie_target(PcieSpeed::Gen2, PcieSpeed::Gen3), PcieSpeed::Gen2);
        assert_eq!(clamp_idle_pcie_target(PcieSpeed::Gen4, PcieSpeed::Gen4), PcieSpeed::Gen3);
    }

    #[test]
    fn pex_fallback_failure_keeps_the_prior_link_as_restoration_target() {
        // The retrain left Gen3 unchanged and the PEX attempt may have moved the
        // link to Gen1 before failing: report `before`, not the stale `after`.
        assert_eq!(
            idle_pcie_pex_fallback(PcieSpeed::Gen3, PcieSpeed::Gen3, PcieSpeed::Gen1, || {
                Err(nv_rs_abi::NvStatus(0x56))
            }),
            Err(Some(PcieSpeed::Gen3))
        );
        // A successful fallback reports the observed speed.
        assert_eq!(
            idle_pcie_pex_fallback(PcieSpeed::Gen3, PcieSpeed::Gen3, PcieSpeed::Gen1, || {
                Ok(PcieSpeed::Gen1)
            }),
            Ok((PcieSpeed::Gen3, PcieSpeed::Gen1))
        );
        // A retrain that already reached the target does not run the fallback.
        assert_eq!(
            idle_pcie_pex_fallback(PcieSpeed::Gen3, PcieSpeed::Gen1, PcieSpeed::Gen1, || {
                unreachable!()
            }),
            Ok((PcieSpeed::Gen3, PcieSpeed::Gen1))
        );
    }
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn teardown_idle_pcie_gen(
    regs: &mut LockedGpuRegisters,
    notes: &mut Notes,
    saved: &mut Option<nv_rs_core::gpu::pcie_bif::PcieSpeed>,
) {
    let Some(orig_speed) = *saved else {
        return;
    };
    for attempt in 0..3u32 {
        if attempt > 0 {
            unsafe { nv_rs_os_busy_us(10_000) };
        }
        if matches!(
            step_idle_pcie_speed(regs, orig_speed, false, false),
            Ok((_, after)) if after >= orig_speed
        ) {
            *saved = None;
            regs.clear_retained_idle_pcie_gen();
            return;
        }
    }
    // Preserve the retained target on `KernelGpu` for the next open or PCI removal retry,
    // and emit an explicit diagnostic note so the unconfirmed restore is never silent.
    regs.retain_idle_pcie_gen(orig_speed);
    notes.note(0x5043_0001, orig_speed as u32);
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn compute_startup_gpc_and_volt(
    pci: *mut c_void,
    vbios_vf: Option<nv_rs_core::gpu::gv100_pmu_tables::Gv100VbiosVfProfile>,
    override_uv: u32,
    auto_volt_enabled: bool,
    boot_volt_cap: u16,
    volt_bounds: Option<(u32, u32)>,
) -> (u16, u32) {
    // Stock divergence SD-5479: the curve of the die is read later in the start, so until the
    // runtime tick has it, a clock above 1290 MHz is not above the VBIOS boost clock of the card.
    let raw_req_gpc = effective_v100_p0_gpc_ndiv(pci, vbios_vf).min(
        nv_rs_core::gpu::gv100_p0_boost::no_curve_gpc_limit(override_uv != 0, vbios_vf.map(|vf| vf.boost_gpc_mhz)),
    );
    let Some((vbios_vmin, vbios_vmax)) = volt_bounds else { return (raw_req_gpc.min(boot_volt_cap), 0); };
    // Reduce target NDIV when a validated card-specific VBIOS voltage ceiling is below its
    // calibrated voltage requirement rather than undervolting; without a validated V/F profile,
    // stay on the boot rail cap unless an explicit `v100_p0_volt_uv` override is set.
    let req_gpc = if override_uv == 0 && auto_volt_enabled {
        if let Some(vf) = vbios_vf {
            pmu_volt::max_ndiv_for_volt_ceiling(raw_req_gpc, vf.volt_max_uv)
                .unwrap_or_else(|| raw_req_gpc.min(boot_volt_cap))
        } else {
            raw_req_gpc
        }
    } else {
        raw_req_gpc
    };
    let startup_volt_uv = if override_uv != 0 {
        runtime_rail_uv_for_ndiv((vbios_vmin, vbios_vmax), override_uv, None, req_gpc, None).unwrap_or(0)
    } else if auto_volt_enabled && req_gpc > boot_volt_cap {
        vbios_vf
            .and_then(|vf| {
                pmu_volt::required_volt_uv_for_ndiv(req_gpc, vf.volt_min_uv, vf.volt_max_uv)
            })
            .unwrap_or(0)
    } else {
        0
    };
    (req_gpc, startup_volt_uv)
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn wake_pwm_fallback_cap(
    regs: &mut LockedGpuRegisters,
    boot_volt_cap: u16,
    margin_uv: u32,
) -> Option<u16> {
    let (pwm0, pwm1) = read_vid0_pwm_pair(regs);
    nv_rs_core::gpu::gv100_p0_boost::settled_pwm_gpc_cap(pwm0, pwm1, boot_volt_cap, margin_uv)
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn active_pwm_allows_retune(
    regs: &mut LockedGpuRegisters,
    boot_volt_cap: u16,
    margin_uv: u32,
    pmu_failed: bool,
    requested: u16,
    saved_cap: &mut u16,
) -> bool {
    use nv_rs_core::gpu::gv100_p0_boost::MIN_SAFE_GPC_NDIV;
    let Some(hw_cap) = wake_pwm_fallback_cap(regs, boot_volt_cap, margin_uv)
        .or(pmu_failed.then_some(MIN_SAFE_GPC_NDIV))
    else {
        return false;
    };
    let cap = (*saved_cap).min(hw_cap);
    let allowed = requested <= cap;
    // Stock divergence SD-47: a failed transport cannot reestablish voltage authority.
    if pmu_failed || (allowed && cap <= MIN_SAFE_GPC_NDIV) {
        *saved_cap = cap;
    }
    allowed
}

#[inline(never)]
fn runtime_boost_with_pwm_cap(
    regs: &mut LockedGpuRegisters,
    target: u16,
    pwm_cap: u16,
    card: Option<&CardRail>,
) -> nv_rs_core::gpu::gv100_p0_boost::P0BoostStatus {
    use nv_rs_core::gpu::gv100_p0_boost::{boost_gv100_p0_on_card, fallback_fabric_cap};
    let fabric_cap = fallback_fabric_cap(pwm_cap);
    // Stock divergence SD-200. Callers have reserved recovery and saved the baseline.
    boost_gv100_p0_on_card(regs, target, fabric_cap, fabric_cap != u16::MAX, card, |us| {
        // SAFETY: the delay takes a scalar and has no memory-safety preconditions.
        unsafe { nv_rs_os_busy_us(us) }
    })
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn retry_pending_idle_volt_drop(
    regs: &mut LockedGpuRegisters,
    parts_ptr: *mut Parts<'_>,
    cur_gpc_ndiv: Option<u16>,
    permitted_ndiv: u16,
    idle_v: u32,
    live_volt_uv: &mut Option<u32>,
) -> bool {
    if !cur_gpc_ndiv.is_some_and(|ndiv| ndiv <= permitted_ndiv) {
        return false;
    }
    let mut pio = PmuIo {
        registers: &mut *regs,
        parts: unsafe { &mut *parts_ptr },
    };
    if field!(pio, transport).has_failed() {
        return false;
    }
    *live_volt_uv = runtime_pmu_volt_step_live(&mut pio, *live_volt_uv, idle_v);
    !live_volt_uv.is_some_and(|v| v <= idle_v) && !field!(pio, transport).has_failed()
}

#[cfg(not(nv_rs_edu_guest))]
struct HbmEccHistory {
    sbe: nv_rs_core::gpu::hbm_clock::SubpDbe,
    dbe: nv_rs_core::gpu::hbm_clock::SubpDbe,
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn init_hbm_ecc(history: &mut core::mem::MaybeUninit<HbmEccHistory>) -> &mut HbmEccHistory {
    // An unreadable seed leaves no baseline. FBPA counts fit in 33 bits.
    // hygiene-allow: black_box (prevent memset lowering of the kernel history)
    let unknown = core::hint::black_box(u64::MAX);
    history.write(HbmEccHistory { sbe: [[unknown; 2]; 16], dbe: [[unknown; 2]; 16] })
}

#[cfg(not(nv_rs_edu_guest))]
struct HbmEccPoll {
    sbe: u64,
    dbe: u64,
    risen_subps: u32,
    delta_dbe: u64,
    new_sbe: bool,
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn report_hbm_ecc_backoff(
    regs: &mut LockedGpuRegisters,
    history: &mut HbmEccHistory,
    gpu_id: u32,
    active_ndiv: u8,
) {
    use nv_rs_core::gpu::hbm_clock::HbmBackoffReason;

    let ecc = poll_and_publish_ecc(regs, history, false);
    if ecc.delta_dbe != 0 {
        // SAFETY: it takes plain numbers and only writes a log line.
        unsafe {
            nv_rs_ecc_dbe_xid_log(
                gpu_id, ecc.delta_dbe, ecc.dbe, ecc.sbe, u32::from(active_ndiv), ecc.risen_subps,
            );
        }
        crate::rmapi_node::signal_hbm_instability(gpu_id, HbmBackoffReason::EccDbe);
    } else if ecc.new_sbe {
        crate::rmapi_node::signal_hbm_instability(gpu_id, HbmBackoffReason::EccSbe);
    }
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn poll_and_publish_ecc(regs: &mut LockedGpuRegisters, history: &mut HbmEccHistory, seed_only: bool) -> HbmEccPoll {
    let pci = regs.pci_token();
    // SAFETY: `pci` is the live token held by `regs` (`LockedGpuRegisters`) for an open runtime GPU.
    if unsafe { crate::rmapi_node::live_ecc_needs_expected_mask(pci) } {
        let mut rd = |off: u32| RegisterIo::read32(regs, off).unwrap_or(u32::MAX);
        let boot0 = rd(0x0000);
        let num_fbpas = rd(0x0002_243c);
        let opt_fbio = rd(0x0002_1c14);
        let opt_half_fbpa = rd(0x0002_1c00);
        if let Some(mask) = nv_rs_core::rmapi::gpu::FbGeometry::active_fbpa_subp_mask_from_fuses(
            boot0,
            num_fbpas,
            opt_fbio,
            opt_half_fbpa,
        ) {
            // SAFETY: `pci` is live while `regs` is locked and `mask` came from hardware fuses.
            unsafe { crate::rmapi_node::ensure_live_ecc_expected_mask_for_pci(pci, mask) };
        }
    }
    let ecc = nv_rs_core::gpu::hbm_clock::poll_gv100_fbpa_ecc(regs);
    // SAFETY: `pci` stays valid until teardown completes after the PMU polling path quiesces.
    unsafe {
        crate::rmapi_node::update_live_ecc(pci, &ecc);
    }
    let ((risen_subps, delta_dbe), new_sbe) = if seed_only {
        ecc.seed_missing_baselines(&mut history.dbe, &mut history.sbe);
        ((0, 0), false)
    } else {
        (ecc.take_dbe_increases(&mut history.dbe), ecc.take_sbe_increase(&mut history.sbe))
    };
    HbmEccPoll { sbe: ecc.total_sbe, dbe: ecc.total_dbe, risen_subps, delta_dbe, new_sbe }
}

/// Restores GV100 P0 clocks and PMU LOGIC rail voltage in V/F-safe 3-phase order on teardown:
///
/// From here on the driver asks for no clock, so a limit that was logged ends too.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn teardown_gv100_p0_and_volt(
    io: &mut PmuIo<'_, '_>,
    p0_restore: Option<&nv_rs_core::gpu::gv100_p0_boost::SavedP0State>,
    p0_baseline: Option<&nv_rs_core::gpu::gv100_p0_boost::SavedP0State>,
    p0_touched: bool,
    pending_pmu_volt: Option<&crate::gpu::PendingPmuVoltRestore>,
    pmu_volt_loaded: bool,
) {
    let pending_volt = pending_pmu_volt
        .copied()
        .or_else(|| io.registers.retained_gv100_pmu_volt());
    let saved_p0 = io
        .registers
        .retained_gv100_p0()
        .or_else(|| p0_restore.copied())
        .or_else(|| p0_baseline.copied().filter(|_| p0_touched || pending_volt.is_some()));
    let restored = if let Some(pending) = pending_volt {
        teardown_gv100_pmu_volt(io, pending, pmu_volt_loaded, saved_p0)
    } else {
        saved_p0.is_none_or(|saved| teardown_gv100_p0(io.registers, saved, None))
    };
    if restored {
        io.registers.release_clean_gv100_recovery_slot();
    }
    pmu_log_power_floor(io, false, 0);
}

/// Restores GV100 P0 NAFLL clocks, derived LDIVs, and `VID0_PWM` on runtime teardown,
/// retrying once after a brief settle if the first restore is incomplete.
///
/// Clears any retained P0 baseline on `KernelGpu` only once `restore_gv100_p0` confirms
/// `P0RestoreOutcome::Restored` (without touching any separate pending PMU VOLT rollback);
/// otherwise retains `saved_p0` on `KernelGpu` and records `NOTE_P0_RESTORE_INCOMPLETE`
/// so the next session or device removal retries it.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn teardown_gv100_p0(
    regs: &mut LockedGpuRegisters,
    saved_p0: nv_rs_core::gpu::gv100_p0_boost::SavedP0State,
    rail: Option<pmu_volt::VerifiedRail>,
) -> bool {
    use nv_rs_core::gpu::gv100_p0_boost::{restore_gv100_p0_with_rail, P0RestoreOutcome};
    // SAFETY: the delay takes a scalar and has no memory-safety preconditions.
    let delay = |us| unsafe { nv_rs_os_busy_us(us) };
    let mut outcome = restore_gv100_p0_with_rail(regs, saved_p0, rail, delay);
    if outcome != P0RestoreOutcome::Restored {
        delay(1_000);
        outcome = restore_gv100_p0_with_rail(regs, saved_p0, rail, delay);
    }
    if outcome == P0RestoreOutcome::Restored {
        regs.clear_retained_gv100_p0();
        true
    } else {
        regs.retain_gv100_p0(saved_p0);
        Notes(regs.pci_token()).note(
            NOTE_P0_RESTORE_INCOMPLETE,
            (u32::from(saved_p0.orig_ndiv[3]) << 16) | (saved_p0.vid_pwm1 & 0x0fff),
        );
        false
    }
}

/// Keep the PMU rollback record until the rail and any saved clocks are confirmed.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn teardown_gv100_pmu_volt(
    io: &mut PmuIo<'_, '_>,
    pending: crate::gpu::PendingPmuVoltRestore,
    pmu_volt_loaded: bool,
    saved_p0: Option<nv_rs_core::gpu::gv100_p0_boost::SavedP0State>,
) -> bool {
    use nv_rs_core::gpu::gv100_p0_boost::{pmu_rollback_floor_uv, prepare_gv100_pmu_rollback};
    // SAFETY: the delay takes a scalar and has no memory-safety preconditions.
    let mut delay = |us| unsafe { nv_rs_os_busy_us(us) };
    let original = saved_p0.map(|saved| saved.orig_ndiv);
    // stock divergence SD-47: cap clocks for the entire accepted rollback interval.
    let target = pmu_rollback_floor_uv(pending.target_uv);
    let ready = prepare_gv100_pmu_rollback(io.registers, original, target, &mut delay) || {
        delay(1_000);
        prepare_gv100_pmu_rollback(io.registers, original, target, &mut delay)
    };
    let restored = if ready {
        runtime_pmu_volt_restore_to(io, pending.cur_uv, pending.target_uv, pmu_volt_loaded)
    } else {
        Err(pending.cur_uv)
    };
    if restored.is_err() && let Some(saved) = saved_p0 {
        io.registers.retain_gv100_p0(saved);
    }
    match restored.and_then(|rail| {
        let clocks_ok = match saved_p0 {
            Some(saved) => teardown_gv100_p0(io.registers, saved, Some(rail)),
            None => prepare_gv100_pmu_rollback(io.registers, None, rail.lower_uv(), &mut delay),
        };
        clocks_ok
            .then_some(())
            .ok_or_else(|| rail.upper_uv())
    }) {
        Ok(()) => {
            io.registers.clear_retained_gv100_pmu_volt();
            true
        }
        Err(rem_uv) => {
            let next_pending = crate::gpu::PendingPmuVoltRestore {
                cur_uv: rem_uv,
                target_uv: pending.target_uv,
            };
            io.registers.retain_gv100_pmu_volt(next_pending);
            Notes(io.registers.pci_token())
                .note(NOTE_PMU_VOLT_RESTORE_INCOMPLETE, next_pending.cur_uv);
            false
        }
    }
}

/// PMU Load `_nv051860rm` (core `pmu_ls_start`).
#[inline(never)]
fn pmu_load(io: &mut PmuIo<'_, '_>) -> bool {
    let fixed = io.parts.fixed;
    let load = pmu_ls_start::Inputs {
        instance_address: fixed.instance,
        surface_address: fixed.surface,
        surface_bytes: fixed.surface_bytes as u32,
        buffer: pmu_level::GV100_PMU_42B && pmu_level::GV100_PMU_5C7,
        boot_vector: fixed.boot.boot_vector,
        os_version: fixed.boot.os_version,
        gpu_90c: fixed.software.gpu_90c,
        gpu_916: fixed.software.gpu_916,
        gpu_6d59: fixed.software.gpu_6d59,
        argument_cb0: pmu_level::GV100_PMU_CB0,
        // A GCX object exists on a GV100 (reports/gpu-pmu-level-validation.json).
        gcx: true,
        lpwr_gating: pmu_level::lpwr_gating(
            pmu_level::GV100_PMU_AF8,
            Some(&providers::GV100_OBJECT_22C8),
        ),
        // The traced board maps one (BAR0 lines 147407-147416).
        second_surface: true,
    };
    *field!(io, load_attempted) = true;
    let outcome = pmu_ls_start::load(io, &load);
    let notes = &io.parts.notes;
    match outcome {
        Ok(outcome) => {
            notes.note(NOTE_LOAD_STATUS, outcome.status.0);
            notes.note(NOTE_LOAD_STATE, outcome.state);
            let word = |at: usize| {
                u32::from_le_bytes([
                    outcome.arguments[at],
                    outcome.arguments[at + 1],
                    outcome.arguments[at + 2],
                    outcome.arguments[at + 3],
                ])
            };
            notes.note(NOTE_ARGUMENT_FREQUENCY, word(0));
            notes.note(NOTE_ARGUMENT_FLAGS, word(0x28));
            *field!(io, kernel_state) = outcome.state;
            outcome.status == NvStatus::OK && outcome.state == pmu_irq_service::STATE_STARTED
        }
        Err(status) => {
            notes.note(NOTE_LOAD_STATUS, 0x8000_0000 | status.0 & 0x0fff_ffff);
            // How far the boot went is not known; the teardown treats the
            // PMU as started.
            *field!(io, kernel_state) = pmu_irq_service::STATE_STARTED;
            false
        }
    }
}

/// The INIT message through the PMU class's interrupt service
/// (`_nv052477rm`; the original's PostLoad waits for it the same way when it
/// did not arrive by interrupt). Bounded by the GPU's default interval.
#[inline(never)]
fn wait_init(io: &mut PmuIo<'_, '_>) -> bool {
    let deadline = io.deadline(0);
    let mut scratch = [0u8; 0x18];
    let (mut passes, mut pending) = (0u32, 0u32);
    let status = loop {
        passes += 1;
        let seen = match pmu_fbq::Io::interrupt_pass(io) {
            Ok(seen) => seen,
            Err(status) => break Err(status),
        };
        if seen {
            pending += 1;
            let gate = io.service_gate();
            let transport = field!(io, transport);
            match pmu_irq_service::service(io, transport, &gate, &mut scratch) {
                Ok(pass) => {
                    if let Some(status) = pass.init {
                        break Ok(Some(status));
                    }
                }
                Err(status) => break Err(status),
            }
        }
        if PmuIo::expired(deadline) != NvStatus::OK {
            break Ok(None);
        }
        unsafe { nv_rs_os_busy_us(INIT_POLL_US) };
    };
    let notes = Notes(io.parts.notes.0);
    notes.note(
        NOTE_INIT_PASSES,
        passes.min(0xffff) | pending.min(0xffff) << 16,
    );
    notes.note(
        NOTE_INIT_STATUS,
        match status {
            Ok(Some(status)) => status.0,
            Ok(None) => 0xffff_ffff,
            Err(status) => 0x8000_0000 | status.0 & 0x0fff_ffff,
        },
    );
    let done = status == Ok(Some(NvStatus::OK));
    *field!(io, kernel_state) = match status {
        Ok(Some(NvStatus::OK)) => pmu_irq_service::STATE_INIT_DONE,
        Ok(Some(_)) => pmu_irq_service::STATE_INIT_FAILED,
        _ => pmu_irq_service::STATE_STARTED,
    };
    // The message as the PMU wrote it: what the firmware puts in the bytes
    // the driver does not examine is not known from the trace.
    if matches!(status, Ok(Some(_))) {
        let mut message = [0u8; pmu_fbq::INIT_MESSAGE_BYTES];
        if pmu_fbq::Io::surface_read(io, pmu_fbq::MSGQ_OFFSET, &mut message).is_ok() {
            for (index, word) in message.as_chunks::<4>().0.iter().enumerate() {
                notes.note(NOTE_INIT_WORD + index as u32, u32::from_le_bytes(*word));
            }
        }
    }
    if done {
        // Request waits run the same service from here on.
        let gate = io.service_gate();
        field!(io, transport).interrupt_entry = Some(gate);
    }
    let transport = field!(io, transport);
    notes.note(
        NOTE_TRANSPORT,
        u32::from(transport.falcon_value())
            | (transport.irregular_messages & 0xff) << 16
            | (transport.rejected_messages & 0xff) << 24,
    );
    done
}

/// OBJSEC2 Load `_nv055933rm` (core `falcon_ls_start`): the region request
/// and the bootstrap request for Falcon 7 on the way.
#[inline(never)]
fn sec2_start(io: &mut PmuIo<'_, '_>, descriptor: &[u8; ls::BOOT_DESCRIPTOR_BYTES]) -> bool {
    let environment = io.parts.fixed.environment();
    let boot = ls::Sec2Boot {
        descriptor,
        os_word: io.parts.fixed.sec2_os,
    };
    let falcon = field!(io, sec2);
    let loaded = ls::sec2_load(io, falcon, &ls::Sec2Object::GV100, &environment, &boot);
    io.falcon_status(loaded, NOTE_SEC2_STATUS) == Ok(NvStatus::OK)
}

/// `_nv033633rm` (core `gr_fecs_start`): the FECS and GPCCS starts with
/// their bootstrap requests, FECS ready, the watchdog method, the size
/// queries.
#[inline(never)]
fn fecs_discover(io: &mut PmuIo<'_, '_>, loaded: &gr_bringup::Loaded<'_>) -> bool {
    let fixed = io.parts.fixed;
    let subcontexts = match fecs::subcontext_count(io, GV100_KFIFO_44D) {
        Ok(count) => count,
        Err(_) => return false,
    };
    let discovery = fecs::Inputs {
        gpu_4de4: fixed.gpu_4de4 & 0xff != 0,
        gpu_e00: false,
        gpu_1e18: fixed.software.gpu_1e18,
        gpu_90e: fixed.software.gpu_90e,
        gpu_4de2: fixed.software.gpu_4de2,
        // GPU+92d is clear on a GV100; one Graphics instance.
        mig: false,
        instance: 0,
        // InitLocked completed, or the Graphics level had not loaded.
        grinfo_0: 1,
        gr_15b1: false,
        gr_15b2: false,
        gr_15b3: false,
        gr_15c0: fecs::GV100_GR_15C0,
        three_d: true,
        gr_45f4: false,
        gpc_count: loaded.gpc_count,
        chip: fecs::GV100,
        grinfo_530: true,
        grinfo_550: loaded.prepared.geometry.grinfo_550,
        max_subcontexts: subcontexts,
        lpwr: Some(fecs::Lpwr {
            controls_e0: 0,
            mask_1820: 0,
        }),
    };
    let state = field!(io, sizes);
    let outcome = fecs::discover(io, &discovery, state);
    let notes = Notes(io.parts.notes.0);
    let sizes = field!(io, sizes);
    for (index, size) in sizes.sizes.iter().enumerate() {
        notes.note(NOTE_SIZE + index as u32, *size);
    }
    match outcome {
        Ok(outcome) => {
            notes.note(NOTE_FECS_STATUS, outcome.status.0);
            if let Some(value) = outcome.ready {
                notes.note(NOTE_FECS_READY, value);
            }
            if let Some(value) = outcome.mailbox6 {
                notes.note(NOTE_FECS_MAILBOX6, value);
            }
            notes.note(NOTE_FECS_ANSWERED, outcome.answered);
            if let (Some(slices), Some(count)) = (outcome.ltc_slices, outcome.ltc_count) {
                notes.note(NOTE_LTC, (slices & 0xff) << 8 | count & 0xff);
            }
            outcome.status == NvStatus::OK && outcome.answered == 0xf
        }
        Err(fecs::Error::Unsupported(text)) => {
            notes.note(NOTE_REFUSAL_TEXT, text_code(text));
            notes.note(NOTE_FECS_STATUS, 0x8000_0000 | NvStatus::NOT_SUPPORTED.0);
            false
        }
        Err(fecs::Error::Provider(status)) => {
            notes.note(NOTE_FECS_STATUS, 0x8000_0000 | status.0 & 0x0fff_ffff);
            false
        }
    }
}

/// One service pass without a wait: takes what the PMU sent on its own account and any late reply.
/// Does nothing before INIT and after a transport failure.
#[inline(never)]
fn take_messages(io: &mut PmuIo<'_, '_>) -> Result<(), NvStatus> {
    if *field!(io, kernel_state) != pmu_irq_service::STATE_INIT_DONE
        || field!(io, transport).has_failed()
        || !pmu_fbq::Io::interrupt_pass(io)?
    {
        return Ok(());
    }
    let mut scratch = [0u8; 0x18];
    let gate = io.service_gate();
    let transport = field!(io, transport);
    pmu_irq_service::service(io, transport, &gate, &mut scratch).map(drop)
}

/// `take_messages` at the start of a tick. The PMU's queue holds 15 messages; when it is full, the PMU
/// waits for room and answers nothing. A tick that sends no request would leave it to fill up. A halt
/// that shows here ends the transport, as it does after a request.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_take_messages(io: &mut PmuIo<'_, '_>, gpu_id: u32) {
    if take_messages(io).is_err() {
        pmu_handle_if_halted(io, gpu_id);
    }
}

/// One more service pass, so that an event the PMU sent on its own account
/// is consumed and counted before the teardown.
fn drain(io: &mut PmuIo<'_, '_>) {
    let _ = take_messages(io);
    io.parts.notes.note(NOTE_EVENTS, field!(io, events).total());
}

/// OBJSEC2 Unload `_nv055940rm` (core `falcon_ls_start`).
#[inline(never)]
fn sec2_unload(io: &mut PmuIo<'_, '_>) -> bool {
    let environment = io.parts.fixed.environment();
    let falcon = field!(io, sec2);
    let unloaded = ls::sec2_unload(io, falcon, &ls::Sec2Object::GV100, &environment);
    io.falcon_status(unloaded, NOTE_SEC2_UNLOAD) == Ok(NvStatus::OK)
}

/// What the PMU unload step did.
#[derive(Clone, Copy, Default)]
struct Unloaded {
    /// The class's Unload ran to its end.
    ran: bool,
    detached: bool,
    /// The reset sequence must run, and the unmappings after it.
    reset: bool,
    /// The level's own path: the class's Unload could not run.
    fallback: bool,
}

/// PMU Unload `_nv052517rm` (core `pmu_unload`). When the class's Unload
/// cannot run (the PMU never started, the INIT message failed, a request
/// timed out before), the level takes the path the Unload takes after a
/// failed detach: the reset sequence, then the unmappings.
#[inline(never)]
fn pmu_unload_step(registers: &mut LockedGpuRegisters, parts: &mut Parts<'_>) -> Unloaded {
    let mut io = PmuIo { registers, parts };
    field!(io, space).revoke_surface_claims();
    let state = *field!(io, kernel_state);
    let mut unloaded = Unloaded::default();
    if state == pmu_irq_service::STATE_NONE && !field!(io, space).in_use() {
        // The PMU Load made no mapping: nothing to unload.
        io.parts.notes.note(NOTE_PMU_UNLOAD, 0);
        return unloaded;
    }
    #[cfg(not(nv_rs_edu_guest))]
    teardown_gv100_pmu_fan(&mut io);
    // Class unload returns before ACR has fenced the PMU, even on detach.
    *field!(io, reset_pending) = true;
    let transport = field!(io, transport);
    let result = pmu_unload::unload(
        &mut io,
        transport,
        &pmu_unload::Inputs {
            kernel_state: state,
            pmu_9a2: pmu_level::GV100_PMU_9A2,
            buffer_mapped: pmu_level::GV100_PMU_42B && pmu_level::GV100_PMU_5C7,
        },
    );
    let mut provider = 0;
    match result {
        Ok(outcome) => {
            unloaded.ran = true;
            unloaded.detached = outcome.detached;
            unloaded.reset = outcome.reset;
            *field!(io, kernel_state) = outcome.kernel_state;
        }
        Err(status) => {
            provider = status.0 & 0xffff;
            unloaded.fallback = true;
            unloaded.reset = true;
            *field!(io, deferred) = 7;
            field!(io, transport).shut_down();
            *field!(io, kernel_state) = pmu_irq_service::STATE_NONE;
        }
    }
    io.parts.notes.note(
        NOTE_PMU_UNLOAD,
        u32::from(unloaded.ran)
            | u32::from(unloaded.detached) << 1
            | u32::from(unloaded.reset) << 2
            | u32::from(unloaded.fallback) << 3
            | provider << 16,
    );
    let events = field!(io, events);
    io.parts.notes.note(NOTE_EVENTS, events.total());
    for (unit, kind, count) in events.pairs() {
        io.parts.notes.note(
            NOTE_EVENT_COUNT,
            u32::from(unit) << 24 | u32::from(kind) << 16 | count.min(0xffff),
        );
    }
    unloaded
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CleanupOutcome {
    Complete,
    Incomplete,
    Retained,
}

#[inline(never)]
fn cleanup(
    registers: &mut LockedGpuRegisters,
    parts: &mut Parts<'_>,
    pmu_stopped: bool,
    unloaded: &Unloaded,
) -> CleanupOutcome {
    // #136: the VBIOS image if startup did not drop it, and the
    // session's power copy-out shape.
    #[cfg(not(nv_rs_edu_guest))]
    // SAFETY: Persist has been initialized and the level still owns its storage.
    unsafe {
        let persist = parts.persist.as_ptr();
        drop((*persist).pmu_vbios.take());
        (*persist).status_shape = None;
        (*persist).pcie_input_rails = false;
        (*persist).volt_groups_loaded = None;
        (*persist).volt_standard_loaded = false;
        (*persist).clk_groups_loaded = false;
        (*persist).perf_loaded = false;
        (*persist).clock_notice = None;
        // stock divergence SD-135: a PMU that may still run keeps its fan session.
        if pmu_stopped {
            (*persist).fan = None;
        }
    }
    let mut io = PmuIo { registers, parts };
    // InitLocked may have allocated backing before Load could publish it.
    let never_loaded = !unloaded.ran
        && !unloaded.fallback
        && !*field!(io, load_attempted)
        && *field!(io, kernel_state) == pmu_irq_service::STATE_NONE
        && !field!(io, space).in_use();
    // A confirmed PMU stop ended the fan loop too: no fan input here (SD-135).
    let may_release = never_loaded || pmu_unload::cleanup_may_release_mappings(pmu_stopped, false);
    if !may_release {
        return retain_mappings(&mut io);
    }
    *field!(io, reset_pending) = false;
    let deferred = core::mem::take(field!(io, deferred));
    let mut complete = true;
    for step in 0..3 {
        if deferred >> step & 1 != 0 && io.unmap_step(step).is_err() {
            complete = false;
        }
    }
    // Mappings a failed Load left behind without an Unload.
    if field!(io, space).in_use() {
        for step in 0..3 {
            if io.unmap_step(step).is_err() {
                complete = false;
            }
        }
    }
    if !field!(io, space).in_use() {
        // Nothing is mapped in the PMU address space (any more).
        *field!(io, cleanup) |= 7;
    }
    // Destroy (`_nv051856rm`): no device access.
    if field!(io, space).release().is_ok() {
        *field!(io, cleanup) |= 8;
    } else {
        complete = false;
    }
    if !complete {
        return retain_mappings(&mut io);
    }
    for (bit, memory) in [
        (0x10, field!(io, buffer).take()),
        (0x20, field!(io, second).take()),
    ] {
        match (memory, io.parts.dma.as_deref_mut()) {
            (Some(memory), Some(dma)) => {
                if system_release(dma, memory) {
                    *field!(io, cleanup) |= bit;
                } else {
                    complete = false;
                }
            }
            (None, _) => *field!(io, cleanup) |= bit,
            (Some(_), None) => complete = false,
        }
    }
    io.parts.notes.note(NOTE_CLEANUP, *field!(io, cleanup));
    if complete {
        CleanupOutcome::Complete
    } else {
        CleanupOutcome::Incomplete
    }
}

fn retain_mappings(io: &mut PmuIo<'_, '_>) -> CleanupOutcome {
    let kept = u32::from(field!(io, buffer).is_some()) | u32::from(field!(io, second).is_some()) << 1;
    io.parts.notes.note(NOTE_DMA_KEPT, kept);
    io.parts.notes.note(NOTE_CLEANUP, *field!(io, cleanup));
    CleanupOutcome::Retained
}

/// Logs a GV100 HBM2 session outcome other than a verified unlock (which has its own lines).
#[cfg(not(nv_rs_edu_guest))]
fn log_hbm_outcome(
    session: &nv_rs_core::gpu::hbm_clock::HbmSession,
    outcome: nv_rs_core::gpu::hbm_clock::HbmOutcome,
    requested_ndiv: u8,
) {
    let (kind, fbpa, value) = match session.survey_fault {
        Some(fault) => (fault.kind as u32, u32::from(fault.fbpa), fault.value),
        None => (0, 0, 0),
    };
    unsafe {
        nv_rs_hbm_clock_outcome_log(
            outcome as u32,
            u32::from(requested_ndiv),
            session.current_khz,
            kind,
            fbpa,
            value,
        );
    }
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn effective_v100_hbm_ndiv(pci: *mut c_void) -> nv_rs_core::gpu::hbm_clock::HbmNdivSnapshot {
    let global_gen = unsafe { nv_rs_v100_hbm_ndiv_gen() };
    let map_gen = unsafe { nv_rs_v100_hbm_ndiv_map_gen() };
    let mut dom = 0u16;
    let mut bus = 0u8;
    let mut dev = 0u8;
    let mut func = 0u8;
    let mut map_entry = None;
    let mut map_hash = 0u64;
    if unsafe { nv_rs_pci_bdf(pci, &mut dom, &mut bus, &mut dev, &mut func) } {
        let mut buf = core::mem::MaybeUninit::<[u8; 256]>::uninit();
        let n = unsafe { nv_rs_v100_hbm_ndiv_map_copy(buf.as_mut_ptr().cast::<u8>(), 256) }.min(256);
        let bytes = unsafe { core::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), n) };
        map_hash = nv_rs_core::gpu::hbm_clock::hash_bdf_clock_map_bytes_for_domain(bytes, dom);
        map_entry = nv_rs_core::gpu::hbm_clock::parse_bdf_clock_override_bytes(
            bytes, dom, bus, dev, func,
        )
        .map(|val| val.min(255) as u8);
    }
    let ndiv = map_entry.unwrap_or_else(|| unsafe { nv_rs_v100_hbm_ndiv() }.min(255) as u8);
    nv_rs_core::gpu::hbm_clock::HbmNdivSnapshot {
        ndiv,
        map_entry,
        map_hash,
        global_gen,
        map_gen,
    }
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn effective_v100_p0_gpc_ndiv(
    pci: *mut c_void,
    vbios_vf: Option<nv_rs_core::gpu::gv100_pmu_tables::Gv100VbiosVfProfile>,
) -> u16 {
    let raw: u32 = {
        let mut dom = 0u16;
        let mut bus = 0u8;
        let mut dev = 0u8;
        let mut func = 0u8;
        let mut mapped = None;
        if unsafe { nv_rs_pci_bdf(pci, &mut dom, &mut bus, &mut dev, &mut func) } {
            let mut buf = core::mem::MaybeUninit::<[u8; 256]>::uninit();
            let n = unsafe { nv_rs_v100_p0_gpc_ndiv_map_copy(buf.as_mut_ptr().cast::<u8>(), 256) }
                .min(256);
            let bytes = unsafe { core::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), n) };
            if let Some(val) = nv_rs_core::gpu::hbm_clock::parse_bdf_clock_override_bytes(
                bytes, dom, bus, dev, func,
            ) {
                mapped = Some(val);
            }
        }
        mapped.unwrap_or_else(|| unsafe { nv_rs_v100_p0_gpc_ndiv() })
    };
    if raw == u32::from(nv_rs_core::gpu::gv100_p0_boost::AUTO_VBIOS_GPC_NDIV) {
        // Cap automatic open-loop `SW_OVERRIDE_NDIV` boost at `AUTO_OPEN_LOOP_MAX_GPC_NDIV`
        // (`1290 MHz` / `172`): rigid `SW_OVERRIDE_NDIV` bypasses GV100 hardware NAFLL ADC/LUT
        // `di/dt` voltage-droop protection, so weaker silicon bins and higher-impedance
        // SXM2-to-PCIe adapter boards trip SM LRF ECC errors at rigid `1425 MHz @ 837.5 mV`
        // under dense SM70 Tensor Core bursts. Explicit `v100_p0_gpc_ndiv=190`/`204` or
        // `nvidia-smi -lgc` still works.
        nv_rs_core::gpu::gv100_p0_boost::resolve_auto_open_loop_gpc_ndiv(
            vbios_vf.map(|vf| vf.boost_gpc_ndiv),
        )
    } else if raw <= u32::from(nv_rs_core::gpu::gv100_p0_boost::MAX_SAFE_GPC_NDIV) {
        raw as u16
    } else {
        // Reject out-of-range positive requests (such as 512) before any narrowing cast so
        // they never alias `AUTO_VBIOS_GPC_NDIV` (511) or authorize automatic PMU scaling.
        0
    }
}

fn rail_supports_ndiv(volt_raised: bool, live_volt_uv: Option<u32>, ndiv: u16) -> bool {
    volt_raised && live_volt_uv.is_some_and(|v| v >= pmu_volt::target_volt_uv_for_ndiv(ndiv))
}

/// The highest clock up to `ndiv` that the rail, as it is now, carries by the curve of the card (SD-5031): the
/// rail that the PMU reported, else what the PWM shows. With the PMU's voltage control in use, a voltage
/// command without an answer may still lower the rail by one step. An unreadable PWM counts as no rail.
/// Never above `limit`, the VBIOS boost clock while the curve is not in use (`RuntimeP0State::gpc_limit`,
/// stock divergence SD-5479), also for a clock that a lock floor or a wake raised after the request.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn cap_on_rail(
    regs: &mut LockedGpuRegisters,
    card: Option<&CardRail>,
    ndiv: u16,
    pmu_volt_loaded: bool,
    live_volt_uv: Option<u32>,
    limit: u16,
) -> u16 {
    let ndiv = ndiv.min(limit);
    if CardRail::floor_uv(card, ndiv) == 0 {
        return ndiv;
    }
    let rail_uv = match live_volt_uv.filter(|_| pmu_volt_loaded) {
        Some(uv) => uv,
        None => {
            let (pwm0, pwm1) = read_vid0_pwm_pair(regs);
            let margin_uv = if pmu_volt_loaded { pmu_volt::MAX_VOLT_STEP_UV } else { 0 };
            nv_rs_core::gpu::gv100_p0_boost::vid_pwm_to_rail_uv(pwm0, pwm1)
                .map_or(0, |uv| uv.saturating_sub(margin_uv))
        }
    };
    CardRail::cap(card, ndiv, rail_uv)
}

#[inline]
fn active_safety_ndiv_cap(
    power_cap: u16,
    p0_restore: Option<&nv_rs_core::gpu::gv100_p0_boost::SavedP0State>,
) -> u16 {
    power_cap.min(p0_restore.map_or(u16::MAX, |st| st.tier.max_gpc_ndiv()))
}

#[inline]
fn volt_ceiling_uv(override_uv: u32, vbios_vmax: u32) -> u32 {
    if override_uv != 0 { pmu_volt::clamp_safe_volt_uv(override_uv).min(vbios_vmax) } else { vbios_vmax }
}

#[inline]
fn cap_ndiv_for_pmu_volt_ceiling(
    target_ndiv: u16,
    override_uv: u32,
    vbios_vmax: u32,
    boot_volt_cap: u16,
    card: Option<&CardRail>,
) -> u16 {
    let volt_ceil = volt_ceiling_uv(override_uv, vbios_vmax);
    let ndiv = pmu_volt::max_ndiv_for_volt_ceiling(target_ndiv, volt_ceil)
        .unwrap_or_else(|| target_ndiv.min(boot_volt_cap));
    CardRail::cap(card, ndiv, pmu_volt::clamp_safe_volt_uv(volt_ceil))
}

/// Reports a `v100_p0_gpc_ndiv` request that the boot-voltage cap lowered (#367).
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn log_p0_gpc_clamp(pci: *mut c_void, requested: u16, applied: u16) {
    unsafe {
        nv_rs_p0_gpc_clamp_log(
            nv_rs_pci_gpu_id(pci),
            u32::from(requested),
            nv_rs_core::gpu::gv100_p0_boost::ndiv_to_khz(requested),
            u32::from(applied),
            nv_rs_core::gpu::gv100_p0_boost::ndiv_to_khz(applied),
        );
    }
}

/// Single-lock serializer for shared PMGR I2C BAR0 windows (`0x0000_d0xx`), preventing
/// concurrent bit-bang / HW-I2C sequences across thermal/power polling and display/probe paths.
static PMGR_I2C_LOCK: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

fn with_pmgr_i2c_lock<R>(f: impl FnOnce() -> R) -> R {
    use core::sync::atomic::Ordering;
    while PMGR_I2C_LOCK
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        core::hint::spin_loop();
    }
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            PMGR_I2C_LOCK.store(false, Ordering::Release);
        }
    }
    let _guard = Guard;
    f()
}

fn classify_ina3221_discovery(
    res: Result<pmgr_i2c::Ina3221Reading, pmgr_i2c::I2cError>,
) -> Option<(bool, u32, u32, u32)> {
    match res {
        Ok(r) => {
            let id_word = (u32::from(r.mfg_id) << 16) | u32::from(r.die_id);
            Some((r.is_ti_3221(), id_word, r.ch_mw[0], r.ch_mw[2]))
        }
        Err(pmgr_i2c::I2cError::InvalidSample) => {
            // `ina3221_read_board_power_with` only returns `InvalidSample` after
            // confirming `INA3221_MFG_ID_TI` / `INA3221_DIE_ID_3221`; preserve sensor
            // discovery so subsequent polls can retry once the sample settles.
            let id_word = (u32::from(pmgr_i2c::INA3221_MFG_ID_TI) << 16)
                | u32::from(pmgr_i2c::INA3221_DIE_ID_3221);
            Some((true, id_word, 0, 0))
        }
        Err(_) => None,
    }
}

#[cfg(test)]
#[test]
fn ina3221_discovery_preserves_valid_id_across_transient_invalid_sample() {
    use pmgr_i2c::{
        INA3221_DIE_ID_3221, INA3221_MFG_ID_TI, INA3221_REG_CH1_BUS, INA3221_REG_CH1_SHUNT,
        INA3221_REG_DIE_ID, INA3221_REG_MFG_ID, I2cError, ina3221_read_board_power_with,
    };

    let first = ina3221_read_board_power_with([256, 0, 0], |reg| match reg {
        INA3221_REG_MFG_ID => Ok(INA3221_MFG_ID_TI),
        INA3221_REG_DIE_ID => Ok(INA3221_DIE_ID_3221),
        INA3221_REG_CH1_SHUNT => Ok(0xffff),
        INA3221_REG_CH1_BUS => Ok(0x2ee0),
        _ => Ok(0),
    });
    assert_eq!(first, Err(I2cError::InvalidSample));
    let (discovered, id_word, ch0, ch2) =
        classify_ina3221_discovery(first).expect("valid-ID InvalidSample must preserve discovery");
    assert!(discovered);
    assert_eq!(
        id_word,
        (u32::from(INA3221_MFG_ID_TI) << 16) | u32::from(INA3221_DIE_ID_3221)
    );
    assert_eq!((ch0, ch2), (0, 0));

    let second = ina3221_read_board_power_with([256, 0, 0], |reg| match reg {
        INA3221_REG_MFG_ID => Ok(INA3221_MFG_ID_TI),
        INA3221_REG_DIE_ID => Ok(INA3221_DIE_ID_3221),
        INA3221_REG_CH1_SHUNT => Ok(0x0100),
        INA3221_REG_CH1_BUS => Ok(0x2ee0),
        _ => Ok(0),
    })
    .expect("settled telemetry poll must succeed");
    assert!(second.is_ti_3221());
    assert!(second.total_mw > 0);
}

fn runtime_ina3221_init(regs: &mut LockedGpuRegisters) -> Option<(u32, u8)> {
    with_pmgr_i2c_lock(|| {
        let gpu_id = unsafe { nv_rs_pci_gpu_id(regs.pci_token()) };
        // Scan PMGR I2C ports (0 & 2 first for V100-SXM2, then any other idle-high pull-up
        // port across 0..PMGR_I2C_MAX_PORTS for V100-PCIe and SXM2-to-PCIe adapter boards).
        const PORT_ORDER: [u32; 10] = [0, 2, 1, 3, 4, 5, 6, 7, 8, 9];
        for port in PORT_ORDER {
            if port != 0 && port != 2 {
                let Ok(snap) = pmgr_i2c::snapshot_port(regs, port) else {
                    continue;
                };
                if !snap.lines_idle_high() {
                    continue;
                }
            }
            for addr in [0x40u8, 0x41u8, 0x42u8, 0x43u8] {
                let res = pmgr_i2c::ina3221_read_board_power(regs, port, addr, [1, 1, 1], |us| {
                    // SAFETY: `nv_rs_os_busy_us` is a scalar delay helper with no aliasing invariants.
                    unsafe { nv_rs_os_busy_us(us) }
                });
                if let Some((found, id_word, ch0, ch2)) = classify_ina3221_discovery(res) {
                    let loc_word = (port << 8) | u32::from(addr);
                    // SAFETY: `nv_rs_pmgr_power_log` logs scalar telemetry words only.
                    unsafe {
                        nv_rs_pmgr_power_log(gpu_id, id_word, loc_word, ch0, ch2);
                    }
                    if found {
                        return Some((port, addr));
                    }
                }
            }
        }
        unsafe {
            nv_rs_pmgr_power_log(gpu_id, 0, 0xdead, 0, 0);
        }
        None
    })
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_ina3221_poll(regs: &mut LockedGpuRegisters, port: u32, addr: u8) -> Option<u32> {
    with_pmgr_i2c_lock(|| {
        let r = pmgr_i2c::ina3221_read_board_power(regs, port, addr, [1, 0, 1], |us| unsafe {
            nv_rs_os_busy_us(us)
        })
        .ok()?;
        if (10_000..=350_000).contains(&r.total_mw) {
            Some(r.total_mw)
        } else {
            None
        }
    })
}

// ---------------------------------------------------------------------------------------
// #136: PMU-owned board power on GV100 (opt-in, `v100_pmu_power`).
//
// Stock 580.178.04, before its first power read, sends nine BOARDOBJ_GRP_CMD SETs
// (PERF unit 0x13: pstates, vpstates, VFE variables, VFE equations; PMGR unit 0x18: I2C
// devices, power equations, sensors, devices, policies), each after writing its group
// into the PMU super-surface, then reads power with a PWR_DEVICE copy-out. nvidia_rs
// never populated those groups, so the PMU never sampled the board's INA3221. Here the
// groups, requests and copy-out region are built from this GPU's VBIOS by
// `gv100_pmu_tables`. No LOAD is sent. Evidence: [O] on one adapter-board
// V100-SXM2-16GB (byte-identical to stock there); see the module docs.
//
// Log stages (`nv_rs_pmu_power_log`): 1 VBIOS capture error; 2 (0xffff = VBIOS not
// understood | mask, top-group count); 3 (command, error) group write failed;
// 4 (command, status, CPUCTL) per command; 5 (copy-out, mW, mA); 6 (PC, SP, r14) PMU
// halted; 7 (commands completed, mW) summary; 8 (status, CPUCTL) the first of a series
// of failed power reads, with 1 behind it if the driver could not read a row of a good reply.
// Stage 10 (PERF class, CPUCTL) records a clean SET acknowledgment. VFE evaluation requires a later LOAD.
// Stage 22 (channel, mW): the VBIOS limits one power input. With 1 behind it: the PMU does not sample this channel,
// so nothing watches the limit. That comes from the VBIOS alone, before it is known whether the PMU gets its power
// tables: without them nothing watches any limit. Stage 23 (channel, its mW,
// total mW): the first reading of this session above such a limit, in a tick that gets the
// total from the PMU. When the CPU reads the total from an INA3221, no input is checked.
// Stage 24 (speed fuse, uV for 1290 MHz, uV for 1530 MHz): what the V/F curve of the card's own VBIOS asks for, at
// its worst temperature up to 81 C and without a margin. 0 uV: above 1050 mV. No line: tables not understood.
// Stage 25 (fuse bits, scaled value, version with bit 8 for a wrong one): the speed fuse as the PMU read it. No line:
// the PMU was not asked or gave no answer, and stage 24 uses the VBIOS default.
// Stage 26 (status, DMEM address of the write positions): the PMU's sample rings.
// Stage 28: a clock above 1290 MHz is asked for, and the curve of the card is not used (stock divergence SD-5031).
// Stage 27 (step, status, detail): GV100 power-balance groundwork (step 1 = startup VOLT
// groups and VOLT_LOAD without a raise; step 2 = CLK groups 1..5 SET; step 3 = PERF LOAD and class-5 V/F).
// Stage 11 (channel, provider): both THERM SETs got a clean acknowledgment, and the
// THERM_CHANNEL group had the fan policy's ROM row. Stage 12 (FAN_LOAD(0), SET 0x16,
// SET 0x17): the fan close; 0 = accepted, all ones = not tried, else the status. Not sent, for example: 0x40 (no
// coolers accepted; also the PMU's 0x35), 0x63 (area held), 0x84 (not staged), 0xc0 (transport failed, pass refused).
// Stage 13 (status, rpm, requested duty in UFXP16.16): the first fan status query, then only
// when its status changes. Not sent: 0x40 (no confirmed fan control), 0x63 or 0x84 as above.
// 0x85: no row of our cooler in the answer.
// ---------------------------------------------------------------------------------------

/// Size of `Persist::power_req_buf`: the largest built request
/// (`gv100_pmu_tables::REQUEST_MAX`, 0x434), rounded up.
#[cfg(not(nv_rs_edu_guest))]
const POWER_REQ_BYTES: usize = 0x440;
#[cfg(not(nv_rs_edu_guest))]
const _: () = assert!(gv100_pmu_tables::REQUEST_MAX <= POWER_REQ_BYTES);

/// This GPU's VBIOS image (`Persist::pmu_vbios`).
#[cfg(not(nv_rs_edu_guest))]
struct PmuVbios {
    image: Storage,
    captured: usize,
    len: usize,
    bit: u32,
    base: u32,
    expansion: u32,
    /// 'P' token version found at `bit` (0 = none in the scanned span); logged at stage=2.
    p_version: u32,
}
#[cfg(not(nv_rs_edu_guest))]
impl PmuVbios {
    fn bytes(&self) -> &[u8] {
        // Exclusively owned. Return only the initialized part of the captured PROM
        // (matching `rom_bit::locate(buf, 0)`), not the PDE-truncated `self.len`, so
        // BIT 'P' tokens or tables past the last PDE entry remain readable by `Vbios::new`.
        unsafe {
            core::slice::from_raw_parts(self.image.pointer.cast::<u8>().as_ptr(), self.captured)
        }
    }

    fn tables(&self) -> Option<gv100_pmu_tables::Vbios<'_>> {
        gv100_pmu_tables::Vbios::new(self.bytes(), self.bit, self.base, self.expansion)
    }

    fn clk_tables(&self) -> Option<nv_rs_core::gpu::pmu_clk_groups::ClkTables<'_>> {
        nv_rs_core::gpu::pmu_clk_groups::ClkTables::parse(
            self.bytes(),
            self.bit,
            self.base,
            self.expansion,
        )
    }
}

/// Captures the PROM the way `gr_bringup::vbios_overrides` does. Err codes: 1 boot
/// register, 2 not a GV100 (expected, not logged), 3 allocation, 4 PROM read, 5 image
/// list, 6 BIT header, 7 no PROM source for this chip.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn pmu_vbios_capture(io: &mut PmuIo<'_, '_>) -> Result<PmuVbios, u32> {
    let boot0 = io.registers.read32(0).map_err(|_| 1u32)?;
    // GV100 only (PMC_BOOT_0 chip id 0x140): the group layouts and super-surface
    // offsets in `gv100_pmu_tables` are GV100's. Other chips are left untouched.
    if (boot0 >> 20) & 0x1ff != 0x140 {
        return Err(2);
    }
    // chip_arch: legacy PMC_BOOT_0 architecture and implementation.
    let architecture = (boot0 >> 3 & 0x20) | (boot0 >> 24 & 0x1f);
    let implementation = (boot0 >> 20) & 0xf;
    let source =
        rom::PromSelection::select(architecture, implementation, RuntimeVariant::PfMonolithic)
            .map_err(|_| 7u32)?;
    let image = Storage::zeroed(rom::GV100_VBIOS_CAPACITY).ok_or(3u32)?;
    // The allocation remains exclusively owned until capture is complete.
    let storage = unsafe {
        core::slice::from_raw_parts_mut(
            image.pointer.cast::<u8>().as_ptr(),
            rom::GV100_VBIOS_CAPACITY,
        )
    };
    let (buf, list) = source
        .capture_gv100_vbios::<7>(&mut *io.registers, storage)
        .map_err(|error| match error {
            rom::CaptureError::Read(_) => 4u32,
            _ => 5u32,
        })?;
    let (expansion, base) = (list.expansion, list.base);
    let len = (list.end as usize).min(buf.len());
    // Stock `_nv000892rm` scans the ENTIRE PROM object for the BIT header, not just the
    // image-list span: on boards whose BIT 'P' v2 token or 'P' data lives past the last
    // PDE entry, an image-list-truncated scan finds nothing (stage=2 on V100-PCIe).
    let bit = match rom_bit::locate(buf, 0) {
        Ok(found) if found.status == NvStatus::OK => found.offset,
        _ => return Err(6),
    };
    // 'P' token version near the BIT header, for the stage=2 diagnostic only.
    let mut p_version = 0u32;
    let hdr_size = *buf.get(bit as usize + 8).unwrap_or(&0) as usize;
    let tok_size = *buf.get(bit as usize + 9).unwrap_or(&0) as usize;
    let tok_count = *buf.get(bit as usize + 10).unwrap_or(&0) as usize;
    if (6..=7).contains(&tok_size) {
        for i in 0..tok_count {
            let t = bit as usize + hdr_size + tok_size * i;
            if *buf.get(t).unwrap_or(&0) == 0x50 {
                p_version = u32::from(*buf.get(t + 1).unwrap_or(&0));
                break;
            }
        }
    }
    Ok(PmuVbios {
        captured: buf.len(),
        image,
        len,
        bit,
        base,
        expansion,
        p_version,
    })
}

/// Zero-fills group `index`'s super-surface region and writes it from the VBIOS.
/// Err codes: 1 index, 2 surface, 3 zero fill, 4 table not understood, 5 BAR2 write.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn pmu_write_group(
    io: &mut PmuIo<'_, '_>,
    vb: &gv100_pmu_tables::Vbios<'_>,
    support: Option<gv100_pmu_tables::PmgrSensorSupport>,
    index: usize,
) -> Result<(), u32> {
    let g = gv100_pmu_tables::command_group(index).ok_or(1u32)?;
    let at = io
        .surface_at(g.surface, g.region as usize)
        .map_err(|_| 2u32)?;
    // black_box: a constant byte lets LLVM emit memset (refused in the module).
    io.bar2_bytes(at, g.region as usize, |_| black_box(0))
        .map_err(|_| 3u32)?;
    let mut failed = false;
    let built = gv100_pmu_tables::emit_with_pmgr_support(vb, support, index, &mut |off, byte| {
        if io.bar2_bytes(at + off, 1, |_| black_box(byte)).is_err() {
            failed = true;
        }
    });
    if built.is_none() {
        return Err(4);
    }
    if failed {
        return Err(5);
    }
    Ok(())
}

/// Asks the PMU for the state of the VFE variables it was given, once (stage 4, its number is the class, 0x19).
/// Stock sends its VFE load first (stock divergence SD-211).
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn pmu_ask_vfe_vars(
    io: &mut PmuIo<'_, '_>,
    gpu_id: u32,
    vb: &gv100_pmu_tables::Vbios<'_>,
) -> bool {
    const CMD: usize = gv100_pmu_tables::VFE_VAR_STATUS_CMD;
    let saved = (*field!(io, budget)).take();
    let answered = pmu_write_group(io, vb, None, CMD).is_ok() && {
        let (st, cpuctl) = pmu_send_built(io, CMD);
        // SAFETY: the logger consumes only scalar values.
        unsafe { nv_rs_pmu_power_log(gpu_id, 4, 0x19, st, cpuctl) };
        !pmu_handle_halted_cpuctl(io, gpu_id, cpuctl) && st == 0
    };
    *field!(io, budget) = saved;
    answered
}

/// Writes the PWR_DEVICE copy-out region before a power read.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn pmu_write_copy_out(io: &mut PmuIo<'_, '_>, mask: u32, count: u16) -> Result<(), ()> {
    let g = gv100_pmu_tables::COPY_OUT;
    let len = g.region as usize;
    io.surface_at(g.surface, len)
        .and_then(|at| {
            io.bar2_bytes(at, len, |i| {
                black_box(gv100_pmu_tables::copy_out_byte(mask, count, i))
            })
        })
        .map(|_| ())
        .map_err(|_| ())
}

/// Sends built request `cmd` on the low queue, as stock does. Returns (status, or
/// 0x8000_0000 | status on a transport error; PMU CPUCTL).
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn pmu_send_built(io: &mut PmuIo<'_, '_>, cmd: usize) -> (u32, u32) {
    let Some(len) = gv100_pmu_tables::request_len(cmd) else {
        return (0x8000_ffff, 0);
    };
    let buf = field!(io, power_req_buf);
    if len > buf.len() {
        return (0x8000_fffe, 0);
    }
    let mut i = 0usize;
    while i < len {
        buf[i] = black_box(gv100_pmu_tables::request_byte(cmd, i));
        i += 1;
    }
    // Capture the outbound class before the full FBQ response overwrites the request.
    let perf_set_class =
        (buf[1] == 0x13 && buf[2] == pmu_volt::FUNC_BOARDOBJ_GRP_CMD && buf[0x11] == 0)
            .then_some(buf[0x10]);
    let outcome = {
        let transport = field!(io, transport);
        transport.execute_with_scratch_outcome(io, pmu_fbq::Queue::Low, &mut buf[..len], 0, None)
    };
    let cpuctl = io.registers.read32(0x0010_a100).unwrap_or(0xffff_ffff);
    if let Some(class) = perf_set_class
        && outcome.published
        && outcome.has_clean_caller_reply()
        && outcome.status == Ok(NvStatus::OK)
        && !field!(io, transport).has_failed()
    {
        // SAFETY: the locked GPU registers provide the live PCI token.
        let gpu_id = unsafe { nv_rs_pci_gpu_id(io.registers.pci_token()) };
        // SAFETY: the logger consumes only scalar values.
        unsafe { nv_rs_pmu_power_log(gpu_id, 10, u32::from(class), cpuctl, 0) };
    }
    let mut status = pmu_request_status(outcome.status);
    // stock divergence SD-28: after a short or irregular reply the zero status in the request can be
    // our own, and nothing shows that the PMU wrote the record.
    let clean = outcome.has_clean_caller_reply();
    let is_group = cmd < gv100_pmu_tables::GROUPS.len();
    if !is_group && status == 0 && !clean {
        status = 0x8000_0000;
    }
    // Stock accepts irregular replies; the fuse query (SD-211) and PERF LOAD (SD-219) require clean SETs.
    let all_clean = field!(io, replies_clean);
    *all_clean = clean && (cmd == 0 || *all_clean);
    (status, cpuctl)
}

/// The status of a request for the log: 0x8000_0000 is set if the transport refused it.
#[cfg(not(nv_rs_edu_guest))]
fn pmu_request_status(status: Result<NvStatus, NvStatus>) -> u32 {
    match status {
        Ok(st) => st.0,
        Err(st) => 0x8000_0000 | st.0,
    }
}

/// The (mW, mA) of `channel` (0: the total) from the copy-out record the PMU fills.
#[cfg(not(nv_rs_edu_guest))]
fn pmu_status_record(io: &mut PmuIo<'_, '_>, channel: u8) -> Result<(u32, u32), NvStatus> {
    let mut rec = [0u8; 8];
    io.surface_at(gv100_pmu_tables::copy_out_power_at(channel), 8)
        .and_then(|at| io.bar2_read_bytes(at, &mut rec))?;
    Ok((
        u32::from_le_bytes([rec[0], rec[1], rec[2], rec[3]]),
        u32::from_le_bytes([rec[4], rec[5], rec[6], rec[7]]),
    ))
}

/// The (mW, mA) of the total from the last copy-out, and the power of each input with a limit in `input_power_mw`.
/// All of them or none, as in stock's own policy pass, which one channel without a sample ends (`0x15f07`). A row of
/// 0 mW is a sample: the PMU halts if it cannot read a sensor (`0x18fff`). Channel 0 must be in `mask`, and a 0 mW
/// total is refused when any watched input reports positive power. An input that is not in `mask`, the channels that
/// the PMU was asked for, is not watched. Stock divergence SD-186.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn pmu_power_record(io: &mut PmuIo<'_, '_>, mask: u32) -> Result<(u32, u32), NvStatus> {
    if !gv100_pmu_tables::e32_contains(mask, 0) {
        return Err(pmu_fbq::INVALID_STATE);
    }
    let total = pmu_status_record(io, 0)?;
    let limits = *field!(io, input_limits);
    let mut watched = [0u32; 4];
    for (i, input) in limits.iter().enumerate().filter(|(_, input)| input.is_set()) {
        let asked = gv100_pmu_tables::e32_contains(mask, input.channel);
        let mw = if asked { pmu_status_record(io, input.channel)?.0 } else { 0 };
        if total.0 == 0 && mw != 0 {
            return Err(pmu_fbq::INVALID_STATE);
        }
        watched[i] = mw;
    }
    *field!(io, input_power_mw) = watched;
    Ok(total)
}

/// Whether the voltage work of this tick left too little time for a power read. A read that then got no answer
/// would count as failed and could take the clock to the floor (stock divergence SD-186), so the next tick asks.
#[cfg(not(nv_rs_edu_guest))]
fn pmu_power_read_has_no_time(io: &mut PmuIo<'_, '_>) -> bool {
    field!(io, status_shape).is_some() && pmu_tick_is_short(io)
}

/// Whether a tick with a deadline has less time left than a PMU command should have.
#[cfg(not(nv_rs_edu_guest))]
fn pmu_tick_is_short(io: &mut PmuIo<'_, '_>) -> bool {
    let needed_ns = crate::clock::LinuxClock.monotonic_ns() + POWER_READ_US * 1000;
    field!(io, budget).is_some_and(|budget| budget.spent(needed_ns))
}

/// The (status, CPUCTL) for the log when an unretired request blocks power reads (SD-186, SD-219).
#[cfg(not(nv_rs_edu_guest))]
fn pmu_power_read_blocked(io: &mut PmuIo<'_, '_>) -> Option<(u32, u32)> {
    let settled = field!(io, transport).try_settle_timeouts(io);
    (settled != Ok(NvStatus::OK)).then(|| {
        let cpuctl = io.registers.read32(0x0010_a100).unwrap_or(0xffff_ffff);
        (pmu_request_status(settled), cpuctl)
    })
}

#[cfg(not(nv_rs_edu_guest))]
fn publish_hwmon_power(gpu_id: u32, acquisition: u64, acquired_ns: u64, power_mw: Option<u32>) {
    // COPY_OUT can distinguish a measured zero from an unreadable record.
    let sample =
        power_mw.filter(|&mw| mw == 0 || nv_rs_core::gpu::thermal_power::is_valid_power_mw(mw));
    HwmonChannel::Power.publish(gpu_id, acquisition, acquired_ns, sample);
}

#[cfg(not(nv_rs_edu_guest))]
fn begin_hwmon_pcie_inputs(io: &mut PmuIo<'_, '_>, gpu_id: u32) -> [u64; 2] {
    use gv100_pmu_tables::PcieInputRail;

    if !*field!(io, pcie_input_rails) {
        return [0; 2];
    }
    PcieInputRail::ALL.map(|rail| nv_rs_hwmon_worker_begin(gpu_id, HwmonChannel::pcie(rail)))
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn publish_hwmon_pcie_inputs(
    io: &mut PmuIo<'_, '_>,
    gpu_id: u32,
    acquisitions: [u64; 2],
    acquired_ns: u64,
    copy_out_ok: bool,
) {
    use gv100_pmu_tables::PcieInputRail;

    for (rail, acquisition) in PcieInputRail::ALL.into_iter().zip(acquisitions) {
        if acquisition == 0 {
            continue;
        }
        let mw = if copy_out_ok {
            rail.decode_mw(|offset| {
                let mut word = [0u8; 4];
                io.surface_at(offset, word.len())
                    .and_then(|at| io.bar2_read_bytes(at, &mut word))
                    .ok()?;
                Some(nv_rs_core::le::idx::u32(&word, 0))
            })
        } else {
            None
        };
        HwmonChannel::pcie(rail).publish(gpu_id, acquisition, acquired_ns, mw);
    }
}

/// One live board-power read (mW) for the monitor tick. None until the PMU took this
/// session's groups.
///
/// A read waits for unretired requests except the isolated HPQ startup pair (SD-219).
/// So a PMU that is silent or known to have halted, or a failed transport, gets nothing more. A
/// halt that nobody has seen yet is seen after one read, or at the next try if none may be sent. A
/// read that is not sent has failed like any other. One that only the deadline of the tick cut
/// short (`RuntimeP0State::tick_budget`: less than the time of one PMU command was left) has not,
/// on a board without input limits. After either the next one waits (`PowerReadPacing`). The first
/// failure of a series is logged (stage 8: status, CPUCTL). What the clock does meanwhile: stock
/// divergence SD-186.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn pmu_power_read(io: &mut PmuIo<'_, '_>) -> Option<u32> {
    let (mask, count) = (*field!(io, status_shape))?;
    if !field!(io, power_pacing).due(crate::clock::LinuxClock.monotonic_ns()) {
        return None;
    }
    let retry = field!(io, power_pacing).has_failed() && !field!(io, power_pacing).is_cut();
    // SAFETY: The locked registers retain a live PCI token.
    let gpu_id = unsafe { nv_rs_pci_gpu_id(io.registers.pci_token()) };
    let blocked = pmu_power_read_blocked(io);
    if let (true, Some((_, cpuctl))) = (retry, blocked) {
        // Not recorded: the wait does not grow, and the first due tick after the late reply reads. But
        // the PMU can have halted since the last try.
        pmu_handle_halted_cpuctl(io, gpu_id, cpuctl);
        return None;
    }
    let acquisition = nv_rs_hwmon_worker_begin(gpu_id, HwmonChannel::Power);
    let pcie_acquisitions = begin_hwmon_pcie_inputs(io, gpu_id);
    let acquired_ns = crate::clock::LinuxClock.monotonic_ns();
    let full_ns = acquired_ns + (TICK_PMU_US - 100_000) * 1000;
    let cut_short = field!(io, budget).is_some_and(|budget| budget.spent(full_ns));
    let (mut st, cpuctl) = if let Some(blocked) = blocked {
        blocked
    } else if pmu_write_copy_out(io, mask, count).is_ok() {
        pmu_send_built(io, gv100_pmu_tables::COPY_OUT_CMD)
    } else {
        (0x8000_00c0, 0)
    };
    let mut unread = 0;
    let copy_out_ok = st == 0 && cpuctl & 0x10 == 0;
    let record = if copy_out_ok {
        pmu_power_record(io, mask).map_err(|err| (st, unread) = (err.0, 1)).ok()
    } else {
        None
    };
    let now_ns = crate::clock::LinuxClock.monotonic_ns();
    // Each input needs its reading, so a board with input limits gets the floor (SD-186).
    let cut = !retry
        && cut_short
        && io.budget_spent()
        && st == pmu_fbq::TIMEOUT.0
        && cpuctl & 0x10 == 0
        && !pmu_has_input_limits(io);
    if cut {
        field!(io, power_pacing).record_cut(now_ns);
    } else {
        field!(io, power_pacing).record(now_ns, record.is_some());
    }
    let halted = if record.is_none() {
        if st == pmu_fbq::TIMEOUT.0 {
            // A voltage request later in this tick would block this thread a second time.
            field!(io, volt_pacing).record(now_ns, false);
        }
        if !retry && !cut {
            // SAFETY: the logger consumes only scalar values.
            unsafe { nv_rs_pmu_power_log(gpu_id, 8, st, cpuctl, unread) };
        }
        pmu_handle_halted_cpuctl(io, gpu_id, cpuctl)
    } else {
        false
    };
    let power_mw = record.map(|(mw, _)| mw);
    if !halted {
        publish_hwmon_power(gpu_id, acquisition, acquired_ns, power_mw);
        publish_hwmon_pcie_inputs(io, gpu_id, pcie_acquisitions, acquired_ns, copy_out_ok);
    }
    power_mw
}

#[cfg(not(nv_rs_edu_guest))]
fn pmu_has_input_limits(io: &mut PmuIo<'_, '_>) -> bool {
    // The limits fill the array from its front.
    field!(io, input_limits)[0].is_set()
}

/// Whether nothing watches the input limits of this board (stock divergence SD-186).
#[cfg(not(nv_rs_edu_guest))]
fn pmu_inputs_unwatched(io: &mut PmuIo<'_, '_>) -> bool {
    *field!(io, input_limits_unknown)
        || (field!(io, power_pacing).is_unwatched() && pmu_has_input_limits(io))
}

/// Whether no sensor watches this board's input limits (stock divergence SD-186).
#[cfg(not(nv_rs_edu_guest))]
fn board_inputs_unwatched(io: &mut PmuIo<'_, '_>, cpu_reads_power: bool) -> bool {
    !cpu_reads_power && pmu_inputs_unwatched(io)
}

/// One kernel log line when the clock limit of stock divergence SD-186 starts, and one when it ends. It
/// names what the driver asks for, not a clock that it has measured: `req_gpc` within the clock lock, the clock for a
/// load, also while the card is idle. At or below the limit that is not limited, and 0 asks for no clock.
#[cfg(not(nv_rs_edu_guest))]
fn pmu_log_power_floor(io: &mut PmuIo<'_, '_>, unwatched: bool, req_gpc: u16) {
    let floor = nv_rs_core::gpu::gv100_p0_boost::MIN_SAFE_GPC_NDIV;
    // SAFETY: the locked GPU registers provide the live PCI token.
    let gpu_id = unsafe { nv_rs_pci_gpu_id(io.registers.pci_token()) };
    let (gpc_lock, _) = crate::rmapi_node::gpu_locked_gpc_clocks(gpu_id);
    let held = unwatched && gpc_lock.clamp_active_ndiv(req_gpc) > floor;
    if *field!(io, power_floor_logged) != held {
        *field!(io, power_floor_logged) = held;
        let floor_khz = nv_rs_core::gpu::gv100_p0_boost::ndiv_to_khz(floor);
        let input_limits_unknown = *field!(io, input_limits_unknown);
        // SAFETY: the logger consumes only scalar values.
        unsafe { nv_rs_power_floor_log(gpu_id, floor_khz, held, input_limits_unknown) };
    }
}

/// The GPC clock for the start: `req_gpc`, or the floor of the power cap if the start got no reading on a board with
/// input limits (stock divergence SD-186). From there the ticks raise it. The limit is logged here, because the runtime
/// can end before the first tick. 0 asks for no clock, as after a failed start: nothing is limited, and nothing is said
/// about a limit that was logged before.
#[cfg(not(nv_rs_edu_guest))]
fn startup_gpc_within_power_cap(io: &mut PmuIo<'_, '_>, cpu_reads_power: bool, req_gpc: u16) -> u16 {
    if req_gpc == 0 {
        return 0;
    }
    let unwatched = board_inputs_unwatched(io, cpu_reads_power);
    pmu_log_power_floor(io, unwatched, req_gpc);
    if unwatched {
        req_gpc.min(nv_rs_core::gpu::gv100_p0_boost::MIN_SAFE_GPC_NDIV)
    } else {
        req_gpc
    }
}

/// Seeds the governor at its floor if startup got no reading on an input-limited board (SD-186).
#[cfg(not(nv_rs_edu_guest))]
fn seed_power_cap_gov(
    io: &mut PmuIo<'_, '_>, cpu_reads_power: bool,
    gov: &mut nv_rs_core::gpu::thermal_power::PowerCapGovernor, applied: u16,
) {
    if board_inputs_unwatched(io, cpu_reads_power) {
        gov.tick_without_reading(applied);
    }
}

/// The limit on the total for this tick: `limit_mw`, or less so that no power input stays above its
/// VBIOS limit (stock divergence SD-186). Logs the first input above its limit. Call
/// it right after the `pmu_power_read` that gave `total_mw`: it uses the other rows of the same
/// copy-out and sends nothing. While `runtime_ina3221_poll` gives the total, the tick has no
/// copy-out, and the inputs are not checked.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn pmu_check_input_limits(io: &mut PmuIo<'_, '_>, mut limit_mw: u32, total_mw: u32) -> u32 {
    let inputs = *field!(io, input_limits);
    let power_mw = *field!(io, input_power_mw);
    for (input, mw) in inputs.into_iter().zip(power_mw) {
        if input.is_set() {
            limit_mw = nv_rs_core::gpu::thermal_power::PowerCapGovernor::limit_with_input(
                limit_mw,
                total_mw,
                input.limit_mw,
                mw,
            );
            if mw > input.limit_mw && !*field!(io, input_limit_logged) {
                *field!(io, input_limit_logged) = true;
                // SAFETY: the locked GPU registers provide the live PCI token.
                let gpu_id = unsafe { nv_rs_pci_gpu_id(io.registers.pci_token()) };
                // SAFETY: the logger consumes only scalar values.
                unsafe { nv_rs_pmu_power_log(gpu_id, 23, u32::from(input.channel), mw, total_mw) };
            }
        }
    }
    limit_mw
}

/// Stock's boot sequence, built: the nine groups, each followed by its SET request, then
/// three PWR_DEVICE copy-outs 1 s apart (as stock). Stops at the first failed command or
/// halted PMU. Returns the commands completed; after them the copy-out shape is stored
/// for `pmu_power_read`.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn pmu_upload_groups_sequence(
    io: &mut PmuIo<'_, '_>,
    gpu_id: u32,
    vb: &gv100_pmu_tables::Vbios<'_>,
) -> Option<(u32, u16, u32)> {
    let log = |stage: u32, a: u32, b: u32, c: u32| unsafe {
        nv_rs_pmu_power_log(gpu_id, stage, a, b, c);
    };
    let Some((mask, count)) = gv100_pmu_tables::pwr_device_status_shape(vb) else {
        log(2, 0xffff, 0, 0);
        log(7, 0, 0, 0);
        return None;
    };
    // Use the initialized GV100 HAL sensor capabilities for the active
    // transport (stock divergence SD-54).
    let support = Some(gv100_pmu_tables::PmgrSensorSupport::GV100);
    if let Err(bad_group) = gv100_pmu_tables::validate_groups(vb, support) {
        log(3, bad_group, 4, 0);
        log(7, 0, 0, 0);
        return None;
    }
    log(2, mask, u32::from(count), 0);
    // The PMU is asked from here on: until a reading succeeds, nothing watches the input limits.
    field!(io, power_pacing).ask();
    if !field!(io, transport).is_ready() || field!(io, transport).has_failed() {
        log(7, 0, 0, 0);
        return None;
    }
    let sets = gv100_pmu_tables::GROUPS.len() as u32;
    let mut k = 0u32;
    while k < sets {
        if let Err(e) = pmu_write_group(io, vb, support, k as usize) {
            log(3, k + 1, e, 0);
            log(7, k, 0, 0);
            return None;
        }
        let (st, cpuctl) = pmu_send_built(io, k as usize);
        // Stage 4: (command number attempted, status, CPUCTL).
        log(4, k + 1, st, cpuctl);
        let halted = pmu_handle_halted_cpuctl(io, gpu_id, cpuctl);
        if st != 0 || halted {
            log(7, k, 0, 0);
            return None;
        }
        k += 1;
    }
    pmu_open_sample_rings(io, gpu_id);
    Some((mask, count, k))
}

/// Gives the PMU its sample rings, as `_nv052316rm` does at this point. The original goes on when
/// this fails. PMGR LOAD must not be sent then: the rings are closed, or unknown after a timeout.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn pmu_open_sample_rings(io: &mut PmuIo<'_, '_>, gpu_id: u32) {
    let Some(va) = *field!(io, buffer_va) else {
        return;
    };
    let mut rpc = pmu_sample_rings::request(va);
    let result = {
        let transport = field!(io, transport);
        transport.execute(io, &mut rpc)
    };
    let st = pmu_finish_rpc_status(io, gpu_id, result);
    // SAFETY: the logger consumes only scalar values.
    unsafe { nv_rs_pmu_power_log(gpu_id, 26, st, pmu_sample_rings::write_positions(&rpc), 0) };
}

/// Uploads the VFE/PMGR board-object groups before `RM_PMU_UNIT_VOLT` startup (`VFE -> PMGR -> VOLT`).
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_pmu_power_upload_groups(io: &mut PmuIo<'_, '_>) -> Option<(u32, u16, u32)> {
    let gpu_id = unsafe { nv_rs_pci_gpu_id(io.registers.pci_token()) };
    let Some(captured) = field!(io, pmu_vbios).as_ref() else {
        // Stage 1, code 8: VBIOS capture was skipped (e.g. PMU already running at init_locked)
        // or failed earlier; PMU power fallback cannot upload VBIOS tables.
        unsafe { nv_rs_pmu_power_log(gpu_id, 1, 8, 0, 0) };
        return None;
    };
    let Some(vb) = captured.tables() else {
        // Diagnostics: non-overlapping BIT header fields (header_size, token_size,
        // token_count, 'P' token version) in `a`; PDE image-list len + base flag in `b`.
        let img = captured.bytes();
        let b = captured.bit as usize;
        let hdr = |i: usize| img.get(b + i).copied().unwrap_or(0) as u32;
        let packed = (hdr(8) << 24)
            | (hdr(9) << 16)
            | (hdr(10) << 8)
            | (captured.p_version & 0xff);
        let summary = (captured.len as u32).min(0x0fff_ffff)
            | (u32::from(captured.base != 0) << 28);
        unsafe { nv_rs_pmu_power_log(gpu_id, 2, 0xffff, packed, summary) };
        return None;
    };
    let saved = *field!(io, budget);
    *field!(io, budget) = None;
    let res = pmu_upload_groups_sequence(io, gpu_id, &vb);
    *field!(io, pcie_input_rails) = !field!(io, transport).has_failed()
        && res.is_some_and(|(mask, _, _)| gv100_pmu_tables::verified_pcie_input_rails(&vb, mask));
    *field!(io, budget) = saved;
    res
}

/// Runs optional PMGR power copy-out polling after `RM_PMU_UNIT_VOLT` startup so a PMGR
/// copy-out timeout cannot mark the shared FBQ transport failed before VOLT initializes. Like the
/// tick, it sends nothing while a request that timed out has no answer (`pmu_power_read_blocked`).
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_pmu_power_poll_status(io: &mut PmuIo<'_, '_>, mask: u32, count: u16, mut k: u32) {
    let gpu_id = unsafe { nv_rs_pci_gpu_id(io.registers.pci_token()) };
    let log = |stage: u32, a: u32, b: u32, c: u32| unsafe {
        nv_rs_pmu_power_log(gpu_id, stage, a, b, c);
    };
    let saved = *field!(io, budget);
    *field!(io, budget) = None;
    let target = k.saturating_add(3);
    let mut mw = 0u32;
    while k < target {
        let (st, cpuctl) = if let Some((st, cpuctl)) = pmu_power_read_blocked(io) {
            log(8, st, cpuctl, 0);
            (st, cpuctl)
        } else if pmu_write_copy_out(io, mask, count).is_err() {
            log(3, k + 1, 0xc0, 0);
            break;
        } else {
            let (st, cpuctl) = pmu_send_built(io, gv100_pmu_tables::COPY_OUT_CMD);
            log(4, k + 1, st, cpuctl);
            (st, cpuctl)
        };
        let halted = pmu_handle_halted_cpuctl(io, gpu_id, cpuctl);
        if st != 0 || halted {
            break;
        }
        // Stock reads the record about 1 s after each copy-out.
        let mut t = 0;
        while t < 1000 {
            unsafe { nv_rs_os_busy_us(1_000) };
            t += 1;
        }
        let (p, a) = match pmu_power_record(io, mask) {
            Ok(sample) => sample,
            Err(status) => {
                log(8, status.0, cpuctl, 1);
                break;
            }
        };
        k += 1;
        mw = p;
        log(5, k, p, a);
    }
    // Without all three samples `pmu_power_read` tries again, unless the PMU is gone.
    if !field!(io, transport).has_failed() {
        *field!(io, status_shape) = Some((mask, count));
    }
    field!(io, power_pacing).record(crate::clock::LinuxClock.monotonic_ns(), k == target);
    *field!(io, budget) = saved;
    log(7, k, mw, 0);
}

/// Has no caller, and must not get one while the PMU has no clock groups: the first evaluation
/// after LOAD would end in the PMU's error exit (stock divergence SD-189).
#[cfg(not(nv_rs_edu_guest))]
#[allow(dead_code)]
#[inline(never)]
fn runtime_pmu_pmgr_init(io: &mut PmuIo<'_, '_>) -> bool {
    let gpu_id = unsafe { nv_rs_pci_gpu_id(io.registers.pci_token()) };
    let saved_budget = *field!(io, budget);
    *field!(io, budget) = None;

    let mut load_rpc = pmu_pmgr::build_pmgr_load_rpc(0);
    let load_res = {
        let transport = field!(io, transport);
        transport.execute(io, &mut load_rpc)
    };
    let load_st = match load_res {
        Ok(st) => st.0,
        Err(st) => st.0,
    };

    let (poll_st, ch0_mw, ch7_mw) = if load_st == 0 {
        let rpc = field!(io, pmgr_rpc_buf);
        pmu_pmgr::init_pwr_monitor_status_rpc(rpc, 0x0000_0083);
        let res = {
            let transport = field!(io, transport);
            transport.execute(io, rpc)
        };
        let pst = match res {
            Ok(st) => st.0,
            Err(st) => st.0,
        };
        let c0 = pmu_pmgr::parse_pwr_channel_status(rpc, 0)
            .map(|r| r.pwr_avg_mw)
            .unwrap_or(0);
        let c7 = pmu_pmgr::parse_pwr_channel_status(rpc, 7)
            .map(|r| r.pwr_avg_mw)
            .unwrap_or(0);
        (pst, c0, c7)
    } else {
        (0xffff, 0, 0)
    };

    *field!(io, budget) = saved_budget;
    unsafe {
        nv_rs_pmgr_power_log(gpu_id, load_st, poll_st, ch0_mw, ch7_mw);
    }
    load_st == 0 && poll_st == 0 && (ch7_mw >= 10_000 || ch0_mw >= 10_000)
}

#[cfg(not(nv_rs_edu_guest))]
#[allow(dead_code)]
#[inline(never)]
fn runtime_pmu_pmgr_poll(io: &mut PmuIo<'_, '_>) -> Option<u32> {
    let saved_budget = *field!(io, budget);
    *field!(io, budget) = None;
    let rpc = field!(io, pmgr_rpc_buf);
    pmu_pmgr::init_pwr_monitor_status_rpc(rpc, 0x0000_0083);
    let ok = {
        let transport = field!(io, transport);
        matches!(transport.execute(io, rpc), Ok(NvStatus::OK))
    };
    *field!(io, budget) = saved_budget;
    if !ok {
        return None;
    }
    let ch7 = pmu_pmgr::parse_pwr_channel_status(rpc, 7)
        .map(|r| r.pwr_avg_mw)
        .unwrap_or(0);
    if (10_000..=350_000).contains(&ch7) {
        return Some(ch7);
    }
    let ch0 = pmu_pmgr::parse_pwr_channel_status(rpc, 0)
        .map(|r| r.pwr_avg_mw)
        .unwrap_or(0);
    if (10_000..=350_000).contains(&ch0) {
        return Some(ch0);
    }
    None
}

#[cfg(not(nv_rs_edu_guest))]
fn pmu_log_halt_icd(io: &mut PmuIo<'_, '_>, gpu_id: u32) {
    let mut icd = |i: u32| {
        let _ = io.registers.write32(0x0010_a200, (i << 8) | 8);
        io.registers.read32(0x0010_a20c).unwrap_or(0xffff_ffff)
    };
    let (pc, sp, r14) = (icd(0x15), icd(0x14), icd(0xe));
    unsafe { nv_rs_pmu_power_log(gpu_id, 6, pc, sp, r14) };
}

/// Returns `true` when the PMU FBQ transport owned by `parts_ptr` has permanently failed.
#[cfg(not(nv_rs_edu_guest))]
#[inline]
fn transport_has_failed(parts_ptr: *mut Parts<'_>) -> bool {
    with_parts_transport(parts_ptr, pmu_fbq::Transport::has_failed)
}

/// Evaluates an already-sampled `NV_PPWR_FALCON_CPUCTL` value for a genuine Falcon halt (bit 4).
///
/// Rejects bus-error (`0xffff_ffff`) and PRI-fault (`0xbad0_xxxx`, matching
/// `devinit_bringup.rs`) words before testing bit 4 so a transient PRI read fault never
/// disables the PMU transport. A genuine halt latches explicit halt evidence and
/// disables PMU power polling (stock divergence SD-36). Log ICD `(PC, SP, r14)` only
/// when the transport had not already failed.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn pmu_handle_halted_cpuctl(io: &mut PmuIo<'_, '_>, gpu_id: u32, cpuctl: u32) -> bool {
    if cpuctl == u32::MAX || (cpuctl & 0xfff0_0000) == 0xbad0_0000 || (cpuctl & 0x10) == 0 {
        return false;
    }
    // Stock divergence SD-47: revoke the published voltage at detection, even
    // when a late query runs after telemetry or the RM node lock is busy.
    if !field!(io, transport).is_falcon_halted() {
        crate::rmapi_node::invalidate_voltage_for_hwmon(gpu_id);
    }
    if !field!(io, transport).has_failed() {
        pmu_log_halt_icd(io, gpu_id);
    }
    field!(io, transport).mark_falcon_halted();
    *field!(io, status_shape) = None;
    *field!(io, volt_groups_loaded) = Some(false);
    *field!(io, volt_standard_loaded) = false;
    *field!(io, clk_groups_loaded) = false;
    *field!(io, perf_loaded) = false;
    *field!(io, clock_notice) = None;
    let now_ns = crate::clock::LinuxClock.monotonic_ns();
    field!(io, power_pacing).record(now_ns, false);
    // Another PMU request may detect the halt after a good COPY_OUT. Since
    // status_shape is gone, no later power tick will clear the cached value.
    let acquisition = nv_rs_hwmon_worker_begin(gpu_id, HwmonChannel::Power);
    publish_hwmon_power(gpu_id, acquisition, now_ns, None);
    let pcie_acquisitions = begin_hwmon_pcie_inputs(io, gpu_id);
    *field!(io, pcie_input_rails) = false;
    publish_hwmon_pcie_inputs(io, gpu_id, pcie_acquisitions, now_ns, false);
    true
}

/// Reads `NV_PPWR_FALCON_CPUCTL` and latches permanent transport failure if halted.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn pmu_handle_if_halted(io: &mut PmuIo<'_, '_>, gpu_id: u32) -> bool {
    let cpuctl = io.registers.read32(0x0010_a100).unwrap_or(0);
    pmu_handle_halted_cpuctl(io, gpu_id, cpuctl)
}

/// Revokes the worker's voltage confirmation and deferred drops when its
/// transport fails. The retained rollback record still tracks mutations.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn clear_pmu_volt_if_transport_failed(
    parts_ptr: *mut Parts<'_>,
    pmu_volt_loaded: &mut bool,
    tick_aux: &mut TickAux,
) {
    if transport_has_failed(parts_ptr) {
        *pmu_volt_loaded = false;
        tick_aux.live_volt_uv = None;
        tick_aux.pending_idle_volt_uv = 0;
        tick_aux.pending_idle_volt_ndiv = 0;
        tick_aux.pending_volt_drop_uv = None;
    }
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn pmu_stage_volt_group(
    io: &mut PmuIo<'_, '_>,
    surface_off: u32,
    region_size: u32,
    hdr: &[u8],
    ent: &[u8],
) -> bool {
    let Ok(base) = io.surface_at(surface_off, region_size as usize) else {
        return false;
    };
    if io.bar2_bytes(base, region_size as usize, |_| black_box(0)).is_err() {
        return false;
    }
    if io.bar2_bytes(base, hdr.len(), |i| black_box(hdr[i])).is_err() {
        return false;
    }
    if ent.is_empty() {
        return true;
    }
    let Ok(ent_at) = io.surface_at(surface_off + hdr.len() as u32, ent.len()) else {
        return false;
    };
    io.bar2_bytes(ent_at, ent.len(), |i| black_box(ent[i])).is_ok()
}

#[cfg(not(nv_rs_edu_guest))]
#[inline]
fn pmu_encode_rpc_status(result: Result<NvStatus, NvStatus>) -> u32 {
    match result {
        Ok(NvStatus::OK) => 0,
        Ok(st) => (st.0 & 0x7f).max(1),
        Err(st) => 0x80 | (st.0 & 0x7f),
    }
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn pmu_finish_rpc_status(
    io: &mut PmuIo<'_, '_>,
    gpu_id: u32,
    result: Result<NvStatus, NvStatus>,
) -> u32 {
    let st = pmu_encode_rpc_status(result);
    if st != 0 {
        pmu_handle_if_halted(io, gpu_id);
    }
    st
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn pmu_acquire_fixed_surface(
    io: &mut PmuIo<'_, '_>,
    gpu_id: u32,
    surface: pmu_fbq::FixedSurface,
) -> u32 {
    let acquire = {
        let transport = field!(io, transport);
        transport.try_acquire_fixed_surface(io, surface)
    };
    pmu_finish_rpc_status(io, gpu_id, acquire)
}

/// Ensures same-session PMU voltage authority is intact with zero unretired live
/// `VOLT_SET_VOLTAGE` or `VOLT_RAIL` group `SET` commands, running at most one bounded
/// non-blocking interrupt service pass when held (stock divergence SD-47).
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn pmu_acquire_voltage_authority(io: &mut PmuIo<'_, '_>, gpu_id: u32) -> u32 {
    let acquire = {
        let transport = field!(io, transport);
        transport.try_acquire_voltage_set(io)
    };
    pmu_finish_rpc_status(io, gpu_id, acquire)
}

/// Reads the live `(VID0_PWM_0, VID0_PWM_1)` register pair in order, substituting
/// `u32::MAX` on bus error so PWM decoders treat unreadable hardware as invalid.
#[inline]
fn read_vid0_pwm_pair(regs: &mut LockedGpuRegisters) -> (u32, u32) {
    let pwm0 = regs
        .read32(nv_rs_core::gpu::gv100_p0_boost::VID0_PWM_0)
        .unwrap_or(u32::MAX);
    let pwm1 = regs
        .read32(nv_rs_core::gpu::gv100_p0_boost::VID0_PWM_1)
        .unwrap_or(u32::MAX);
    (pwm0, pwm1)
}

#[inline(never)]
fn read_vid0_pwm_with_retry(regs: &mut LockedGpuRegisters) -> (u32, u32) {
    let mut pair = read_vid0_pwm_pair(regs);
    // _nv059253rm (0xa8a21f–0xa8a24c) reports duty and completion separately.
    for _ in 0..3 {
        let sample = pmu_volt::PwmVoltScale::STANDARD.decode_sample(pair.0, pair.1);
        if !matches!(sample, pmu_volt::VidPwmSample::Pending(_)) {
            break;
        }
        // SAFETY: the delay takes a scalar and has no memory-safety preconditions.
        unsafe { nv_rs_os_busy_us(100) };
        pair = read_vid0_pwm_pair(regs);
    }
    pair
}

#[cfg(not(nv_rs_edu_guest))]
#[inline]
fn pmu_read_vid_pwm(io: &mut PmuIo<'_, '_>, restoring: bool) -> Option<(u32, u32)> {
    let (pwm0, pwm1) = read_vid0_pwm_with_retry(io.registers);
    let pwm = pmu_volt::PwmVoltScale::STANDARD.decode_sample(pwm0, pwm1).settled()?;
    if restoring && pwm.period != nv_rs_core::gpu::gv100_p0_boost::P0_VID_PERIOD {
        return None;
    }
    Some((pwm.period, pwm.rail_uv))
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn pmu_exec_boardobjgrp_rpc(
    io: &mut PmuIo<'_, '_>,
    gpu_id: u32,
    rpc: &mut [u8],
    scratch_bytes: usize,
    fixed_surface: Option<pmu_fbq::FixedSurface>,
) -> (u32, pmu_fbq::PmuFanLoadReply) {
    let (result, reply) = {
        let transport = field!(io, transport);
        let outcome = transport.execute_with_scratch_outcome(
            io,
            if nv_rs_core::gpu::pmu_vfe::is_gv100_vfe_load(rpc) {
                pmu_fbq::Queue::High
            } else {
                pmu_fbq::Queue::Low
            },
            rpc,
            scratch_bytes,
            fixed_surface,
        );
        let reply = pmu_fbq::classify_pmu_fan_load_reply(outcome, transport.has_failed());
        (outcome.status, reply)
    };
    (pmu_finish_rpc_status(io, gpu_id, result), reply)
}

/// Requires a published, full, regular `AckOk` reply from the PMU. An unclean
/// or private short reply whose untouched caller status stayed `0` becomes
/// `0xc0` (`Err(INVALID_STATE)`) and checks for a PMU halt (stock divergence SD-28).
#[cfg(not(nv_rs_edu_guest))]
fn pmu_require_clean_reply(
    io: &mut PmuIo<'_, '_>,
    gpu_id: u32,
    st: u32,
    reply: pmu_fbq::PmuFanLoadReply,
) -> u32 {
    if st != 0 {
        return st;
    }
    if reply == pmu_fbq::PmuFanLoadReply::AckOk {
        return 0;
    }
    pmu_finish_rpc_status(io, gpu_id, Err(pmu_fbq::INVALID_STATE))
}

/// Requires a full, regular `AckOk` reply (SD-28). The PERF startup LOAD uses HPQ (SD-219).
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn pmu_exec_clean_rpc(io: &mut PmuIo<'_, '_>, gpu_id: u32, rpc: &mut [u8]) -> u32 {
    let (st, reply) = pmu_exec_boardobjgrp_rpc(io, gpu_id, rpc, 0, None);
    pmu_require_clean_reply(io, gpu_id, st, reply)
}

/// Sends one board object group RPC. Returns the status, and whether the reply
/// was complete and clean, which the status does not say (stock divergence SD-142).
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn pmu_exec_unit_grp_rpc(
    io: &mut PmuIo<'_, '_>,
    gpu_id: u32,
    unit_id: u8,
    class_id: u8,
    copy_out: bool,
    scratch_bytes: usize,
) -> (u32, pmu_fbq::PmuFanLoadReply) {
    let fixed_surface = if copy_out {
        None
    } else {
        pmu_fbq::FixedSurface::of_group_set(unit_id, class_id)
    };
    let mut rpc = pmu_volt::build_unit_boardobjgrp_rpc(unit_id, class_id, copy_out);
    pmu_exec_boardobjgrp_rpc(io, gpu_id, &mut rpc, scratch_bytes, fixed_surface)
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn pmu_exec_volt_grp_rpc(
    io: &mut PmuIo<'_, '_>,
    gpu_id: u32,
    class_id: u8,
    copy_out: bool,
    scratch_bytes: usize,
) -> u32 {
    let (st, reply) = pmu_exec_unit_grp_rpc(
        io,
        gpu_id,
        pmu_volt::UNIT_VOLT,
        class_id,
        copy_out,
        scratch_bytes,
    );
    pmu_require_clean_reply(io, gpu_id, st, reply)
}

/// Uploads `THERM_DEVICE[0]` (internal GPU TSENSE, `0x22`) and `THERM_CHANNEL[0..16]`
/// (`0x23`, bound to `THERM_DEVICE[0]`) to `RM_PMU_UNIT_THERM` (`0x14`).
///
/// Required before `VOLT_LOAD` whenever `PWR_DEVICE_BA14HW` + `PWR_EQUATION_LEAKAGE`
/// are active (`v100_pmu_power=1`): after `VOLT_SET_VOLTAGE` updates the rail, PMGR
/// invokes `voltRailGetLeakage` (`0x258bf`) -> `pwrEquationLeakageEvaluate` (`0x19b1a`),
/// which halts at `0x19b80` if `Therm.thermChannels[thermChannelIdx]` is absent.
///
/// The channel that the fan policy names gets its ROM row, as in stock. The other
/// slots keep the startup row (stock divergence SD-132). Stock sends each group
/// once per open, so nothing is sent again once the PMU has accepted both.
///
/// Returns the status for the voltage load, and the first reply that was not a clean OK.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_pmu_therm_load(
    io: &mut PmuIo<'_, '_>,
    gpu_id: u32,
) -> (u32, pmu_fbq::PmuFanLoadReply) {
    let accepted = pmu_fbq::PmuFanLoadReply::AckOk;
    if *field!(io, therm_loaded) {
        return (0, accepted);
    }
    let not_sent = |st| (st, pmu_fbq::PmuFanLoadReply::Rejected(st));
    // stock divergence SD-142: write neither group while the PMU may still read
    // one of them for an earlier SET that has no answer.
    for surface in [
        pmu_fbq::FixedSurface::ThermDeviceSet,
        pmu_fbq::FixedSurface::ThermChannelSet,
    ] {
        let acquire_st = pmu_acquire_fixed_surface(io, gpu_id, surface);
        if acquire_st != 0 {
            return not_sent(acquire_st);
        }
    }
    let mut td_hdr = [0u8; pmu_volt::THERM_DEVICE_HDR_BYTES];
    pmu_volt::write_therm_device_grp_hdr(&mut td_hdr, 0x01);
    let mut td_ent = [0u8; pmu_volt::THERM_DEVICE_ENTRY_BYTES];
    pmu_volt::write_therm_device_gpu_entry(&mut td_ent);
    if !pmu_stage_volt_group(
        io,
        pmu_volt::SS_OFF_THERM_DEVICE_SET,
        pmu_volt::SS_SIZE_THERM_DEVICE_SET,
        &td_hdr,
        &td_ent,
    ) {
        return not_sent(0x86);
    }
    let (td_st, td_reply) = pmu_exec_unit_grp_rpc(
        io,
        gpu_id,
        pmu_volt::UNIT_THERM,
        pmu_volt::CLASS_THERM_DEVICE,
        false,
        pmu_volt::THERM_DEVICE_ENTRY_BYTES,
    );
    if td_st != 0 {
        return (td_st, td_reply);
    }

    let mask = (1u32 << pmu_volt::THERM_CHANNEL_SLOTS) - 1;
    let mut tc_hdr = [0u8; pmu_volt::THERM_CHANNEL_HDR_BYTES];
    pmu_volt::write_therm_channel_grp_hdr(&mut tc_hdr, mask);
    if !pmu_stage_volt_group(
        io,
        pmu_volt::SS_OFF_THERM_CHANNEL_SET,
        pmu_volt::SS_SIZE_THERM_CHANNEL_SET,
        &tc_hdr,
        &[],
    ) {
        return not_sent(0x87);
    }
    let mut startup_row = [0u8; pmu_volt::THERM_CHANNEL_ENTRY_BYTES];
    pmu_volt::write_therm_channel_device_entry(&mut startup_row, 0);
    // The image is gone at teardown, which may have to send the groups, so the row is kept.
    if let Some(vb) = field!(io, pmu_vbios).as_ref().and_then(PmuVbios::tables) {
        *field!(io, fan_channel_row) = vb.gv100_fan_policy_channel_row();
    }
    let fan_row = *field!(io, fan_channel_row);
    let mut slot = 0usize;
    while slot < pmu_volt::THERM_CHANNEL_SLOTS {
        let off = pmu_volt::SS_OFF_THERM_CHANNEL_SET
            + (pmu_volt::THERM_CHANNEL_HDR_BYTES + slot * pmu_volt::THERM_CHANNEL_ENTRY_BYTES)
                as u32;
        let tc_ent = match &fan_row {
            Some((channel, row)) if usize::from(*channel) == slot => row,
            _ => &startup_row,
        };
        let ok = io
            .surface_at(off, tc_ent.len())
            .and_then(|at| io.bar2_bytes(at, tc_ent.len(), |i| black_box(tc_ent[i])))
            .is_ok();
        if !ok {
            return not_sent(0x87);
        }
        slot += 1;
    }
    let (tc_st, tc_reply) = pmu_exec_unit_grp_rpc(
        io,
        gpu_id,
        pmu_volt::UNIT_THERM,
        pmu_volt::CLASS_THERM_CHANNEL,
        false,
        pmu_volt::THERM_CHANNEL_ENTRY_BYTES,
    );
    let reply = if td_reply == accepted { tc_reply } else { td_reply };
    let loaded = reply == accepted;
    *field!(io, therm_loaded) = loaded;
    if let Some((channel, row)) = fan_row
        && loaded
    {
        // SAFETY: the logger consumes only scalar values.
        unsafe { nv_rs_pmu_power_log(gpu_id, 11, u32::from(channel), u32::from(row[0x25]), 0) };
    }
    (tc_st, reply)
}

/// The fan session of one GPU and one PMU session, from before the first fan command
/// to the confirmed PMU stop. Whether FAN_LOAD(1) was accepted, or got no usable
/// answer, is the `PmuFanOwnership` that `cooling` keeps on the transport.
#[cfg(not(nv_rs_edu_guest))]
struct FanSession {
    cooling: fan_cooler::Gv100CoolingSession,
    /// The registers behind the cooler rows, as read at open.
    words: gv100_pmu_tables::Gv100FanCoolerWords,
    /// A fan group or FAN_LOAD(1) was sent to the PMU in this session.
    posted: bool,
    /// The slots of the cooler group that the PMU accepted in this session, 0 without one.
    coolers: u32,
    /// The cooler as reported to the fan controls, after FAN_LOAD(1) succeeds.
    report: Option<gv100_pmu_tables::Gv100FanCoolerReport>,
    /// The last answer to the status query, or why there is none. `None` before the first.
    status: Option<Result<gv100_pmu_tables::Gv100FanCoolerStatus, u32>>,
}

/// Why a GV100 gets no fan session, and so no fan command.
#[cfg(not(nv_rs_edu_guest))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NoFanSession {
    /// The ROM says that the board has no fan.
    Passive,
    /// The ROM tables are not ones that we can use (SD-144).
    Unknown,
    /// The ROM names a usable fan, but its registers could not be read or rejected it (SD-185).
    RegisterUnreadable,
    /// Nothing is known: no ROM tables in memory, or a transport that is not ours.
    Missing,
}

/// Starts the fan session of a board with a fan that we can drive, before the first
/// fan command. The registers are read only when the ROM tables alone do not rule a
/// session out.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn pmu_fan_session_open(io: &mut PmuIo<'_, '_>) -> Result<(), NoFanSession> {
    use NoFanSession::{Missing, Passive, RegisterUnreadable, Unknown};
    use fan_cooler::VbiosCoolingConfig::{self, Active, ConfirmedPassive};
    use gv100_pmu_tables::{Gv100FanCoolerWords, Vbios};
    let usable = |vb: &Vbios<'_>, mut words: Gv100FanCoolerWords| {
        let summary = vb.gv100_fan_table_summary(&mut words);
        match VbiosCoolingConfig::from_summary(summary) {
            Active { sci_fan: true } => Ok((words, summary)),
            ConfirmedPassive => Err(Passive),
            _ => Err(Unknown),
        }
    };
    // A second open must not forget what the first one posted.
    if field!(io, fan).is_some() {
        return Ok(());
    }
    let image = field!(io, pmu_vbios);
    let vb = image.as_ref().and_then(PmuVbios::tables).ok_or(Missing)?;
    usable(&vb, Gv100FanCoolerWords::ASSUMED)?;
    let words = vb
        .read_gv100_fan_cooler_words(io.registers)
        .flatten()
        .ok_or(RegisterUnreadable)?;
    let (words, summary) = usable(&vb, words).map_err(|_| RegisterUnreadable)?;
    let transport = field!(io, transport);
    let mut cooling = fan_cooler::Gv100CoolingSession::new(transport, io).ok_or(Missing)?;
    cooling.set_vbios(transport, io, summary).map_err(|_| Missing)?;
    *field!(io, fan) = Some(FanSession { cooling, words, posted: false, coolers: 0, report: None, status: None });
    Ok(())
}

/// Returns `false` when this board has an active PMU-controlled fan session and
/// the PMU transport has already failed (for example after a Falcon halt, stock
/// divergence SD-185). Passive boards, unknown tables, and `v100_fan_control=0`
/// have no fan session and keep their fallback.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn pmu_fan_startup_pmu_alive(io: &PmuIo<'_, '_>) -> bool {
    field!(io, fan).is_none() || !field!(io, transport).has_failed()
}

/// Turns the fan control of the PMU on and logs the result. False: the first open has to
/// fail: any status but 0 and 0x56 (stock's rule, `0x5dc4d8`; for THERM see SD-185), or a timeout.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_pmu_fan_start(io: &mut PmuIo<'_, '_>) -> bool {
    // SAFETY: the locked GPU registers provide the live PCI token.
    let gpu_id = unsafe { nv_rs_pci_gpu_id(io.registers.pci_token()) };
    let session = pmu_fan_session_open(io);
    if session == Err(NoFanSession::Passive) {
        return true;
    }
    // SAFETY: the parameter getter takes no arguments and only reads a flag.
    let wanted = unsafe { nv_rs_v100_fan_control() };
    let (step, status) = match session {
        _ if !wanted => {
            *field!(io, fan) = None;
            (0, pmu_fbq::NOT_SUPPORTED.0)
        }
        Ok(()) => pmu_fan_start_commands(io, gpu_id),
        // stock divergence SD-185: without the tables only a card whose own devinit left the fan
        // controller off goes on. A failed read counts as on.
        Err(NoFanSession::Missing) => {
            let source = io.registers.read32(fan_cooler::NV_PGC6_SCI_FAN_CFG0).unwrap_or(u32::MAX);
            let on = source & fan_cooler::SCI_FAN_CFG0_ENABLE != 0;
            (1, if on { pmu_fbq::INVALID_STATE.0 } else { pmu_fbq::NOT_SUPPORTED.0 })
        }
        Err(NoFanSession::RegisterUnreadable) => (2, pmu_fbq::INVALID_STATE.0),
        Err(NoFanSession::Unknown | NoFanSession::Passive) => (2, pmu_fbq::NOT_SUPPORTED.0),
    };
    let status_ok = status == 0 || (status == pmu_fbq::NOT_SUPPORTED.0 && step != 3);
    if !status_ok || (status != 0 && field!(io, fan).is_some()) {
        pmu_handle_if_halted(io, gpu_id);
    }
    let goes_on = status_ok && pmu_fan_startup_pmu_alive(io);
    // SAFETY: the logger consumes only scalar values.
    unsafe { nv_rs_fan_start_log(gpu_id, step, status, !goes_on) };
    goes_on
}

/// The commands of `_nv027073rm` in its order, up to the first that fails: coolers, policies,
/// FAN_LOAD(1). The THERM groups come first, because a policy names a THERM channel. Returns
/// the last step tried (3 to 6) and its status.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn pmu_fan_start_commands(io: &mut PmuIo<'_, '_>, gpu_id: u32) -> (u32, u32) {
    // The voltage load sent them, unless it is off or ended early.
    let (mut step, mut status) = (3, runtime_pmu_therm_load(io, gpu_id).1.status());
    let Some(mut fan) = field!(io, fan).take() else {
        return (3, pmu_fbq::INVALID_STATE.0);
    };
    let initial = gv100_pmu_tables::Gv100FanPolicyGroupMode::InitialRomV1;
    for mode in [None, Some(initial)] {
        if status == 0 {
            step += 1;
            status = pmu_fan_group_set(io, gpu_id, &mut fan, mode).status();
        }
    }
    if status == 0 {
        step += 1;
        status = pmu_fan_load_on(io, &mut fan);
    }
    // Kept after a failure too: the fan close needs to know what was posted.
    *field!(io, fan) = Some(fan);
    // 0x56 lets the open go on only as an answer of the PMU, not if the command was never sent.
    if status == pmu_fbq::NOT_SUPPORTED.0 && !field!(io, transport).last_execute_published() {
        status |= 0x8000_0000;
    }
    (step, status)
}

/// Sends FAN_LOAD(1) and returns its status. It counts as posted even if the PMU refused it:
/// whether the PMU's fan loop can run then is not known, so the fan close has to follow.
#[cfg(not(nv_rs_edu_guest))]
fn pmu_fan_load_on(io: &mut PmuIo<'_, '_>, fan: &mut FanSession) -> u32 {
    let transport = field!(io, transport);
    let status = fan.cooling.load_pmu_fan(transport, io).status();
    fan.posted |= transport.last_execute_published();
    if status == 0 {
        fan.report = field!(io, pmu_vbios)
            .as_ref()
            .and_then(PmuVbios::tables)
            .and_then(|vb| vb.gv100_fan_cooler_report(fan.coolers.trailing_zeros() as u8, fan.words));
    }
    status
}

/// Stages one fan group from the VBIOS image and sends its SET: the policies in
/// `mode`, or the coolers without one. `Rejected(0x84)`: not staged, nothing sent.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn pmu_fan_group_set(
    io: &mut PmuIo<'_, '_>,
    gpu_id: u32,
    fan: &mut FanSession,
    mode: Option<gv100_pmu_tables::Gv100FanPolicyGroupMode>,
) -> pmu_fbq::PmuFanLoadReply {
    // stock divergence SD-135: no policies for coolers that the PMU does not have.
    if mode.is_some() && fan.coolers == 0 {
        return pmu_fbq::PmuFanLoadReply::Rejected(pmu_fbq::INVALID_STATE.0);
    }
    // stock divergence SD-142: not while the PMU may still read the area.
    let surface = match mode {
        None => pmu_fbq::FixedSurface::FanCoolerSet,
        Some(_) => pmu_fbq::FixedSurface::FanPolicySet,
    };
    let acquire_st = pmu_acquire_fixed_surface(io, gpu_id, surface);
    if acquire_st != 0 {
        return pmu_fbq::PmuFanLoadReply::Rejected(acquire_st);
    }
    let mut staged = None;
    if let Some(vb) = field!(io, pmu_vbios).as_ref().and_then(PmuVbios::tables) {
        let sink = |at, bytes: &[u8]| pmu_fbq::Io::surface_write(io, at, bytes).ok();
        staged = match mode {
            None => vb.stage_gv100_fan_cooler_group(fan.words, sink),
            Some(mode) => vb.stage_gv100_fan_policy_group(mode, sink),
        };
    }
    let Some(staged) = staged else {
        return pmu_fbq::PmuFanLoadReply::Rejected(0x84);
    };
    let (_, reply) = pmu_exec_unit_grp_rpc(
        io,
        gpu_id,
        pmu_fbq::PMU_UNIT_FAN,
        staged.group().class,
        false,
        staged.row_bytes(),
    );
    fan.posted |= field!(io, transport).last_execute_published();
    if mode.is_none() && reply == pmu_fbq::PmuFanLoadReply::AckOk {
        fan.coolers = staged.mask();
    }
    reply
}

/// Shows the state of the fan in hwmon, as `fan1_input` and `pwm1`. `None` clears both.
#[cfg(not(nv_rs_edu_guest))]
fn show_fan_in_hwmon(gpu_id: u32, cooler: Option<gv100_pmu_tables::Gv100FanCoolerStatus>) {
    // NV_RS_HWMON_FAN_VALID_PWM and _RPM of hwmon_adapter.h.
    const PWM_AND_RPM: u32 = 1 << 0 | 1 << 1;
    // The current duty. Stock's fan level is another number on a board whose policy sets a speed:
    // rpm / maximum rpm (`_nv013269rm` `0x466238`).
    let (mask, pwm, rpm) = cooler.map_or((0, 0, 0), |cooler| {
        (PWM_AND_RPM, fan_cooler::fxp16_to_hwmon_pwm(cooler.pwm_current), cooler.rpm)
    });
    // SAFETY: the C side takes scalars, finds the sensor by the ID and holds only its own spinlocks.
    unsafe { nv_rs_hwmon_update_fan(gpu_id, mask, pwm, rpm) };
}

/// Publish the cooler and a pending status before the opener can see them (stock divergence SD-187).
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_pmu_fan_on_active(io: &mut PmuIo<'_, '_>) -> bool {
    if !pmu_fan_startup_pmu_alive(io) {
        return false;
    }
    if let Some(fan) = field!(io, fan).as_ref() {
        // SAFETY: the locked registers provide a live PCI token.
        let gpu_id = unsafe { nv_rs_pci_gpu_id(io.registers.pci_token()) };
        let generation = crate::rmapi_node::live_fan::live_fan_generation(gpu_id);
        publish_fan_to_rm(gpu_id, generation, fan, Err(pmu_fbq::TIMEOUT.0));
    }
    true
}

/// Publishes a cooler and its latest result after successful fan control and runtime activation.
#[cfg(not(nv_rs_edu_guest))]
fn publish_fan_to_rm(
    gpu_id: u32,
    generation: Option<u32>,
    fan: &FanSession,
    status: Result<gv100_pmu_tables::Gv100FanCoolerStatus, u32>,
) {
    use crate::rmapi_node::live_fan;
    let (Some(report), Some(generation)) = (fan.report, generation) else {
        return;
    };
    // Preserve clean RM statuses. Translate pending requests and uncertain timeouts without
    // trusting the error codes from other uncertain replies (stock divergence SD-187).
    let error = |code: u32| match code {
        0x63 | 0x8000_0065 => pmu_fbq::TIMEOUT,
        1..0x80 | 0xffff => NvStatus(code),
        _ => pmu_fbq::INVALID_STATE,
    };
    let sample = status.map(|cooler| report.status(&cooler)).map_err(error);
    // The status first: a client must not find a cooler without one.
    live_fan::publish_live_fan_status(gpu_id, generation, status.ok().map(|cooler| cooler.pwm_current), sample);
    live_fan::publish_live_fan_info(gpu_id, generation, Some(report.identity));
}

/// Asks the PMU for the state of the cooler, keeps the answer in the fan session and shows it
/// in hwmon and NVML. Without a session there is nothing to ask. Runs once a second, where stock asks
/// when a client does; its timer poller is off on a GV100 (stock divergence SD-187).
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_pmu_fan_status(io: &mut PmuIo<'_, '_>) {
    let Some(mut fan) = field!(io, fan).take() else {
        return;
    };
    // SAFETY: the locked GPU registers provide the live PCI token.
    let gpu_id = unsafe { nv_rs_pci_gpu_id(io.registers.pci_token()) };
    let generation = crate::rmapi_node::live_fan::live_fan_generation(gpu_id);
    let status = pmu_fan_cooler_status(io, gpu_id, &fan);
    show_fan_in_hwmon(gpu_id, status.ok());
    publish_fan_to_rm(gpu_id, generation, &fan, status);
    if fan.status.map(Result::err) != Some(status.err()) {
        let (rpm, pwm) = status.map_or((0, 0), |cooler| (cooler.rpm, cooler.pwm_requested));
        // SAFETY: the logger consumes only scalar values.
        unsafe { nv_rs_pmu_power_log(gpu_id, 13, status.err().unwrap_or(0), rpm, pwm) };
    }
    fan.status = Some(status);
    *field!(io, fan) = Some(fan);
}

/// One status query for the coolers that the PMU accepted (`_nv017936rm` `0x941ef0`,
/// `_nv012207rm` `0x941d5d`). Returns the row of the first one: no known board has two.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn pmu_fan_cooler_status(
    io: &mut PmuIo<'_, '_>,
    gpu_id: u32,
    fan: &FanSession,
) -> Result<gv100_pmu_tables::Gv100FanCoolerStatus, u32> {
    use gv100_pmu_tables::{
        GV100_FAN_COOLER_STATUS_GROUP as GROUP, GV100_FAN_COOLER_STATUS_ROW_BYTES as ROW, GV100_FAN_HEADER_BYTES,
    };
    // Nothing is sent to a halted PMU, or without a confirmed FAN_LOAD(1).
    let ready = !pmu_handle_if_halted(io, gpu_id)
        && fan.coolers != 0
        && fan.cooling.cooling_confirmed(field!(io, transport), io);
    if !ready {
        return Err(pmu_fbq::INVALID_STATE.0);
    }
    let claim = field!(io, space).claim_surface().ok_or(0x84u32)?;
    // A cancelled LPQ request keeps its slot and may still write its output (SD-187, SD-219).
    let settled = field!(io, transport).try_settle_timeouts(io);
    let settle_st = pmu_finish_rpc_status(io, gpu_id, settled);
    if settle_st != 0 {
        return Err(settle_st);
    }
    let surface = pmu_fbq::FixedSurface::FanCoolerStatus;
    if field!(io, transport).is_fixed_surface_held(surface) {
        return Err(pmu_fbq::STATE_IN_USE.0);
    }
    // Clears the rows too, so that an old one cannot pass for an answer.
    let header = gv100_pmu_tables::gv100_fan_group_header(GROUP.class, fan.coolers);
    if !pmu_stage_volt_group(io, GROUP.surface, GROUP.region, &header, &[]) {
        return Err(0x84);
    }
    let mut rpc = pmu_volt::build_unit_boardobjgrp_rpc(pmu_fbq::PMU_UNIT_FAN, GROUP.class, true);
    let (_, reply) = pmu_exec_boardobjgrp_rpc(io, gpu_id, &mut rpc, ROW, Some(surface));
    // stock divergence SD-28: no speed from a reply that is not complete and clean.
    if reply != pmu_fbq::PmuFanLoadReply::AckOk {
        return Err(reply.status());
    }
    let at = GV100_FAN_HEADER_BYTES + fan.coolers.trailing_zeros() as usize * ROW;
    let mut row = [0u8; ROW];
    pmu_read_claimed_surface(io, claim, GROUP.surface + at as u32, &mut row).map_err(|_| 0x85u32)?;
    gv100_pmu_tables::Gv100FanCoolerStatus::from_row(&row).ok_or(0x85)
}

/// Ends the fan session before the PMU is detached (`_nv027074rm`): FAN_LOAD(0),
/// then the cooler SET and the policy SET without the ROM v1 byte. A refused
/// FAN_LOAD(0) skips both SETs (`0x45dcc3`), a failed SET does not stop the next
/// (`0x45df9a`). No failure stops the teardown.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn teardown_gv100_pmu_fan(io: &mut PmuIo<'_, '_>) {
    let Some(mut fan) = field!(io, fan).take() else {
        return;
    };
    // SAFETY: the locked GPU registers provide the live PCI token.
    let gpu_id = unsafe { nv_rs_pci_gpu_id(io.registers.pci_token()) };
    // No query follows, so the last speed must not stay.
    show_fan_in_hwmon(gpu_id, None);
    // stock divergence SD-135: also after a GPU open that failed later than the fan session's.
    if fan.posted || fan.cooling.requires_unload(field!(io, transport), io) {
        let mut sets = [u32::MAX; 2];
        let unloaded = {
            let transport = field!(io, transport);
            fan.cooling.unload_pmu_fan(transport, io)
        };
        if unloaded.is_ok() {
            let restore = gv100_pmu_tables::Gv100FanPolicyGroupMode::RestoreRomV1;
            for (st, mode) in sets.iter_mut().zip([None, Some(restore)]) {
                *st = pmu_fan_group_set(io, gpu_id, &mut fan, mode).status();
            }
        } else {
            pmu_handle_if_halted(io, gpu_id);
        }
        let load = unloaded.err().unwrap_or(0);
        // SAFETY: the logger consumes only scalar values.
        unsafe { nv_rs_pmu_power_log(gpu_id, 12, load, sets[0], sets[1]) };
    }
    *field!(io, fan) = Some(fan);
}

fn pmu_surface_at(base: u32, extent: u64, offset: u32, bytes: usize) -> Result<u32, NvStatus> {
    let invalid = NvStatus::INVALID_ARGUMENT;
    let bytes = u32::try_from(bytes).map_err(|_| invalid)?;
    let end = offset.checked_add(bytes).ok_or(invalid)?;
    let at = base.checked_add(offset).ok_or(invalid)?;
    if u64::from(end) > extent || at.checked_add(bytes).is_none() {
        return Err(invalid);
    }
    Ok(at)
}

#[cfg(not(nv_rs_edu_guest))]
fn pmu_read_claimed_surface(
    io: &mut PmuIo<'_, '_>,
    claim: pmu_bar2::SurfaceClaim,
    offset: u32,
    out: &mut [u8],
) -> Result<(), NvStatus> {
    let base = field!(io, space)
        .claimed_surface_offset(claim)
        .ok_or(NvStatus(0x40))?;
    let at = pmu_surface_at(base, io.parts.fixed.surface_bytes, offset, out.len())?;
    io.bar2_read_bytes(at, out)
}

/// Queries live `VOLT_RAIL[0]` status via `BOARDOBJ_GRP_CMD` (`bCopyOut = 1`,
/// `_nv060968rm` `0x9cafa3`, PMU `0x24d8c` -> `0x2499a`) and logs stage 9
/// `(status, max_limit_uv, cur_uv)` so we verify `[pRail + 0x3c] != 0` before any
/// `VOLT_SET_VOLTAGE` RPC touches the VRM.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_pmu_volt_rail_status(
    io: &mut PmuIo<'_, '_>,
    gpu_id: u32,
) -> (u32, Option<pmu_volt::VoltRailStatus>) {
    let Some(claim) = field!(io, space).claim_surface() else {
        // SAFETY: The logger only consumes scalar diagnostics.
        unsafe { nv_rs_pmu_power_log(gpu_id, 9, 0x84, 0, 0) };
        return (0x84, None);
    };
    // Do not overwrite the fixed `0x1e6da0` status buffer while a previously
    // cancelled `VOLT_RAIL` `GET_STATUS` request has not retired. Run at most
    // one bounded interrupt service pass when held so a queued late reply can
    // retire it before staging; bail out with zero BAR2 writes otherwise.
    let acquire_st = pmu_acquire_fixed_surface(io, gpu_id, pmu_fbq::FixedSurface::VoltRailStatus);
    if acquire_st != 0 {
        // SAFETY: `nv_rs_pmu_power_log` only logs scalar diagnostic values.
        unsafe { nv_rs_pmu_power_log(gpu_id, 9, acquire_st, 0, 0) };
        return (acquire_st, None);
    }
    let mut hdr = [0u8; pmu_volt::VOLT_RAIL_STATUS_HDR_BYTES];
    pmu_volt::write_volt_rail_status_grp_hdr(&mut hdr, 0x01);
    if !pmu_stage_volt_group(
        io,
        pmu_volt::SS_OFF_VOLT_RAIL_GET_STATUS,
        pmu_volt::SS_SIZE_VOLT_RAIL_GET_STATUS,
        &hdr,
        &[],
    ) {
        unsafe { nv_rs_pmu_power_log(gpu_id, 9, 0x84, 0, 0) };
        return (0x84, None);
    }
    let mut rpc = pmu_volt::build_volt_boardobjgrp_get_status_rpc(pmu_volt::CLASS_VOLT_RAIL);
    let (st, _) = pmu_exec_boardobjgrp_rpc(
        io,
        gpu_id,
        &mut rpc,
        pmu_volt::VOLT_RAIL_STATUS_ENTRY_BYTES,
        Some(pmu_fbq::FixedSurface::VoltRailStatus),
    );
    if st != 0 {
        unsafe { nv_rs_pmu_power_log(gpu_id, 9, st, 0, 0) };
        return (st, None);
    }
    let mut entry = [0u8; pmu_volt::VOLT_RAIL_STATUS_ENTRY_BYTES];
    let read_ok = pmu_read_claimed_surface(
        io,
        claim,
        pmu_volt::SS_OFF_VOLT_RAIL_GET_STATUS + pmu_volt::VOLT_RAIL_STATUS_HDR_BYTES as u32,
        &mut entry,
    )
    .is_ok();
    if !read_ok {
        unsafe { nv_rs_pmu_power_log(gpu_id, 9, 0x85, 0, 0) };
        return (0x85, None);
    }
    let status = pmu_volt::parse_volt_rail_status_entry(&entry);
    unsafe { nv_rs_pmu_power_log(gpu_id, 9, 0, status.max_limit_uv, status.cur_uv) };
    (0, Some(status))
}

/// Returns `true` when `transport` cannot execute synchronous PMU RPCs (`!is_ready`
/// or permanently `has_failed`).
#[cfg(not(nv_rs_edu_guest))]
#[inline]
fn pmu_transport_unavailable(transport: &pmu_fbq::Transport) -> bool {
    !transport.is_ready() || transport.has_failed()
}

/// Returns `(unusable, has_debt)` for one session's PMU transport:
/// `unusable` covers unready (`shut_down`), already-latched failure (`has_failed`,
/// including any previously latched Falcon halt), or same-object lost voltage authority;
/// `has_debt` covers any unretired live `VOLT_SET_VOLTAGE` (`0x0e/0x02`) or held
/// `FixedSurface::VoltRailSet` (`0x0e/0x00` class `0x12`).
///
/// Same-session transport observation only (stock divergence SD-47): does not establish
/// cross-session authority across a replacement `Transport` instance.
#[cfg(not(nv_rs_edu_guest))]
#[inline]
fn pmu_volt_transport_state(transport: &pmu_fbq::Transport) -> (bool, bool) {
    let unusable = pmu_transport_unavailable(transport) || transport.has_lost_voltage_authority();
    let has_debt = transport.has_unretired_voltage_mutation_or_rail_set();
    (unusable, has_debt)
}

/// Returns `true` iff `transport` is ready, not failed, has not lost same-session
/// voltage authority, and holds zero unretired live or rail-group voltage mutations
/// (stock divergence SD-47).
#[cfg(not(nv_rs_edu_guest))]
#[inline]
fn pmu_volt_transport_is_clean(transport: &pmu_fbq::Transport) -> bool {
    let (unusable, has_debt) = pmu_volt_transport_state(transport);
    !unusable && !has_debt
}

/// Reads [`pmu_volt_transport_is_clean`] for `io`'s PMU transport.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn pmu_volt_transport_clean(io: &mut PmuIo<'_, '_>) -> bool {
    let transport = field!(io, transport);
    pmu_volt_transport_is_clean(transport)
}

/// Reads `(unusable, has_debt)` from `io`'s PMU transport through [`pmu_volt_transport_state`].
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn pmu_volt_transport_flags(io: &mut PmuIo<'_, '_>) -> (bool, bool) {
    let transport = field!(io, transport);
    pmu_volt_transport_state(transport)
}

/// Checks same-session transport usability and Falcon halt status at voltage-entry
/// boundaries, preserving the short circuit (skipping `CPUCTL` read when already
/// unusable). Returns `None` if unusable or halted; otherwise `Some(has_debt)`
/// (stock divergence SD-47).
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn pmu_volt_entry_debt_if_usable(io: &mut PmuIo<'_, '_>, gpu_id: u32) -> Option<bool> {
    let (unusable, has_debt) = pmu_volt_transport_flags(io);
    if unusable || pmu_handle_if_halted(io, gpu_id) {
        None
    } else {
        Some(has_debt)
    }
}

/// Projects `parts_ptr` directly to a shared reference to the session's `pmu_fbq::Transport`
/// without creating a whole-`Persist` reference (avoiding aliasing concurrent `&mut` borrows
/// of sibling `tick_aux` fields) and scopes the borrow strictly to `f` (shared with
/// outer runtime clock-authority callers).
#[cfg(not(nv_rs_edu_guest))]
#[inline]
fn with_parts_transport<R>(
    parts_ptr: *mut Parts<'_>,
    f: impl FnOnce(&pmu_fbq::Transport) -> R,
) -> R {
    // SAFETY: `parts_ptr` points to the live `Parts` owned by the enclosing runtime tick frame,
    // and its `persist` `NonNull<Persist>` stays initialized for the full session lifetime;
    // projecting directly to `transport` avoids aliasing sibling `tick_aux` borrows, and the
    // reference cannot outlive `f`.
    f(unsafe { &(*(*parts_ptr).persist.as_ptr()).transport })
}

/// Returns `true` iff the current session's PMU transport is usable and has zero unretired
/// voltage-mutating commands (stock divergence SD-47). Used by
/// `runtime_pmu_volt_ensure_for_ndiv` while holding `parts_ptr` alongside sibling `tick_aux`
/// borrows.
#[cfg(not(nv_rs_edu_guest))]
#[inline]
fn pmu_volt_cached_uv_eligible(parts_ptr: *mut Parts<'_>) -> bool {
    with_parts_transport(parts_ptr, pmu_volt_transport_is_clean)
}

/// Extracts a raw status code from a strict voltage RPC `Result`, ensuring any `Err`
/// maps to a non-zero code.
#[cfg(not(nv_rs_edu_guest))]
#[inline]
fn pmu_volt_raw_status(res: Result<NvStatus, NvStatus>) -> u32 {
    match res {
        Ok(st) => st.0,
        Err(st) if st.0 != 0 => st.0,
        Err(_) => pmu_fbq::INVALID_STATE.0,
    }
}

/// Executes one synchronous `RM_PMU_UNIT_VOLT` inline RPC (`0x0e/0x02` or `0x0e/0x04`)
/// and requires a published `ReplyCopy::CallerFull` reply with clean MSGQ framing before
/// returning `Ok(NvStatus::OK)` (stock divergence SD-47, reusing `ExecuteOutcome` /
/// `ReplyCopy` from SD-28). Preserves `Ok(fw_status)` vs `Err(provider_err)` provenance
/// from `Transport::execute_outcome` and checks `pmu_handle_if_halted` on any non-OK result.
///
/// Returns `(status, published, clean_reply)` where `clean_reply` is `true` iff the
/// reply completed with `CallerFull` and `!irregular`.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn pmu_exec_volt_rpc_strict(
    io: &mut PmuIo<'_, '_>,
    gpu_id: u32,
    rpc: &mut [u8],
) -> (Result<NvStatus, NvStatus>, bool, bool) {
    let outcome = {
        let transport = field!(io, transport);
        transport.execute_outcome(io, rpc)
    };
    let clean_reply =
        outcome.published && outcome.reply_copy.is_caller_full() && !outcome.irregular;
    let status = match outcome.status {
        Ok(NvStatus::OK) if !clean_reply => Err(pmu_fbq::INVALID_STATE),
        other => other,
    };
    if !matches!(status, Ok(NvStatus::OK)) {
        pmu_handle_if_halted(io, gpu_id);
    }
    (status, outcome.published, clean_reply)
}

#[cfg(not(nv_rs_edu_guest))]
#[inline]
fn volt_bounds_allow(io: &PmuIo<'_, '_>, lo: u32, hi: u32) -> bool {
    field!(io, vbios_volt_bounds).is_some_and(|(min, max)| min <= lo && hi <= max)
}

#[cfg(not(nv_rs_edu_guest))]
#[inline]
fn volt_rollback_profile_allowed(io: &PmuIo<'_, '_>, loaded: bool, target_uv: u32) -> bool {
    *field!(io, vbios_standard_pwm)
        && (!loaded || *field!(io, volt_standard_loaded))
        && volt_bounds_allow(io, target_uv, target_uv)
}

/// Initializes `io.volt_rpc_buf` for a `VOLT_SET_VOLTAGE` (`0x0e/0x02`) request targeting
/// `target_uv` on rail 0 and executes it through [`pmu_exec_volt_rpc_strict`]
/// (stock divergence SD-47).
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn pmu_exec_volt_set_strict(
    io: &mut PmuIo<'_, '_>,
    gpu_id: u32,
    target_uv: u32,
) -> (Result<NvStatus, NvStatus>, bool, bool) {
    if !volt_rollback_profile_allowed(io, true, target_uv) {
        return (Err(pmu_fbq::INVALID_STATE), false, false);
    }
    let rpc = field!(io, volt_rpc_buf);
    pmu_volt::init_volt_set_voltage_rpc(rpc, pmu_volt::VOLT_CLIENT_PERF_CORE_VF_SEQ, 0, target_uv);
    pmu_exec_volt_rpc_strict(io, gpu_id, rpc)
}

/// Merges `uv` into a conservative optional upper-bound voltage accumulator.
#[cfg(not(nv_rs_edu_guest))]
#[inline]
fn pmu_volt_record_upper_uv(upper: &mut Option<u32>, uv: u32) {
    *upper = Some(upper.map_or(uv, |cur| cur.max(uv)));
}

/// Queries the live LOGIC rail voltage via `VOLT_RAIL_GET_VOLTAGE` RPC (`unit=0x0e, func=4`)
/// returning `(rpc_status, Some(uv))` when the reading is within `[500 mV, 1200 mV]` on a
/// published full-copy, clean-framed reply (stock divergence SD-47).
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_pmu_volt_get_live_uv_status(io: &mut PmuIo<'_, '_>, gpu_id: u32) -> (u32, Option<u32>) {
    let blocked = {
        let transport = field!(io, transport);
        pmu_transport_unavailable(transport)
    };
    if blocked {
        return (pmu_fbq::INVALID_STATE.0, None);
    }
    let mut get_rpc = pmu_volt::build_volt_rail_get_voltage_rpc(0);
    let (st_res, _, _) = pmu_exec_volt_rpc_strict(io, gpu_id, &mut get_rpc);
    let st = pmu_volt_raw_status(st_res);
    let uv = if st == 0 {
        let raw = pmu_volt::parse_volt_rail_get_voltage_reply(&get_rpc);
        pmu_volt::is_valid_pmu_live_volt_uv(raw).then_some(raw)
    } else {
        None
    };
    (st, uv)
}

/// Brackets a fresh `VOLT_RAIL_GET_VOLTAGE` read with ordered BAR0 `VID0_PWM_0/1` reads
/// before and after via [`read_vid0_pwm_pair`], corroborating settled numeric agreement via
/// `VerifiedRail::verify_stable` under `PwmVoltScale::STANDARD` and checking unchanged
/// `period()` when `expected_period` is supplied (stock divergence SD-47). Returns
/// `(get_rpc_status, rail_result)`. Raises `highest_uv` to a valid PMU reading, also if the
/// check then fails.
///
/// Scope boundary: `PwmVoltScale::STANDARD` checks numeric readback agreement only and
/// does not establish VBIOS configured period, duty stride, or board identity.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_pmu_volt_sample_verified_status(
    io: &mut PmuIo<'_, '_>,
    gpu_id: u32,
    expected_period: Option<u32>,
    highest_uv: &mut u32,
) -> (
    u32,
    Result<pmu_volt::VerifiedRail, pmu_volt::RailVerifyError>,
) {
    let pwm_before = read_vid0_pwm_pair(io.registers);
    let (st, pmu_uv) = runtime_pmu_volt_get_live_uv_status(io, gpu_id);
    let pwm_after = read_vid0_pwm_pair(io.registers);
    *highest_uv = (*highest_uv).max(pmu_uv.unwrap_or(0));
    let rail = match pmu_volt::VerifiedRail::verify_stable(
        pmu_volt::PwmVoltScale::STANDARD,
        pmu_uv.unwrap_or(0),
        pwm_before,
        pwm_after,
    ) {
        Ok(rail) if expected_period.is_some_and(|period| rail.period() != period) => {
            Err(pmu_volt::RailVerifyError::ChangedPwm)
        }
        other => other,
    };
    (st, rail)
}

/// Builds the [`runtime_pmu_volt_ask`] failure return when a bracketed GET+PWM sample fails:
/// marks the PMU as having answered only if the GET RPC returned `0` and same-session
/// transport authority remains intact and debt-free (stock divergence SD-47).
#[cfg(not(nv_rs_edu_guest))]
#[inline]
fn pmu_volt_failed_sample_ask(
    io: &mut PmuIo<'_, '_>,
    get_st: u32,
    upper_debt_uv: Option<u32>,
) -> (Option<u32>, Option<u32>, bool) {
    (
        None,
        upper_debt_uv,
        get_st == 0 && pmu_volt_transport_clean(io),
    )
}

/// Returns `true` iff the corroborated interval `(lower_uv, upper_uv)` strictly straddles
/// `target_uv` (`lower_uv < target_uv < upper_uv`), meaning a single-direction `SET` to
/// `target_uv` cannot be proven non-decreasing (upward) or non-increasing (downward)
/// across the full interval (stock divergence SD-47).
#[cfg(not(nv_rs_edu_guest))]
#[inline]
fn pmu_volt_interval_strictly_straddles(rail: pmu_volt::VerifiedRail, target_uv: u32) -> bool {
    rail.lower_uv() < target_uv && target_uv < rail.upper_uv()
}

/// Reports the conservative voltage from a corroborated `VerifiedRail` for one directional
/// step request (stock divergence SD-47): returns `None` on strict interval straddles
/// (`lower_uv < target_uv < upper_uv`) in either direction and on explicit-drop lower-endpoint
/// straddles (`!raise_only && lower_uv == target_uv < upper_uv`); otherwise returns
/// `Some(lower_uv())`.
#[cfg(not(nv_rs_edu_guest))]
#[inline]
fn pmu_volt_report_verified_rail(
    rail: pmu_volt::VerifiedRail,
    target_uv: u32,
    raise_only: bool,
) -> Option<u32> {
    if pmu_volt_interval_strictly_straddles(rail, target_uv)
        || (!raise_only && rail.lower_uv() == target_uv && target_uv < rail.upper_uv())
    {
        None
    } else {
        Some(rail.lower_uv())
    }
}

#[cfg(not(nv_rs_edu_guest))]
#[inline]
fn runtime_vbios_volt_bounds(parts_ptr: *mut Parts<'_>) -> (u32, u32) {
    // SAFETY: called by the runtime tick with the live Parts and its initialized Persist.
    unsafe { (*(*parts_ptr).persist.as_ptr()).vbios_volt_bounds }.unwrap_or_default()
}

/// The tries of `retry_startup_volt` in one session. With its pauses the last one is about 95 s after the first, plus
/// the time that the tries take.
#[cfg(not(nv_rs_edu_guest))]
const START_VOLT_TRIES: u8 = 8;
/// All PMU waits of one tick together after a start that missed its voltage raise: as long as one PMU wait. The thread
/// also serves GR resets and HSHUB updates, whose requesters give up after 5 s. What does not fit waits for a later
/// tick; a clock goes up only after the rail was measured, and down before the rail.
#[cfg(not(nv_rs_edu_guest))]
const TICK_PMU_US: u64 = 4_000_000;
/// The least time that such a tick must have left for a power read, and any tick for its fan query.
#[cfg(not(nv_rs_edu_guest))]
const POWER_READ_US: u64 = 2_000_000;

/// Limits all PMU waits together until it is set to `None`, as it is between the ticks.
#[cfg(not(nv_rs_edu_guest))]
#[inline]
fn set_parts_budget(parts_ptr: *mut Parts<'_>, budget: Option<level_guard::Budget>) {
    // SAFETY: `parts_ptr` points to the live `Parts` of the enclosing runtime tick and its `persist` stays
    // initialized for the full session. Only this thread uses `budget`, and no reference to it is held here.
    unsafe { (*(*parts_ptr).persist.as_ptr()).budget = budget };
}

/// Tries again to raise the rail after a start that sent a voltage but did not measure the raise. Returns `true`
/// only if the rail, measured in this call, is high enough for the clock (stock divergence SD-47). Until then the
/// clocks stay at the cap of the boot rail. A refusal waits like a missing answer. A try that ran out of time
/// goes on in the next one, which starts from the voltage that it measures.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn retry_startup_volt(
    regs: &mut LockedGpuRegisters,
    parts_ptr: *mut Parts<'_>,
    vbios_bounds_packed: u64,
    override_and_ndiv: u64,
    st: &mut RuntimeP0State,
    live_volt_uv: &mut Option<u32>,
) -> bool {
    let now_ns = crate::clock::LinuxClock.monotonic_ns();
    if st.start_volt_tries == 0 || !st.start_volt_pacing.due(now_ns) {
        return false;
    }
    st.start_volt_tries -= 1;
    // With a voltage from before, the call below could return without a measurement.
    *live_volt_uv = None;
    let raised = runtime_pmu_volt_ensure_for_ndiv(
        regs,
        parts_ptr,
        vbios_bounds_packed,
        override_and_ndiv,
        &mut st.pending_pmu_volt,
        live_volt_uv,
        st.card.as_ref(),
    );
    st.start_volt_pacing.record(crate::clock::LinuxClock.monotonic_ns(), raised);
    raised
}

/// The rail voltage for `ndiv`: `v100_p0_volt_uv` if it is set, else what the clock needs, but not below the boot rail
/// that the unload restores. `None` if the VBIOS ceiling is too low for `ndiv`.
#[inline]
fn runtime_rail_uv_for_ndiv(
    (vbios_vmin, vbios_vmax): (u32, u32),
    override_uv: u32,
    pending_pmu_volt: Option<&crate::gpu::PendingPmuVoltRestore>,
    ndiv: u16,
    card: Option<&CardRail>,
) -> Option<u32> {
    if override_uv != 0 {
        let uv = volt_ceiling_uv(override_uv, vbios_vmax);
        return (uv >= vbios_vmin).then_some(uv);
    }
    let base_floor = pending_pmu_volt
        .map_or(vbios_vmin, |p| p.target_uv.max(vbios_vmin))
        .min(vbios_vmax);
    let uv = pmu_volt::required_volt_uv_for_ndiv(ndiv, base_floor, vbios_vmax)?;
    let curve_uv = CardRail::floor_uv(card, ndiv);
    (curve_uv <= pmu_volt::clamp_safe_volt_uv(vbios_vmax)).then(|| uv.max(curve_uv))
}

/// The voltage drop that the retry step of the power limit has to make after a change of the clock: down to `rail_uv`,
/// the rail for the new clock, if the rail is above it. An unknown rail counts as above: that step measures it first
/// and never raises it.
#[inline]
fn waiting_volt_drop(rail_uv: Option<u32>, live_volt_uv: Option<u32>) -> Option<u32> {
    rail_uv.filter(|&rail| live_volt_uv.is_none_or(|live| rail < live))
}

/// Ensures the live LOGIC rail meets the calibrated voltage required for `target_ndiv`,
/// stepping up via PMU VOLT when needed and updating `pending_pmu_volt` + `live_volt_uv`.
/// Returns `false` if the VBIOS ceiling cannot authorize `target_ndiv`, same-session PMU
/// voltage authority is unavailable/held, or the rail step cannot be confirmed. Packs
/// `(vbios_vmin, vbios_vmax)` and `(override_uv, target_ndiv)` into two `u64` registers
/// so the call fits in 6 integer registers with zero stack pushes.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_pmu_volt_ensure_for_ndiv(
    regs: &mut LockedGpuRegisters,
    parts_ptr: *mut Parts<'_>,
    vbios_bounds_packed: u64,
    override_and_ndiv: u64,
    pending_pmu_volt: &mut Option<crate::gpu::PendingPmuVoltRestore>,
    live_volt_uv: &mut Option<u32>,
    card: Option<&CardRail>,
) -> bool {
    let vbios_vmin = (vbios_bounds_packed >> 32) as u32;
    let vbios_vmax = vbios_bounds_packed as u32;
    let override_uv = (override_and_ndiv >> 32) as u32;
    let target_ndiv = override_and_ndiv as u16;
    let Some(dst_v) = runtime_rail_uv_for_ndiv(
        (vbios_vmin, vbios_vmax),
        override_uv,
        pending_pmu_volt.as_ref(),
        target_ndiv,
        card,
    ) else {
        return false;
    };
    if !pmu_volt_cached_uv_eligible(parts_ptr) {
        // stock divergence SD-47: never authorize from cached `live_volt_uv` while
        // same-session voltage authority is unavailable/lost or a live/rail-group SET
        // remains unretired; a late reply drained in service cannot validate a
        // pre-service cached sample.
        *live_volt_uv = None;
    }
    if live_volt_uv.is_none_or(|cur_v| dst_v > cur_v) {
        let mut pio = PmuIo {
            registers: &mut *regs,
            // SAFETY: `parts_ptr` points to the live `Parts` frame owned by the enclosing
            // runtime tick for the duration of this locked call.
            parts: unsafe { &mut *parts_ptr },
        };
        // stock divergence SD-47: minimum-voltage ensure requests raise-only stepping
        // (`raise_only = true`, zero downward SETs) and carries exact per-operation
        // published upper voltage debt across partial failures into `pending_pmu_volt`
        // + retained mirror instead of inferring publication from `last_execute_published`.
        let (confirmed_uv, upper_debt_uv) =
            runtime_pmu_volt_step_dir(&mut pio, *live_volt_uv, dst_v, true);
        *live_volt_uv = confirmed_uv;
        if let Some(pv) = pending_pmu_volt.as_mut() {
            let mut observed_upper = upper_debt_uv;
            if let Some(uv) = confirmed_uv {
                pmu_volt_record_upper_uv(&mut observed_upper, uv);
            }
            if let Some(new_v) = observed_upper {
                if new_v > pv.cur_uv {
                    pv.cur_uv = new_v;
                    pio.registers.retain_gv100_pmu_volt(*pv);
                }
            }
        }
    }
    pmu_volt_cached_uv_eligible(parts_ptr) && live_volt_uv.is_some_and(|v| v >= dst_v)
}

/// Steps the live LOGIC rail voltage in one direction (`raise_only = true` for minimum-voltage
/// floors; `raise_only = false` for explicit drops) in `<= 25 mV` increments, returning
/// `(confirmed_uv, per_op_upper_debt_uv)`.
///
/// While the PMU does not answer, calls inside the backoff window return `(cur_uv, None)`
/// without issuing RPCs only when same-session voltage authority is intact and no live or
/// rail-group SET remains unretired (`VoltAskPacing`, stock divergence SD-47). So do calls without
/// time left in the tick (`RuntimeP0State::tick_budget`).
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_pmu_volt_step_dir(
    io: &mut PmuIo<'_, '_>,
    cur_uv: Option<u32>,
    target_uv: u32,
    raise_only: bool,
) -> (Option<u32>, Option<u32>) {
    // SAFETY: `io.registers.pci_token()` is the active GPU's live `nv_rs_pci` token for the
    // duration of this locked runtime call.
    let gpu_id = unsafe { nv_rs_pci_gpu_id(io.registers.pci_token()) };
    let Some(has_debt) = pmu_volt_entry_debt_if_usable(io, gpu_id) else {
        return (None, None);
    };
    if !field!(io, volt_pacing).due(crate::clock::LinuxClock.monotonic_ns()) || io.budget_spent() {
        // stock divergence SD-47: never return cached `cur_uv` as confirmed authority
        // while a live voltage SET or VOLT_RAIL group SET remains unretired.
        return ((!has_debt).then_some(cur_uv).flatten(), None);
    }
    let (result, upper_debt_uv, answered) =
        runtime_pmu_volt_ask(io, gpu_id, cur_uv, target_uv, raise_only);
    field!(io, volt_pacing).record(crate::clock::LinuxClock.monotonic_ns(), answered);
    (result, upper_debt_uv)
}

/// Lowers the live LOGIC rail voltage to at most `target_uv` in `<= 25 mV` increments
/// (explicit drop requests from idle/downstep callers; never issues upward `VOLT_SET_VOLTAGE`
/// RPCs when the live rail is already at or below `target_uv`, stock divergence SD-47).
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_pmu_volt_step_live(
    io: &mut PmuIo<'_, '_>,
    cur_uv: Option<u32>,
    target_uv: u32,
) -> Option<u32> {
    runtime_pmu_volt_step_dir(io, cur_uv, target_uv, false).0
}

/// The requests of [`runtime_pmu_volt_step_dir`]: `(confirmed_uv, per_op_upper_debt_uv,
/// answered)` in one caller-requested direction (`raise_only = true` minimum floor vs
/// `raise_only = false` explicit drop).
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_pmu_volt_ask(
    io: &mut PmuIo<'_, '_>,
    gpu_id: u32,
    cur_uv: Option<u32>,
    target_uv: u32,
    raise_only: bool,
) -> (Option<u32>, Option<u32>, bool) {
    let clamped = pmu_volt::clamp_safe_volt_uv(target_uv);
    let (_, had_debt) = pmu_volt_transport_flags(io);
    if pmu_acquire_voltage_authority(io, gpu_id) != 0 {
        return (None, None, false);
    }
    // Keep `GET_STATUS` ahead of fresh `GET` when caller supplied `cur_uv` (preserving
    // `VoltRailStatus` hold/pacing ordering), while discarding any pre-service cache once
    // bounded service retired prior debt.
    let cached_cur = if had_debt { None } else { cur_uv };
    let (status, rail_status) = runtime_pmu_volt_rail_status(io, gpu_id);
    let Some(max_limit_uv) = rail_status.map(|s| s.max_limit_uv) else {
        let usable = pmu_volt_transport_clean(io);
        let status_held = {
            let transport = field!(io, transport);
            transport.is_fixed_surface_held(pmu_fbq::FixedSurface::VoltRailStatus)
        };
        let known = usable.then_some(cached_cur).flatten();
        return (
            known,
            None,
            usable
                && !status_held
                && status != pmu_fbq::TIMEOUT.0
                && status != pmu_fbq::STATE_IN_USE.0,
        );
    };
    // stock divergence SD-47: always corroborate the starting rail with a fresh
    // post-service bracketed GET + settled BAR0 `VID0_PWM` sample so stale caller
    // caches cannot cause > 25 mV jumps, opposite-direction SETs, or false zero-write verdicts.
    let mut start_uv = 0;
    let (start_get_st, start_res) =
        runtime_pmu_volt_sample_verified_status(io, gpu_id, None, &mut start_uv);
    let Ok(start_rail) = start_res else {
        return pmu_volt_failed_sample_ask(io, start_get_st, (start_uv != 0).then_some(start_uv));
    };
    if start_rail.period() != nv_rs_core::gpu::gv100_p0_boost::P0_VID_PERIOD
        || pmu_volt_interval_strictly_straddles(start_rail, clamped)
    {
        // Stock divergence SD-47. Refuse SETs outside the rollback PWM grid or
        // across the target. Preserve the measured upper bound and pacing verdict.
        return (None, Some(start_rail.upper_uv()), true);
    }
    let start_period = start_rail.period();
    let mut cur_uv = if raise_only {
        start_rail.lower_uv()
    } else {
        start_rail.upper_uv()
    };
    let mut steps = 0u32;
    // A raise reports its start measurement too, also if its first SET is not sent.
    let mut upper_debt_uv = raise_only.then_some(start_rail.upper_uv());
    while (if raise_only {
        cur_uv < clamped
    } else {
        cur_uv > clamped
    }) && steps < 16
    {
        let Some(encoded_uv) = pmu_volt::next_safe_restore_step_uv(cur_uv, clamped) else {
            break;
        };
        if (if raise_only {
            encoded_uv <= cur_uv
        } else {
            encoded_uv >= cur_uv
        }) || !pmu_volt::volt_rail_max_limit_allows(max_limit_uv, encoded_uv)
            // No time is left to wait for the answer, and a SET without an answer blocks the next one.
            || io.budget_spent()
        {
            break;
        }
        let (set_res, published, clean_reply) = pmu_exec_volt_set_strict(io, gpu_id, encoded_uv);
        if published {
            pmu_volt_record_upper_uv(&mut upper_debt_uv, encoded_uv);
        }
        match set_res {
            Ok(NvStatus::OK) => {}
            Err(_) => {
                // stock divergence SD-47: provider/transport `Err(...)` preserves first
                // failure and published upper debt without reconciling as a completed
                // firmware status or resetting `VoltAskPacing`.
                return (None, upper_debt_uv, false);
            }
            Ok(fw_st) => {
                if !pmu_volt_transport_clean(io) || !published || !clean_reply {
                    return (None, upper_debt_uv, false);
                }
                let highest_uv = upper_debt_uv.get_or_insert(encoded_uv);
                let (rec_get_st, rec_res) =
                    runtime_pmu_volt_sample_verified_status(io, gpu_id, Some(start_period), highest_uv);
                if !pmu_volt_transport_clean(io) {
                    return (None, upper_debt_uv, false);
                }
                let reconciled = rec_res.ok();
                if let Some(r) = reconciled {
                    pmu_volt_record_upper_uv(&mut upper_debt_uv, r.upper_uv());
                }
                let reported =
                    reconciled.and_then(|r| pmu_volt_report_verified_rail(r, clamped, raise_only));
                return (
                    reported,
                    upper_debt_uv,
                    rec_get_st == 0 && reconciled.is_some() && fw_st != pmu_fbq::TIMEOUT,
                );
            }
        }
        cur_uv = encoded_uv;
        // SAFETY: `nv_rs_os_busy_us` performs a bounded microsecond settle wait.
        unsafe { nv_rs_os_busy_us(2_000) };
        steps += 1;
    }
    if !pmu_volt_transport_clean(io) {
        return (None, upper_debt_uv, false);
    }
    let final_rail = if steps > 0 {
        let highest_uv = upper_debt_uv.get_or_insert(cur_uv);
        let (final_get_st, final_res) =
            runtime_pmu_volt_sample_verified_status(io, gpu_id, Some(start_period), highest_uv);
        match final_res {
            Ok(rail) => rail,
            Err(_) => return pmu_volt_failed_sample_ask(io, final_get_st, upper_debt_uv),
        }
    } else {
        start_rail
    };
    if !pmu_volt_transport_clean(io) {
        return (None, upper_debt_uv, false);
    }
    pmu_volt_record_upper_uv(&mut upper_debt_uv, final_rail.upper_uv());
    let reported = pmu_volt_report_verified_rail(final_rail, clamped, raise_only);
    (reported, upper_debt_uv, true)
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_pmu_volt_load(io: &mut PmuIo<'_, '_>, floor_boot_uv: Option<u32>) -> (u32, u32) {
    // SAFETY: the locked GPU registers provide the live PCI token.
    let gpu_id = unsafe { nv_rs_pci_gpu_id(io.registers.pci_token()) };
    let restoring = floor_boot_uv.is_some();
    let Some(initial_pwm) = pmu_read_vid_pwm(io, restoring) else {
        return (0x80, 0x80);
    };

    let previous_load = core::mem::replace(&mut *field!(io, volt_groups_loaded), Some(false));
    let previous_standard = core::mem::replace(&mut *field!(io, volt_standard_loaded), false);
    let Some(volt_bounds) = *field!(io, vbios_volt_bounds) else { return (pmu_fbq::INVALID_STATE.0, (pmu_fbq::INVALID_STATE.0 & 0xff) << 8); };
    let first_rail_err = |st: u32| (st != 0).then_some((st, (st & 0xff) << 8));
    // stock divergence SD-46, SD-47: after pure VID0_PWM validation (preserving
    // `(0x80, 0x80)` with zero transport service), gate before THERM/VOLT_DEVICE
    // staging or LPQ posts on combined same-session voltage authority (unretired
    // live `0x0e/0x02` SET, `FixedSurface::VoltRailSet`, or dirty-shutdown lost
    // authority). If bounded service retires a prior held mutation, re-read and
    // revalidate VID0_PWM so staging never uses a stale period or boot voltage.
    let had_held_mutation = {
        let transport = field!(io, transport);
        transport.has_unretired_voltage_mutation_or_rail_set()
    };
    if let Some(err) = first_rail_err(pmu_acquire_voltage_authority(io, gpu_id)) {
        return err;
    }
    let (raw_period, measured_uv) = if had_held_mutation {
        let Some(fresh) = pmu_read_vid_pwm(io, restoring) else {
            // Staging has yet to begin. Keep the previous load eligibility.
            *field!(io, volt_groups_loaded) = previous_load;
            *field!(io, volt_standard_loaded) = previous_standard;
            return (0x80, 0x80);
        };
        fresh
    } else {
        initial_pwm
    };
    let hw_boot_uv = match floor_boot_uv {
        Some(floor) => measured_uv.min(floor),
        None => measured_uv,
    };

    // Upload THERM_DEVICE[0] (GPU TSENSE) + THERM_CHANNEL[0..16] before VOLT_LOAD so
    // PMGR's BA14HW / PWR_EQUATION_LEAKAGE evaluator (`0x19b72`) never halts after a
    // live voltage change.
    let (therm_st, _) = runtime_pmu_therm_load(io, gpu_id);
    if therm_st != 0 {
        return (therm_st, 0x0800_0000 | (therm_st & 0xff));
    }

    let mut dev_hdr = [0u8; pmu_volt::VOLT_DEVICE_HDR_BYTES];
    pmu_volt::write_volt_device_grp_hdr(&mut dev_hdr, 0x01);
    let mut dev_ent = [0u8; pmu_volt::VOLT_DEVICE_ENTRY_BYTES];
    pmu_volt::write_volt_device_pwm_entry(&mut dev_ent, raw_period, 300_000, 1_000_000, volt_bounds);
    if !pmu_stage_volt_group(
        io,
        pmu_volt::SS_OFF_VOLT_DEVICE_SET,
        pmu_volt::SS_SIZE_VOLT_DEVICE_SET,
        &dev_hdr,
        &dev_ent,
    ) {
        return (0x81, 0x81);
    }
    let dev_st = pmu_exec_volt_grp_rpc(
        io,
        gpu_id,
        pmu_volt::CLASS_VOLT_DEVICE,
        false,
        pmu_volt::VOLT_DEVICE_ENTRY_BYTES,
    );
    if dev_st != 0 {
        return (dev_st, dev_st & 0xff);
    }

    let mut rail_hdr = [0u8; pmu_volt::VOLT_RAIL_HDR_BYTES];
    pmu_volt::write_volt_rail_grp_hdr(&mut rail_hdr, 0x01, 0x01);
    let mut rail_ent = [0u8; pmu_volt::VOLT_RAIL_ENTRY_BYTES];
    let equations = field!(io, pmu_vbios)
        .as_ref()
        .and_then(PmuVbios::tables)
        .and_then(|vb| gv100_pmu_tables::volt_rail_equations(&vb))
        .unwrap_or(pmu_volt::VoltRailEquations::NONE);
    pmu_volt::write_volt_rail_logic_entry(&mut rail_ent, hw_boot_uv, &equations);
    if !pmu_stage_volt_group(
        io,
        pmu_volt::SS_OFF_VOLT_RAIL_SET,
        pmu_volt::SS_SIZE_VOLT_RAIL_SET,
        &rail_hdr,
        &rail_ent,
    ) {
        return (0x82, 0x82 << 8);
    }
    if let Some(err) = first_rail_err(pmu_exec_volt_grp_rpc(
        io,
        gpu_id,
        pmu_volt::CLASS_VOLT_RAIL,
        false,
        pmu_volt::VOLT_RAIL_ENTRY_BYTES,
    )) {
        return err;
    }
    // Second `CLASS_VOLT_RAIL` SET updates rail 0 in-place with `objSlots == 1 != 0`,
    // causing PMU `voltRailBoardObjGrpSet` (`0x25d43..0x25d47`) to invoke
    // `voltRailsDynamicUpdate(bVfeEvaluate = 0)` (`0x24cb5` -> `0x2461d`) and populate
    // `[pRail + 0x3c]` (`voltMaxLimituV = 0xffff_ffff`), avoiding the 0 uV clamp in
    // `voltPolicySetVoltage_SINGLE_RAIL` (`0x254fe` -> `0x2550b`).
    let rail_upd_st = pmu_exec_volt_grp_rpc(
        io,
        gpu_id,
        pmu_volt::CLASS_VOLT_RAIL,
        false,
        pmu_volt::VOLT_RAIL_ENTRY_BYTES,
    );
    if rail_upd_st != 0 {
        return (rail_upd_st, 0x0400_0000 | ((rail_upd_st & 0xff) << 8));
    }

    let mut pol_hdr = [0u8; pmu_volt::VOLT_POLICY_HDR_BYTES];
    pmu_volt::write_volt_policy_grp_hdr(&mut pol_hdr, 0x01, 0x00);
    let mut pol_ent = [0u8; pmu_volt::VOLT_POLICY_ENTRY_BYTES];
    pmu_volt::write_volt_policy_single_rail_entry(&mut pol_ent, 0x00);
    if !pmu_stage_volt_group(
        io,
        pmu_volt::SS_OFF_VOLT_POLICY_SET,
        pmu_volt::SS_SIZE_VOLT_POLICY_SET,
        &pol_hdr,
        &pol_ent,
    ) {
        return (0x83, 0x83 << 16);
    }
    let pol_st = pmu_exec_volt_grp_rpc(
        io,
        gpu_id,
        pmu_volt::CLASS_VOLT_POLICY,
        false,
        pmu_volt::VOLT_POLICY_ENTRY_BYTES,
    );
    if pol_st != 0 {
        return (pol_st, (pol_st & 0xff) << 16);
    }

    let mut load_rpc = pmu_volt::build_volt_load_rpc();
    let load_st = pmu_exec_clean_rpc(io, gpu_id, &mut load_rpc);
    *field!(io, volt_standard_loaded) =
        load_st == 0 && raw_period == nv_rs_core::gpu::gv100_p0_boost::P0_VID_PERIOD;
    if load_st == 0 && *field!(io, therm_loaded) {
        *field!(io, volt_groups_loaded) = Some(true);
    }
    (load_st, load_st)
}

/// Sends the VOLT groups (`0x13`, `0x12`, `0x14`) and `VOLT_LOAD` (`0x0e/0x03`) when the
/// power groups ran without a startup voltage raise and `v100_power_balance=1` is enabled
/// (`_nv060700rm` `0x9d6cc7..0x9d6d61`, `_nv060702rm` `0x9d7259..0x9d727c`), so later
/// `PERF LOAD` has a `VOLT_RAIL` group (PMU `0x204b1`).
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_pmu_volt_load_for_power(io: &mut PmuIo<'_, '_>) {
    if field!(io, volt_groups_loaded).is_some() {
        return;
    }
    // SAFETY: `io.registers.pci_token()` is the active GPU's live `nv_rs_pci` token for this call.
    let gpu_id = unsafe { nv_rs_pci_gpu_id(io.registers.pci_token()) };
    let saved_budget = *field!(io, budget);
    *field!(io, budget) = None;
    let (load_st, diag_load_st) = runtime_pmu_volt_load(io, None);
    let st = if load_st != 0 {
        load_st
    } else if *field!(io, volt_groups_loaded) != Some(true) {
        0x20b
    } else {
        0
    };
    *field!(io, budget) = saved_budget;
    // SAFETY: the logger consumes only scalar diagnostic values.
    unsafe { nv_rs_pmu_power_log(gpu_id, 27, 1, st, diag_load_st) };
}

/// Encodes a GV100 `UNIT_CLK` SET window and stages the requested prefix in BAR2.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn pmu_stage_clk_group(
    io: &mut PmuIo<'_, '_>,
    group: nv_rs_core::gpu::pmu_clk_groups::ClkGroup,
    out: &mut [u8],
    offset: u32,
    bytes: usize,
) -> Result<(), u32> {
    use nv_rs_core::gpu::pmu_clk_groups::{ADC_COUNT, ClkGroup};
    let mut cal = [(0u8, 0i8, 0i8); ADC_COUNT];
    if group == ClkGroup::Adc {
        let read =
            nv_rs_core::gpu::gv100_adc_fuses::read_adc_calibration(io).map_err(|_| 0x202u32)?;
        for (slot, entry) in cal.iter_mut().zip(&read.entries) {
            *slot = (entry.adc_id, entry.offset, entry.gain);
        }
    }
    field!(io, pmu_vbios)
        .as_ref()
        .ok_or(0x203u32)?
        .clk_tables()
        .ok_or(0x204u32)?
        .encode_set(group, out, Some(&cal))
        .ok_or(0x205u32)?;
    pmu_fbq::Io::surface_write(io, offset, &out[..bytes]).map_err(|_| 0x206)
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn pmu_send_clk_group(
    io: &mut PmuIo<'_, '_>,
    gpu_id: u32,
    group: nv_rs_core::gpu::pmu_clk_groups::ClkGroup,
) -> u32 {
    let window = group.set_window();
    let Some(memory) = Storage::zeroed(window.len) else {
        return 0x201;
    };
    // SAFETY: `memory` owns `window.len` zeroed bytes and nothing else refers to them.
    let out = unsafe {
        core::slice::from_raw_parts_mut(memory.pointer.cast::<u8>().as_ptr(), window.len)
    };
    if let Err(code) = pmu_stage_clk_group(io, group, out, window.offset as u32, window.len) {
        return code;
    }
    // Stock asks for max(header, entry) scratch (`_nv017931rm` 0x942872); PMU exits at 0x17781 if smaller.
    let scratch = window.header.max(window.entry);
    let (st, reply) = pmu_exec_unit_grp_rpc(
        io,
        gpu_id,
        nv_rs_core::gpu::pmu_clk_groups::UNIT_CLK,
        group as u8,
        false,
        scratch,
    );
    pmu_require_clean_reply(io, gpu_id, st, reply)
}

/// Sends GV100 `UNIT_CLK` BOARDOBJGRP SET classes 1..=5 in stock order (`Adc` before `Nafll`;
/// class 6 omitted) behind `v100_power_balance`. Any error stops the remaining groups.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_pmu_clk_load_groups(io: &mut PmuIo<'_, '_>) {
    use nv_rs_core::gpu::pmu_clk_groups::ClkGroup;
    // SAFETY: `io.registers.pci_token()` is the active GPU's live `nv_rs_pci` token for this call.
    let gpu_id = unsafe { nv_rs_pci_gpu_id(io.registers.pci_token()) };
    let saved_budget = *field!(io, budget);
    *field!(io, budget) = None;
    let groups = [
        ClkGroup::Domain,
        ClkGroup::Prog,
        ClkGroup::Adc,
        ClkGroup::Nafll,
        ClkGroup::VfPoint,
    ];
    let mut done = 0u32;
    let mut status = 0u32;
    for group in groups {
        status = pmu_send_clk_group(io, gpu_id, group);
        if status != 0 {
            break;
        }
        done += 1;
    }
    *field!(io, clk_groups_loaded) = status == 0 && done == groups.len() as u32;
    *field!(io, budget) = saved_budget;
    // SAFETY: the logger consumes only scalar diagnostic values.
    unsafe { nv_rs_pmu_power_log(gpu_id, 27, 2, status, done) };
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn pmu_read_vf_status(io: &mut PmuIo<'_, '_>, gpu_id: u32) -> (u32, u32) {
    use nv_rs_core::gpu::{pmu_clk_groups::ClkGroup, pmu_clk_vf_status as vf};
    let Some(memory) = Storage::zeroed(vf::RM_WINDOW_BYTES) else {
        return (0x201, 0);
    };
    // SAFETY: `memory` owns `RM_WINDOW_BYTES` zeroed bytes and nothing else refers to them.
    let out = unsafe { &mut *memory.pointer.cast::<[u8; vf::RM_WINDOW_BYTES]>().as_ptr() };
    // GET_STATUS reads the header at 0x178ea and imports its mask at 0x17946..0x17949.
    if let Err(code) = pmu_stage_clk_group(
        io,
        ClkGroup::VfPoint,
        out,
        vf::CLK_VF_POINT_STATUS_OFFSET as u32,
        vf::HEADER_BYTES,
    ) {
        return (code, 0);
    }
    if let Err(status) = field!(io, transport).read_gv100_vf_status_on(io, out, pmu_fbq::Queue::High) {
        pmu_handle_if_halted(io, gpu_id);
        return (0x1000 | status.0, 0);
    }
    vf::ClkVfStatus::parse(out).map_or((0x209, 0), |parsed| (0, parsed.mclk_logic_vmin_uv()))
}

/// SD-219: require clean setup before PERF LOAD; missing VOLT_RAIL can halt at 0x204b1.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_pmu_perf_load(io: &mut PmuIo<'_, '_>, groups_clean: bool) {
    if !groups_clean || *field!(io, volt_groups_loaded) != Some(true) || !*field!(io, clk_groups_loaded) {
        return;
    }
    // SAFETY: `io.registers.pci_token()` is the active GPU's live `nv_rs_pci` token for this call.
    let gpu_id = unsafe { nv_rs_pci_gpu_id(io.registers.pci_token()) };
    let saved_budget = *field!(io, budget);
    *field!(io, budget) = None;
    let mut rpc = nv_rs_core::gpu::pmu_vfe::build_gv100_vfe_load_rpc(true);
    let load_st = pmu_exec_clean_rpc(io, gpu_id, &mut rpc);
    let (st, detail) = if load_st != 0 {
        (load_st, 0)
    } else {
        pmu_read_vf_status(io, gpu_id)
    };
    *field!(io, perf_loaded) = st == 0;
    if st == 0 {
        let p0 = field!(io, pmu_vbios).as_ref().and_then(PmuVbios::tables)
            .and_then(|vb| gv100_pmu_tables::p0_notice_data(&vb));
        *field!(io, clock_notice) = p0.map(|(rank, disp_khz)| ClockNotice {
            rank, disp_khz, word: 0, changed: false,
        });
    }
    *field!(io, budget) = saved_budget;
    // SAFETY: the logger consumes only scalar diagnostic values.
    unsafe { nv_rs_pmu_power_log(gpu_id, 27, 3, st, detail) };
}

#[cfg(not(nv_rs_edu_guest))]
#[derive(Clone, Copy)]
struct ClockNotice {
    rank: u8,
    disp_khz: u32,
    word: u32, // Last acknowledged GPC request, or zero before the first notice.
    changed: bool,
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_clock_notice(io: &mut PmuIo<'_, '_>, gpu_id: u32, mclk_khz: u32, startup: bool) {
    use nv_rs_core::gpu::gv100_p0_boost::*;
    if !*field!(io, perf_loaded) {
        return;
    }
    let notice = *field!(io, clock_notice);
    if !startup && notice.is_none() {
        return;
    }
    let saved = *field!(io, budget);
    let wait = level_guard::Budget::lasting(crate::clock::LinuxClock.monotonic_ns(), 300_000);
    if !startup && saved.is_some_and(|tick| tick.deadline_ns() < wait.deadline_ns()) {
        return;
    }
    let mut read = |base| io.registers.read32(base + NAFLL_OFF_SW_FREQ_REQ).unwrap_or(u32::MAX);
    let word = read(NAFLL_GPC);
    if !startup && (word == 0 || notice.is_some_and(|state| state.word == word)) {
        return;
    }
    let (status, log) = if let Some(mut state) = notice {
        let [gpc, xbar, sys, nvd] = [word, read(NAFLL_XBAR), read(NAFLL_SYS), read(NAFLL_NVD)]
            .map(|raw| ramp_ndiv(raw).map_or(0, ndiv_to_khz));
        // Stock divergence SD-219: use the P0 rank, nominal DISP and fixed auxiliary domains.
        let clocks = [gpc, xbar, mclk_khz, sys, 540_000, nvd, 540_000, state.disp_khz, 3, 571_000];
        if clocks.contains(&0) {
            (0x207, startup)
        } else {
            let mut rpc = nv_rs_core::gpu::pmu_vfe::gv100_clock_notice(state.rank, clocks);
            *field!(io, budget) = Some(wait);
            let status = pmu_exec_clean_rpc(io, gpu_id, &mut rpc);
            *field!(io, budget) = saved;
            let log = startup || !state.changed || status != 0;
            state.changed |= !startup && state.word != 0;
            state.word = word;
            *field!(io, clock_notice) = (status == 0).then_some(state);
            (status, log)
        }
    } else {
        (0x208, true)
    };
    if log {
        // SAFETY: the logger consumes only scalar diagnostic values.
        unsafe { nv_rs_pmu_power_log(gpu_id, 27, 4, status, word) };
    }
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_pmu_volt_init_and_scale(
    io: &mut PmuIo<'_, '_>,
    target_uv: u32,
    saved_target_uv: Option<u32>,
    fresh_baseline: Option<&nv_rs_core::gpu::gv100_p0_boost::SavedP0State>,
) -> pmu_volt::PmuVoltInitResult {
    // SAFETY: `io.registers.pci_token()` is the active GPU's live `nv_rs_pci` token for the
    // duration of this locked runtime call.
    let gpu_id = unsafe { nv_rs_pci_gpu_id(io.registers.pci_token()) };
    let pwm_before_res = io.registers.read32(0x0002_0344);
    let pwm_before = pwm_before_res.unwrap_or(0);
    let target_uv = pmu_volt::clamp_safe_volt_uv(target_uv);
    if target_uv <= pmu_volt::MIN_SAFE_VOLT_UV {
        return pmu_volt::PmuVoltInitResult {
            raised: false,
            volt_ambig_or_changed: false,
            verified_uv: None,
            rollback_uv: pmu_volt::BOOT_VOLT_UV,
            orig_uv: pmu_volt::BOOT_VOLT_UV,
            loaded: false,
        };
    }

    let saved_budget = *field!(io, budget);
    *field!(io, budget) = None;

    // 1) Upload VOLT_DEVICE[0] (PWM VID0), VOLT_RAIL[0] (LOGIC), and VOLT_POLICY[0] (SINGLE_RAIL)
    //    BOARDOBJGRP headers + entry[0] structs and issue `VOLT_LOAD` (`_nv060702rm`).
    //    `runtime_pmu_volt_load` validates PWM first (preserving `(0x80, 0x80)` with zero
    //    transport service on invalid PWM) and then enforces combined voltage-authority
    //    admission via `pmu_acquire_voltage_authority` before any staging (revalidating PWM
    //    if a held mutation retired in service; stock divergence SD-47).
    let (load_st, diag_load_st) = runtime_pmu_volt_load(io, None);
    let volt_loaded = load_st == 0 && diag_load_st == 0;

    // 2) Query current boot rail 0 (LOGIC) voltage (`_nv060955rm`, unit=0x0e, func=4)
    //    only when VOLT_LOAD succeeded so a failed setup never risks timing out a GET and
    //    poisoning the shared FBQ transport. Require a verified baseline inside
    //    the session's voltage limits before issuing any `VOLT_SET_VOLTAGE` RPC
    //    so the saved rollback target always has a supported inverse.
    let (get_st, boot_rail, measured_boot_uv) = if volt_loaded {
        let period = nv_rs_core::gpu::gv100_p0_boost::P0_VID_PERIOD;
        let (st, rail_res) = runtime_pmu_volt_sample_verified_status(io, gpu_id, Some(period), &mut 0);
        let rail = rail_res.ok().filter(|r| saved_target_uv.is_none_or(|uv| volt_bounds_allow(io, uv, uv)) && volt_bounds_allow(io, r.lower_uv(), r.upper_uv()));
        let measured = rail.map(|r| r.lower_uv());
        (st, rail, measured)
    } else {
        (0xffffu32, None, None)
    };
    let boot_uv = measured_boot_uv.unwrap_or(pmu_volt::BOOT_VOLT_UV);

    // 3) Smoothly step LOGIC rail voltage UP toward `target_uv` in <= 25 mV increments
    //    via `VOLT_SET_VOLTAGE` (`_nv060974rm`, unit=0x0e, func=2). Never step voltage
    //    DOWN during startup before P0 clocks are verified; teardown owns rollback.
    //    Track `set_submitted` separately from `set_st == 0` so an ambiguous SET reply
    //    timeout still retains a rollback record for reconciliation.
    let mut cur_uv = boot_uv;
    let mut last_submitted_uv = boot_uv;
    let mut set_submitted = false;
    let mut set_st = 0xffffu32;
    // stock divergence SD-47: refuse startup raise before posting when the
    // verified boot interval strictly straddles `target_uv` (`lower < target < upper`),
    // while allowing exact upper endpoint (`upper == target`) raises.
    let boot_can_raise = boot_rail.is_some_and(|br| {
        target_uv > br.lower_uv() && !pmu_volt_interval_strictly_straddles(br, target_uv)
            && fresh_baseline.is_none_or(|saved| {
                saved_target_uv.is_some_and(|uv| {
                    let floor = nv_rs_core::gpu::gv100_p0_boost::pmu_rollback_floor_uv(uv);
                    saved.clocks_fit_pmu_rollback(floor.min(br.lower_uv()))
                })
            })
    });
    if volt_loaded && boot_can_raise {
        // Mandatory pre-SET gate: read live `VOLT_RAIL[0]` status from the PMU and
        // confirm `[pRail + 0x3c]` (`max_limit_uv`) allows `target_uv` before sending
        // any `VOLT_SET_VOLTAGE` RPC.
        let (rail_status_st, rail_status) = runtime_pmu_volt_rail_status(io, gpu_id);
        let rail_limit_ok = matches!(
            rail_status,
            Some(s) if pmu_volt::volt_rail_max_limit_allows(s.max_limit_uv, target_uv)
        );
        if !rail_limit_ok {
            set_st = if rail_status_st != 0 {
                0xee00 | (rail_status_st & 0xff)
            } else {
                0xeeff
            };
        } else {
            let mut steps = 0u32;
            while cur_uv < target_uv && steps < 16 {
                let next_uv = pmu_volt::next_volt_step_uv(cur_uv, target_uv);
                if next_uv <= cur_uv {
                    break;
                }
                let (set_res, published, _) = pmu_exec_volt_set_strict(io, gpu_id, next_uv);
                if published {
                    set_submitted = true;
                    last_submitted_uv = last_submitted_uv.max(next_uv);
                }
                set_st = pmu_volt_raw_status(set_res);
                if set_st != 0 {
                    break;
                }
                cur_uv = next_uv;
                // SAFETY: `nv_rs_os_busy_us` performs a bounded microsecond settle wait.
                unsafe {
                    nv_rs_os_busy_us(2_000);
                }
                steps += 1;
            }
        }
    }

    let after_rail = if set_submitted && set_st == 0 {
        if !pmu_volt_transport_clean(io) {
            None
        } else {
            boot_rail.and_then(|br| {
                let (period, highest_uv) = (Some(br.period()), &mut last_submitted_uv);
                runtime_pmu_volt_sample_verified_status(io, gpu_id, period, highest_uv)
                    .1
                    .ok()
            })
        }
    } else {
        None
    };

    *field!(io, budget) = saved_budget;
    let pwm_after_res = io.registers.read32(0x0002_0344);
    let pwm_after = pwm_after_res.unwrap_or(0);
    // SAFETY: `nv_rs_volt_scale_log` only logs scalar diagnostic values.
    unsafe {
        nv_rs_volt_scale_log(
            gpu_id,
            diag_load_st,
            get_st,
            set_st,
            boot_uv,
            target_uv,
            pwm_before,
            pwm_after,
        );
    }
    // stock divergence SD-47: require a settled, period-stable post-SET `VerifiedRail`
    // meeting `target_uv` on `lower_uv()` (and strictly higher PWM duty) before reporting
    // `raised = true`.
    let settled_increase = match (boot_rail, after_rail) {
        (Some(br), Some(ar)) => {
            ar.duty() > br.duty() && ar.within_quantum_of(target_uv) && ar.lower_uv() >= target_uv
        }
        _ => false,
    };
    let rollback_upper = after_rail
        .map_or(cur_uv, |ar| cur_uv.max(ar.upper_uv()))
        .max(last_submitted_uv);
    // Without a measurement after the last SET that went out no voltage is confirmed, also if
    // the PMU acknowledged it. The boot voltage makes the builder publish none in that case.
    let known_uv = after_rail.map_or(boot_uv, |ar| ar.lower_uv());
    let mut res = pmu_volt::build_pmu_volt_init_result(
        volt_loaded,
        measured_boot_uv,
        known_uv,
        rollback_upper,
        set_submitted,
        set_st,
        settled_increase,
    );
    if after_rail.is_some() {
        res.verified_uv = Some(known_uv);
    }
    if !pmu_volt_transport_clean(io) {
        res.raised = false;
        if pmu_volt_transport_flags(io).1 {
            res.verified_uv = None;
            res.volt_ambig_or_changed |= volt_loaded && measured_boot_uv.is_some();
        }
    }
    res
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn runtime_pmu_volt_restore_to(
    io: &mut PmuIo<'_, '_>,
    pending_cur_uv: u32,
    target_uv: u32,
    pmu_volt_loaded: bool,
) -> Result<pmu_volt::VerifiedRail, u32> {
    // SAFETY: `io.registers.pci_token()` is the active GPU's live `nv_rs_pci` token for the
    // duration of this locked runtime call.
    let gpu_id = unsafe { nv_rs_pci_gpu_id(io.registers.pci_token()) };
    if pmu_volt_entry_debt_if_usable(io, gpu_id).is_none() {
        return Err(pending_cur_uv);
    }
    let target_uv = pmu_volt::clamp_safe_volt_uv(target_uv);
    if !volt_rollback_profile_allowed(io, pmu_volt_loaded, target_uv) {
        return Err(pending_cur_uv);
    }
    let saved_budget = *field!(io, budget);
    *field!(io, budget) = None;
    if !pmu_volt_loaded {
        // stock divergence SD-47: delegate combined authority admission for unloaded
        // restore directly to guarded `runtime_pmu_volt_load` so invalid PWM returns
        // `(0x80, 0x80)` with zero transport service and post-service PWM is revalidated
        // before staging, while still running at most one bounded service pass total.
        let (load_st, diag_load_st) = runtime_pmu_volt_load(io, Some(target_uv));
        if load_st != 0 || diag_load_st != 0 {
            *field!(io, budget) = saved_budget;
            return Err(pending_cur_uv);
        }
    } else if pmu_acquire_voltage_authority(io, gpu_id) != 0 {
        // stock divergence SD-47: already-loaded restore acquires combined voltage
        // authority explicitly in one bounded service pass before fresh GET/SET.
        *field!(io, budget) = saved_budget;
        return Err(pending_cur_uv);
    }
    // Always start the ramp from a fresh bracketed GET + settled BAR0 `VID0_PWM` sample
    // taken AFTER bounded retirement service; if unavailable or mismatched, keep rollback
    // pending and issue no SETs (stock divergence SD-47).
    let mut worst_uv = pending_cur_uv;
    let period = nv_rs_core::gpu::gv100_p0_boost::P0_VID_PERIOD;
    let start = runtime_pmu_volt_sample_verified_status(io, gpu_id, Some(period), &mut worst_uv).1;
    let Ok(start_rail) = start else {
        *field!(io, budget) = saved_budget;
        return Err(worst_uv);
    };
    worst_uv = worst_uv.max(start_rail.upper_uv());
    let mut cur_uv = if start_rail.upper_uv() > target_uv {
        start_rail.upper_uv()
    } else {
        start_rail.lower_uv()
    };
    let mut steps = 0u32;
    let mut step_ok = true;
    // Skip SETs only when BOTH verified endpoints (`lower_uv` and `upper_uv`) are already
    // strictly within one 6,250 uV PWM quantum of `target_uv`; otherwise verify
    // `max_limit_uv` via `GET_STATUS` and step safely in `<= 25 mV` increments.
    let near_target = start_rail.within_quantum_of(target_uv);
    let pmu_uv = start_rail.pmu_uv();
    if !near_target || !volt_bounds_allow(io, pmu_uv, pmu_uv) {
        let (_, rail_status) = runtime_pmu_volt_rail_status(io, gpu_id);
        let max_limit_uv = match rail_status {
            Some(s) => s.max_limit_uv,
            None => {
                step_ok = false;
                0
            }
        };
        while step_ok
            && steps < 32
            && (cur_uv.abs_diff(target_uv) >= pmu_volt::VOLT_STEP_UV || (near_target && steps == 0))
        {
            let Some(encoded_uv) = pmu_volt::next_safe_restore_step_uv(cur_uv, target_uv) else {
                step_ok = false;
                break;
            };
            if !pmu_volt::volt_rail_max_limit_allows(max_limit_uv, encoded_uv) {
                step_ok = false;
                break;
            }
            let (set_res, published, _) = pmu_exec_volt_set_strict(io, gpu_id, encoded_uv);
            if published {
                worst_uv = worst_uv.max(encoded_uv);
            }
            if !matches!(set_res, Ok(NvStatus::OK)) {
                step_ok = false;
                break;
            }
            cur_uv = encoded_uv;
            // SAFETY: `nv_rs_os_busy_us` performs a bounded microsecond settle wait.
            unsafe {
                nv_rs_os_busy_us(1_000);
            }
            steps += 1;
        }
    }
    // Require BOTH endpoints of a fresh settled, period-stable `VerifiedRail` to land
    // strictly within one quantum of `target_uv` with intact same-session authority.
    let verified = if pmu_volt_transport_clean(io)
        && step_ok
        && (steps == 0 || cur_uv.abs_diff(target_uv) < pmu_volt::VOLT_STEP_UV)
    {
        let final_rail = if steps > 0 {
            runtime_pmu_volt_sample_verified_status(io, gpu_id, Some(period), &mut worst_uv)
                .1
                .ok()
        } else {
            Some(start_rail)
        };
        if !pmu_volt_transport_clean(io) {
            Err(worst_uv)
        } else {
            match final_rail {
                Some(rail)
                    if rail.within_quantum_of(target_uv)
                        && volt_bounds_allow(io, rail.lower_uv(), rail.upper_uv()) => Ok(rail),
                Some(rail) => Err(worst_uv.max(rail.upper_uv())),
                None => Err(worst_uv),
            }
        }
    } else {
        Err(worst_uv)
    };
    *field!(io, budget) = saved_budget;
    verified
}
