//! CPU timeout configuration at the adapter factory boundary.
use crate::{
    acr_bringup, bar1_bringup, device_software, fifo_bringup,
    firmware_pack::{self, LoadedPack},
    gpu::{GpuLease, LockedGpuRegisters},
    gpu_registry, gr_bringup,
    hypervisor::BuildProduct,
    irq::ColdRegistration,
    nvdec_bringup, pmu_bringup, runtime_threads,
    scheduling::{Diagnostics, ThreadServices},
    thread_state, timeout_runtime,
};
use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::{
    bringup::ExecutedStatus,
    bus_stage, mc_load, mc_reset,
    stage::{self, Nv033863Record, Sanity},
    thread_timeout::Node,
    timer::init as timer_init,
};
// used only by the codegen audit's PMU wrappers (see `PmuWaitError`)
#[cfg(feature = "codegen_audit")]
use crate::pci::{PmuStartup, PmuStartupOwner};
#[cfg(feature = "codegen_audit")]
use nv_rs_core::gpu::{pmu_sequence, pmu_wait, timeout};
use nv_rs_core::mmu::{bar2_setup, placement, pramin};

unsafe extern "C" {
    fn nv_rs_rm_api_lock();
    fn nv_rs_rm_api_trylock() -> bool;
    fn nv_rs_rm_api_unlock();
    fn nv_rs_hardware_inventory() -> bool;
    fn nv_rs_bringup_level() -> u32;
    fn nv_rs_bringup_bar1() -> bool;
    fn nv_rs_runtime_engines() -> bool;
    fn nv_rs_pascal_cold_post_unverified() -> bool;
    fn nv_rs_gp100_cold_post() -> bool;
    fn nv_rs_nvlink_enabled() -> bool;
    fn nv_rs_bringup_note(pci: *mut core::ffi::c_void, code: u32, value: u32);
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_pci_gpu_id(pci: *mut core::ffi::c_void) -> u32;
    fn nv_rs_legacy_fw_log(pci: *mut core::ffi::c_void, what: *const u8, err: i32);
    fn nv_rs_legacy_no_compute_log(
        pci: *mut core::ffi::c_void,
        fecs_cpuctl: u32,
        acr_state: i32,
        acr_mailbox: u32,
    );
    fn nv_rs_open_trace_enabled() -> i32;
    fn nv_rs_os_busy_us(microseconds: u32);
    fn nv_rs_vram_limit_mb() -> u32;
    fn nv_rs_vram_limit_mb_map_copy(out: *mut u8, cap: usize) -> usize;
    fn nv_rs_force_pcie_gen() -> u32;
    fn nv_rs_force_pcie_gen_map_copy(out: *mut u8, cap: usize) -> usize;
    fn nv_rs_p100_hbm_ndiv() -> u32;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_p4_gpc_ndiv() -> u32;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_p4_clock_log(pci: *mut core::ffi::c_void, what: *const u8, first: u32, second: u32, hex: bool);
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_idle_pstate() -> bool;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_idle_pstate_delay_s() -> u32;
    fn nv_rs_p100_hbm_ndiv_map_copy(out: *mut u8, cap: usize) -> usize;
    fn nv_rs_hbm_clock_arch_log(
        arch_id: u32,
        from_khz: u32,
        to_khz: u32,
        from_ndiv: u32,
        to_ndiv: u32,
        lock_us: u32,
    );
    fn nv_rs_gddr5x_timing_profile() -> u32;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_gm107_elcg() -> u32;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_gm107_cg() -> u32;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_gv100_cg() -> u32;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_gm107_gddr5_profile() -> u32;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_gp104_mclk_p0() -> u32;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_gpu_module_init_committed() -> bool;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_gpu_module_get() -> bool;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_gpu_module_put();
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_pci_dsn(pci: *mut core::ffi::c_void) -> u64;
    fn nv_rs_gddr5x_timing_map_copy(out: *mut u8, cap: usize) -> usize;
    fn nv_rs_gddr5x_timing_log(profile: u32, from_t0: u32, to_t0: u32, from_t1: u32, to_t1: u32);
    fn nv_rs_pci_bdf(
        pci: *mut core::ffi::c_void,
        domain: *mut u16,
        bus: *mut u8,
        dev: *mut u8,
        func: *mut u8,
    ) -> bool;
    fn nv_rs_pci_upstream_max_gen(pci: *mut core::ffi::c_void) -> u32;
    fn nv_rs_pci_upstream_get_target_gen(pci: *mut core::ffi::c_void) -> i32;
    fn nv_rs_pci_upstream_set_target_gen(pci: *mut core::ffi::c_void, target_gen: u32) -> i32;
    fn nv_rs_pci_bar2_map(pci: *mut core::ffi::c_void, bytes: u64) -> i32;
    fn nv_rs_pci_bar2_unmap(pci: *mut core::ffi::c_void);
    fn nv_rs_hardware_inventory_log(pci: *mut core::ffi::c_void, offset: u32, value: u32);
    fn nv_rs_hardware_inventory_firmware(
        pci: *mut core::ffi::c_void,
        error: i32,
        records: u32,
        bytes: u32,
    );
    #[cfg(test)]
    fn fixture_pci_create() -> *mut core::ffi::c_void;
    #[cfg(test)]
    fn fixture_pci_close(pci: *mut core::ffi::c_void) -> i32;
    #[cfg(test)]
    fn fixture_pci_remove(pci: *mut core::ffi::c_void);
    #[cfg(test)]
    fn fixture_pci_set_dsn(pci: *mut core::ffi::c_void, dsn: u64);
    #[cfg(test)]
    fn fixture_register_accesses() -> u32;
    #[cfg(test)]
    fn fixture_mmio_enable();
    #[cfg(test)]
    fn fixture_mmio_disable();
    #[cfg(test)]
    fn fixture_mmio_set(offset: u64, value: u32);
    #[cfg(test)]
    fn fixture_mmio_get(offset: u64) -> u32;
    #[cfg(test)]
    fn fixture_mmio_halt_on_write(offset: u64, mask: u32);
    #[cfg(test)]
    fn fixture_gp100_cold_post_set(value: bool);
    #[cfg(test)]
    fn fixture_mmio_fail_read_nth(offset: u64, nth: u32);
    #[cfg(test)]
    fn fixture_mmio_after_reads(offset: u64, reads: u32, value: u32);
    #[cfg(test)]
    fn fixture_mmio_after_reads_seen_count() -> u32;
    #[cfg(test)]
    fn fixture_module_pins() -> u32;
    #[cfg(test)]
    fn fixture_mmio_writes() -> u32;
    #[cfg(test)]
    fn fixture_force_pcie_gen_set(value: u32);
    #[cfg(test)]
    fn fixture_force_pcie_gen_map_set(ptr: *const u8, len: usize);
    #[cfg(test)]
    fn fixture_pci_bdf_set(bus: u8, dev: u8, func: u8);
    #[cfg(test)]
    fn fixture_pci_bdf_fail_set(fail: bool);
    #[cfg(test)]
    fn fixture_live_dma() -> u32;
    #[cfg(test)]
    fn fixture_gpu_owner_destroy(owner: *mut core::ffi::c_void);
    #[cfg(test)]
    fn fixture_gpu_owner_retry(owner: *mut core::ffi::c_void);
    #[cfg(test)]
    fn fixture_gpu_owner_lock(owner: *mut core::ffi::c_void) -> i32;
    #[cfg(test)]
    fn fixture_gpu_owner_unlock(owner: *mut core::ffi::c_void);
    fn nv_rs_clock_store_alloc(bytes: usize) -> *mut core::ffi::c_void;
    fn nv_rs_clock_store_free(pointer: *mut core::ffi::c_void) -> i32;
    fn nv_rs_gpu_registry_lock() -> usize;
    fn nv_rs_gpu_registry_unlock(flags: usize);
    fn nv_rs_pci_quiesce_dma(pci: *mut core::ffi::c_void) -> i32;
    fn nv_rs_pci_bus_master(pci: *mut core::ffi::c_void, enable: bool) -> i32;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_runtime_park_wait(pci: *mut core::ffi::c_void) -> i32;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_runtime_gr_reset_complete(pci: *mut core::ffi::c_void, rc: i32);
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_runtime_hshub_complete(pci: *mut core::ffi::c_void, rc: i32);
    #[cfg(nv_rs_edu_guest)]
    fn vm_verify_open_irq(pci: *mut core::ffi::c_void, mode: u32) -> i32;
}

pub(crate) struct ApiGuard;

impl ApiGuard {
    unsafe fn acquire() -> Self {
        // SAFETY: Caller ensures `rm_api` is not already held on this thread and lock order is respected.
        unsafe {
            nv_rs_rm_api_lock();
            Self
        }
    }

    #[cfg(not(nv_rs_edu_guest))]
    pub(crate) unsafe fn try_acquire() -> Option<Self> {
        // SAFETY: Caller ensures `rm_api` is not already held on this thread; `Drop` releases it.
        if unsafe { nv_rs_rm_api_trylock() } {
            Some(Self)
        } else {
            None
        }
    }
}

/// Runs a parked LS PMU power poll while holding a non-blocking `rm_api` guard so PRAMIN
/// window (`0x1700`) moves cannot race with concurrent `rmapi_engine` accesses. Returns
/// `None` when the lock is busy so the caller skips telemetry update on that tick rather
/// than clobbering the previous power reading, and drops the guard before returning.
#[cfg(not(nv_rs_edu_guest))]
fn poll_parked_pmu_power_with<G, T>(
    try_lock: impl FnOnce() -> Option<G>,
    poll: impl FnOnce() -> Option<T>,
) -> Option<Option<T>> {
    let _guard = try_lock()?;
    Some(poll())
}

impl Drop for ApiGuard {
    fn drop(&mut self) {
        unsafe { nv_rs_rm_api_unlock() };
    }
}

// The ordinary startup path has no diagnostic callbacks. If configuration
// requests one, return the service error rather than claiming it executed.
struct UnavailableDiagnostics;
impl Diagnostics for UnavailableDiagnostics {
    fn print_node(&mut self, _: &Node) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn configured_timeout(&mut self, _: u64) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn assert_timeout(&mut self) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn log_yield(&mut self) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
}

fn status_errno(status: NvStatus) -> i32 {
    match status {
        NvStatus(0x51) => -12,
        NvStatus::NOT_SUPPORTED => -95,
        _ => -5,
    }
}

/// Configure the first software graph under its operation lock. The caller
/// supplies the real entry point address for the registry trace.
/// # Safety
/// The caller holds the selected adapter's access policy in process context.
/// Lock order is GPU operation, then software manager. Registration, clock
/// reads, current-entry reset, and release do not reenter the manager.
pub unsafe fn configure_timeout(
    lease: &GpuLease,
    guard: &mut LockedGpuRegisters,
    caller: u64,
) -> Result<(), i32> {
    unsafe {
        configure_timeout_with(lease, guard, |registry, view| {
            let mut services = ThreadServices::new(UnavailableDiagnostics);
            let mut current = registry
                .enter(0, caller, &mut services)
                .map_err(status_errno)?
                .ok_or(-95)?;
            initialize_timeout(view, &mut current, &mut services)
        })
    }
}

unsafe fn configure_timeout_with(
    lease: &GpuLease,
    guard: &mut LockedGpuRegisters,
    configure: impl FnOnce(&thread_state::Registry, device_software::View<'_>) -> Result<(), i32>,
) -> Result<(), i32> {
    unsafe {
        runtime_threads::with_configuration(|registry| {
            device_software::with(lease, guard, |view| {
                match view.record.phase() {
                    timeout_runtime::Phase::Configured => return Ok(()),
                    timeout_runtime::Phase::Fresh => {}
                    _ => return Err(-5),
                }
                configure(registry, view)
            })
            .map_err(|error| error.kernel)?
        })?
    }
}

fn initialize_timeout(
    mut view: device_software::View<'_>,
    current: &mut thread_state::Entry<'_>,
    services: &mut ThreadServices<UnavailableDiagnostics>,
) -> Result<(), i32> {
    let mut product = BuildProduct::current().map_err(|_| -95)?;
    view.initialize_timeout(current, &mut product, services)
        .map_err(|error| match error {
            timeout_runtime::Error::Parent(errno) => errno,
            timeout_runtime::Error::Service(status) => status_errno(status),
            _ => -5,
        })
}

/// Read-only GV100 registers logged for bring-up when the module parameter
/// asks for it: identity, interrupt and engine enables, PTIMER, the FIFO
/// configuration with its PBDMA runlist masks, the 64 device-info words, the
/// local memory range and the control and security words of the PMU, SEC2,
/// FECS and GPCCS Falcons. Each entry is a first offset and a word count.
static INVENTORY: [(u32, u32); 23] = [
    (0x0000_0000, 2),
    (0x0000_0a00, 1),
    (0x0000_0100, 2),
    (0x0000_0140, 2),
    (0x0000_0200, 1),
    (0x0000_1100, 1),
    (0x0000_1140, 1),
    (0x0000_9080, 1),
    (0x0000_9400, 1),
    (0x0000_9410, 1),
    (0x0008_8000, 4),
    (0x0000_2004, 1),
    (0x0000_2390, 16),
    (0x0002_2700, 64),
    (0x0010_0ce0, 1),
    (0x0010_a100, 1),
    (0x0010_a240, 1),
    (0x0008_7100, 1),
    (0x0008_7240, 1),
    (0x0040_9100, 1),
    (0x0040_9240, 1),
    (0x0041_a100, 1),
    (0x0041_a240, 1),
];

/// Diagnostic only. It performs no writes and is not part of initialization.
fn log_register_inventory(lease: &GpuLease) -> Result<(), i32> {
    let mut guard = unsafe { lease.lock_register_io() }?;
    for &(first, count) in INVENTORY.iter() {
        for index in 0..count {
            let offset = first + index * 4;
            let value = guard.read(offset)?;
            unsafe { nv_rs_hardware_inventory_log(guard.pci_token(), offset, value) };
        }
    }
    Ok(())
}

/// Read-only Kepler (`GK10x`) registers logged when `hardware_inventory=1`.
///
/// The 580.178.04 inventory table above describes a different register layout;
/// these reads settle the 470.256.02 REA questions against real silicon before
/// any Kepler write path exists: identity (`PMC_BOOT_0`/`PMC_BOOT_42` at
/// `0xa00`), PTOP topology (`0x22438` FBP count, `0x2243c` FBPA count,
/// `0x22554` FBPA override bitmap), candidate local-memory words (`0x100ce0`,
/// `0x1183a4`, broadcast `0x10f20c`, FBPA0/1 `0x11020c`/`0x11120c`), timer,
/// and the PMU/FECS/GPCCS/SEC2 Falcon control registers. Every access is a
/// single read.
static KEPLER_INVENTORY: [(u32, u32); 23] = [
    (0x0000_0000, 2),   // PMC_BOOT_0/1
    (0x0000_0a00, 1),   // PMC_BOOT_42 (Kepler identity word)
    (0x0000_00a8, 4),   // Maxwell-era 0xa8 block; unimplemented on GK107
    (0x0000_0140, 2),   // PMC_INTR_EN_0/1 (Kepler)
    (0x0000_0200, 1),   // PMC_ENABLE
    (0x0002_2430, 12),  // PTOP scalar topology block (0x22438 FBP, 0x2243c FBPA)
    (0x0002_2540, 8),   // PTOP 0x22548/0x22554 FBPA override bitmap
    (0x0002_1c00, 8),   // fuse block near 0x21c14 (Maxwell-only)
    (0x0010_0c00, 8),   // NV_PFB_CSTATUS/geometry candidates
    (0x0010_0ce0, 1),   // 470 `_nv030509rm` word (unimplemented on GK107)
    (0x0010_f20c, 1),   // Maxwell broadcast FBPA CSTATUS
    (0x0011_020c, 4),   // FBPA0 CSTATUS + following words
    (0x0011_83a4, 1),   // 470 `_nv030508rm` word (unimplemented on GK107)
    (0x0010_0800, 1),   // probe #2 FBPA enable candidate
    (0x0011_1200, 12),  // FBPA1 unit window: CSTATUS at 0x11120c
    (0x0000_9400, 4),   // PTIMER
    (0x0010_a100, 1),   // PMU FALCON_CPUCTL
    (0x0008_7100, 1),   // SEC2 FALCON_CPUCTL (unimplemented on GK107)
    (0x0040_9100, 1),   // FECS FALCON_CPUCTL
    (0x0041_a100, 1),   // GPCCS FALCON_CPUCTL
    (0x0002_2700, 64),  // NV_PTOP_DEVICE_INFO(0..0x3f)
    (0x0010_0c80, 1),   // PFB/MMU control word
    (0x0010_0cac, 2),   // PFB/MMU inherited words
];

/// Probe #2 strided sweep: `(first, stride, count)` words across the PFB
/// aperture and Falcon window candidates, read-only.
static KEPLER_INVENTORY_STRIDED: [(u32, u32, u32); 2] = [
    (0x0010_020c, 0x1000, 32),
    (0x0008_4100, 0x1000, 7),
];

/// Diagnostic only: read the Kepler register inventory. No write is made.
fn log_kepler_inventory(lease: &GpuLease) -> Result<(), i32> {
    let mut guard = unsafe { lease.lock_register_io() }?;
    for &(first, count) in KEPLER_INVENTORY.iter() {
        for index in 0..count {
            let offset = first + index * 4;
            let value = guard.read(offset)?;
            unsafe { nv_rs_hardware_inventory_log(guard.pci_token(), offset, value) };
        }
    }
    for &(first, stride, count) in KEPLER_INVENTORY_STRIDED.iter() {
        for index in 0..count {
            let offset = first + index * stride;
            let value = guard.read(offset)?;
            unsafe { nv_rs_hardware_inventory_log(guard.pci_token(), offset, value) };
        }
    }
    Ok(())
}

/// Diagnostic only. It performs no writes and is not part of initialization.
fn log_inventory(lease: &GpuLease) -> Result<(), i32> {
    log_register_inventory(lease)?;
    // Report whether the packed firmware container is installed and well
    // formed. Nothing is decoded or sent to the GPU here.
    let guard = unsafe { lease.lock_register_io() }?;
    let pci = guard.pci_token();
    drop(guard);
    let (error, records, bytes) = match unsafe { LoadedPack::request_gv100(pci) } {
        Ok(loaded) => match loaded.pack() {
            Ok(pack) => (0, pack.len(), loaded.size() as u32),
            Err(_) => (-22, 0, 0),
        },
        Err(firmware_pack::Error::Request(error)) => (error, 0, 0),
        Err(firmware_pack::Error::Format(_)) => (-22, 0, 0),
    };
    unsafe { nv_rs_hardware_inventory_firmware(pci, error, records, bytes) };
    Ok(())
}

struct McRegisters<'a>(&'a mut LockedGpuRegisters);
impl nv_rs_core::gpu::registers::RegisterIo for McRegisters<'_> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.0.read32(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.0.write32(offset, value)
    }
}
impl mc_load::Io for McRegisters<'_> {
    fn delay_us(&mut self, microseconds: u32) -> Result<(), NvStatus> {
        unsafe { nv_rs_os_busy_us(microseconds) };
        Ok(())
    }
}

/// Note codes logged by the first-open hardware bring-up stages.
const NOTE_MC_RESET: u32 = 0x4d43_0003;
const NOTE_MC_RESET_ENABLE: u32 = 0x4d43_0004;
const NOTE_CE_PREBOND: u32 = 0x5343_0002;
const NOTE_RESET_DIAGNOSTIC: u32 = 0x4d43_00d0;
const NOTE_MC_LOAD: u32 = 0x4d43_0001;
/// The PMC enable word or the bus interrupt mask could not be written back
/// at the end of first-open teardown (or the registers could not be locked
/// for it): the value that PMC enable should have.
const NOTE_RESTORE_FAILED: u32 = 0x4d43_00fe;

/// Services of the first-open engine reset _nv043609rm for the unified
/// first-open stage path. The full reset reaches only the register, delay
/// and bus methods; the partial-reset callees have no provider here.
/// Register I/O + PCI token surface shared by `McReset` across live `LockedGpuRegisters`
/// and deferred post-unload `PciCheckedIo` teardown (`fifo_bringup::PciFifoRegs`).
pub(crate) trait McResetIo: nv_rs_core::gpu::registers::RegisterIo {
    fn reset_pci_token(&self) -> *mut core::ffi::c_void;
}

impl McResetIo for LockedGpuRegisters {
    fn reset_pci_token(&self) -> *mut core::ffi::c_void {
        self.pci_token()
    }
}

#[cfg(not(nv_rs_edu_guest))]
impl McResetIo for crate::rmapi_engine::PciCheckedIo {
    fn reset_pci_token(&self) -> *mut core::ffi::c_void {
        self.0
    }
}

pub(crate) struct McReset<'a, R = LockedGpuRegisters>(pub(crate) &'a mut R);
impl<R: McResetIo> McReset<'_, R> {
    fn note(&mut self, value: u32) {
        // SAFETY: `reset_pci_token()` returns the live PCI token owned by the caller.
        unsafe { nv_rs_bringup_note(self.0.reset_pci_token(), NOTE_RESET_DIAGNOSTIC, value) };
    }
}
impl<R: McResetIo> nv_rs_core::gpu::registers::RegisterIo for McReset<'_, R> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.0.read32(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.0.write32(offset, value)
    }
}
impl<R: McResetIo> bus_stage::Diagnostics for McReset<'_, R> {
    fn log(&mut self, _module: u32, location: u32) -> Result<(), NvStatus> {
        self.note(location);
        Ok(())
    }
    fn log_status(
        &mut self,
        _module: u32,
        location: u32,
        _status: NvStatus,
    ) -> Result<(), NvStatus> {
        self.note(location);
        Ok(())
    }
    fn log_bus_timeout(
        &mut self,
        _module: u32,
        location: u32,
        address: u32,
        detail: u32,
        _bit0: u32,
    ) -> Result<(), NvStatus> {
        self.note(location);
        self.note(address);
        self.note(detail);
        Ok(())
    }
    fn assert_failed(&mut self, line: u32) -> Result<(), NvStatus> {
        self.note(line);
        Ok(())
    }
    fn nv046747(&mut self, _status: NvStatus, line: u32) -> Result<(), NvStatus> {
        self.note(line);
        Ok(())
    }
    fn nv046752(&mut self, _level: u32, _status: NvStatus, line: u32) -> Result<(), NvStatus> {
        self.note(line);
        Ok(())
    }
}
/// The function at OBJBUS+220 uses none of these; StateLoad proper does, and
/// its providers (BAR2 instance block, system-memory flush, GPU+22c8 object)
/// do not exist yet.
impl<R: McResetIo> bus_stage::LoadServices for McReset<'_, R> {
    fn nv030976(&mut self, _region: u32) -> Result<ExecutedStatus, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn gpu_slot_5c8(&mut self, _region: u32) -> Result<ExecutedStatus, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn gpu_1f80_slot_4e8(&mut self) -> Result<ExecutedStatus, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn bar2_instance_address(&mut self) -> Result<u64, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn bar2_instance_aperture(&mut self) -> Result<u8, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn nv039553(&mut self) -> Result<ExecutedStatus, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn nv036619(&mut self) -> Result<bool, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn gpu_22c8_11d8_present(&mut self) -> Result<bool, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn nv019282(&mut self, _id: u32, _byte: u8) -> Result<u8, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn nv019141(&mut self, _id: u32, _byte: u8) -> Result<u8, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
}
impl<R: McResetIo> mc_reset::Services for McReset<'_, R> {
    fn delay_us(&mut self, microseconds: u32) -> Result<(), NvStatus> {
        // SAFETY: bounded kernel busy-wait helper (`udelay`).
        unsafe { nv_rs_os_busy_us(microseconds) };
        Ok(())
    }
    /// Needs the FIFO engine table; only the partial reset asks for it.
    fn fifo_engine_reset_bit(
        &mut self,
        _descriptor: u32,
    ) -> Result<Result<u32, NvStatus>, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    /// Needs the constructed timer object; only the partial reset calls it.
    fn timer_slot_180(&mut self, _argument: u32) -> Result<ExecutedStatus, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    /// _nv018640rm on a bus object as its GV100 constructor leaves it: the
    /// function reads only the interrupt mask word at OBJBUS+668.
    fn bus_slot_220(&mut self) -> Result<ExecutedStatus, NvStatus> {
        let state = bus_stage::State {
            bus_460: 0,
            bus_461: 0,
            bus_467: 0,
            bus_469: 0,
            bus_5e4: 0,
            bus_5e8: 0,
            bus_5f0: 0,
            bus_664: 0,
            bus_668: bus_stage::INTERRUPT_MASK_AT_CONSTRUCT,
            gpu_4dd8: 0,
            gpu_1ec0_4384: 0,
        };
        let (_, status) = bus_stage::load_slot_220(self, state)?;
        Ok(ExecutedStatus::completed(status))
    }
    fn log_status(
        &mut self,
        _module: u32,
        location: u32,
        _status: NvStatus,
    ) -> Result<(), NvStatus> {
        self.note(location);
        Ok(())
    }
    fn nv046747(&mut self, _status: NvStatus, line: u32) -> Result<(), NvStatus> {
        self.note(line);
        Ok(())
    }
}
const NOTE_TIMER_INIT: u32 = 0x544d_0001;
const NOTE_TIMER_DIAGNOSTIC: u32 = 0x544d_00d0;

struct TimerInit<'a> {
    registers: &'a mut LockedGpuRegisters,
    clock: crate::clock::LinuxClock,
}
impl nv_rs_core::gpu::registers::RegisterIo for TimerInit<'_> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.registers.read32(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.registers.write32(offset, value)
    }
}
impl timer_init::Io for TimerInit<'_> {
    fn system_time(&mut self) -> Result<timer_init::SystemTime, NvStatus> {
        Ok(self.clock.system_time())
    }
    fn diagnostic(&mut self, event: timer_init::Diagnostic) -> Result<(), NvStatus> {
        let value = match event {
            timer_init::Diagnostic::ControlMessage4e => 0x4e,
            timer_init::Diagnostic::ControlMessage50 => 0x50,
            timer_init::Diagnostic::Assertion50 => 0x1050,
        };
        unsafe { nv_rs_bringup_note(self.registers.pci_token(), NOTE_TIMER_DIAGNOSTIC, value) };
        Ok(())
    }
}

/// GV100 timer StateInitLocked _nv059663rm. The timer object is not
/// constructed here: its byte 24e is the value the GV100 property initializer
/// _nv005844rm selects (clear) and its busy word starts at zero as the
/// original constructor leaves it.
fn timer_init_locked(lease: &GpuLease, guard: &mut LockedGpuRegisters) -> Result<NvStatus, i32> {
    let selection = unsafe {
        device_software::with(lease, guard, |view| {
            view.parent.with_image(|image| timer_init::Selection {
                gpu_90b: image[0x90b] != 0,
                timer_24e: false,
                gpu_998: image[0x998] != 0,
                gpu_69e4: u32::from_le_bytes([
                    image[0x69e4],
                    image[0x69e5],
                    image[0x69e6],
                    image[0x69e7],
                ]),
                gpu_e01: image[0xe01] != 0,
            })
        })
    }
    .map_err(|error| error.kernel)??;
    let mut state = timer_init::InitState::from_owner(0);
    // GP107M reads NV_PTIMER_TIME_CTRL (0x9430) as a 0xbad00200 PRI decode
    // fault, so the GV100 program_time bails and never seeds PTIMER. Route the
    // Pascal family onto the direct TIME_HI/TIME_LO seed the stock 580 driver
    // uses; a failed PMC_BOOT_0 read leaves the existing GV100 programming.
    let boot0 = guard.read(0x0).ok();
    let mut io = TimerInit {
        registers: guard,
        clock: crate::clock::LinuxClock,
    };
    let executed = match boot0 {
        Some(boot0) => {
            timer_init::initialize_locked_for_chip(&mut io, &mut state, &selection, boot0)
        }
        None => timer_init::initialize_locked(&mut io, &mut state, &selection),
    };
    executed
        .map(|executed| executed.status())
        .map_err(status_errno)
}

/// Note codes of the BAR2 bring-up level.
const NOTE_BAR2_STAGE: u32 = 0x4232_0001;
const NOTE_BAR2_BLOCK: u32 = 0x4232_0002;
const NOTE_BAR2_SELF_MAP: u32 = 0x4232_0003;
const NOTE_BAR2_PRAMIN: u32 = 0x4232_0004;
const NOTE_BAR2_VERIFY: u32 = 0x4232_0005;
const NOTE_BAR2_TEARDOWN: u32 = 0x4232_0006;

/// Placement notes. 0x10 to 0x17 carry the register words the placement is
/// computed from, in the order of `placement_register`; the fault-buffer
/// words are the value of the last read.
const NOTE_PLACEMENT_INPUT: u32 = 0x4232_0010;
const NOTE_PLACEMENT_CLASS: u32 = 0x4232_0018;
const NOTE_PLACEMENT_HIDDEN_LIMIT: u32 = 0x4232_0020;
/// Addresses are noted in 4 KiB pages.
const NOTE_PLACEMENT_RESERVED_BASE: u32 = 0x4232_0021;
const NOTE_PLACEMENT_RESERVED_SIZE: u32 = 0x4232_0022;
const NOTE_PLACEMENT_COMPTAG_STORE: u32 = 0x4232_0023;
const NOTE_PLACEMENT_MMU_READ_PAGE: u32 = 0x4232_0024;
const NOTE_PLACEMENT_MMU_WRITE_PAGE: u32 = 0x4232_0025;
const NOTE_PLACEMENT_FLUSH_PAGE: u32 = 0x4232_0026;
const NOTE_PLACEMENT_TEST_PAGE: u32 = 0x4232_0027;
const NOTE_PLACEMENT_WPR_SIZED: u32 = 0x4232_0028;
/// Base of the internal heap region with the cross-object sizes taken as
/// zero, which is the highest base the original can have.
const NOTE_PLACEMENT_INTERNAL_BASE: u32 = 0x4232_0029;
const NOTE_PLACEMENT_REFUSAL: u32 = 0x4232_002f;
/// Refusal reasons of the placement (value of `NOTE_PLACEMENT_REFUSAL`).
const REFUSAL_NOT_3D_CONTROLLER: u32 = 1;
const REFUSAL_REGISTER_WORD: u32 = 2;
/// Detail: `placement_error_code`.
const REFUSAL_PLACEMENT: u32 = 3;
/// The placement registers in note order. A match and not a table: the
/// module must not reference statics through the GOT.
const fn placement_register(index: usize) -> u32 {
    match index {
        0 => placement::FRAMEBUFFER_RANGE,
        1 => placement::ACCESS_COUNTER_ENTRIES,
        2 => FAULT_BUFFER_0_SIZE,
        3 => FAULT_BUFFER_1_SIZE,
        4 => placement::FIFO_CHANNELS,
        5 => placement::COPY_ENGINE_0_CAPABILITIES,
        6 => placement::LTC_GEOMETRY,
        _ => placement::LTC_COUNT,
    }
}
const FAULT_BUFFER_0_SIZE: u32 = 0x10_0e34;
const FAULT_BUFFER_1_SIZE: u32 = 0x10_0e48;
/// PCI configuration word 8 (revision and class code) in the BAR0 mirror.
const PCI_CLASS_REGISTER: u32 = 0x8_8008;
const PRAMIN_WINDOW_REGISTER: u32 = 0x1700;

struct Bar2Io<'a> {
    registers: &'a mut LockedGpuRegisters,
    default_us: u32,
    deadline_ns: u64,
}
impl bar2_setup::Io for Bar2Io<'_> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        nv_rs_core::gpu::registers::RegisterIo::read32(self.registers, offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        nv_rs_core::gpu::registers::RegisterIo::write32(self.registers, offset, value)
    }
    fn bar2_read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        crate::bar2_io::read32(self.registers.pci_token(), offset)
    }
    fn bar2_write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        crate::bar2_io::write32(self.registers.pci_token(), offset, value)
    }
    /// The mapping is uncached, so stores are not buffered.
    fn write_combine_flush(&mut self) {}
    fn timeout_start(&mut self, _wait: bar2_setup::Wait) {
        self.deadline_ns = crate::clock::LinuxClock
            .monotonic_ns()
            .saturating_add(u64::from(self.default_us) * 1000);
    }
    fn timeout_check(&mut self, _wait: bar2_setup::Wait) -> NvStatus {
        if crate::clock::LinuxClock.monotonic_ns() < self.deadline_ns {
            NvStatus::OK
        } else {
            bar2_setup::TIMEOUT
        }
    }
    /// The memory system's level-2 cache service (_nv041683rm) is not
    /// implemented, so the pattern test stops at its first use.
    fn l2_invalidate_evict(&mut self, _flags: u32) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
}

/// Register access of the placement chain. It remembers the first and the
/// last value read from each placement register.
struct PlacementIo<'a> {
    registers: &'a mut LockedGpuRegisters,
    first: [Option<u32>; 8],
    last: [u32; 8],
}
impl nv_rs_core::gpu::registers::RegisterIo for PlacementIo<'_> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        let value = nv_rs_core::gpu::registers::RegisterIo::read32(self.registers, offset)?;
        let mut index = 0;
        while index < 8 {
            if placement_register(index) == offset {
                self.first[index].get_or_insert(value);
                self.last[index] = value;
            }
            index += 1;
        }
        Ok(value)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        nv_rs_core::gpu::registers::RegisterIo::write32(self.registers, offset, value)
    }
}
impl nv_rs_core::gpu::gmmu_fault_buffer_size::Services for PlacementIo<'_> {
    /// Only the rewrite form of _nv040937rm logs; its predicates are clear here.
    fn log(&mut self, _module: u32, _location: u32) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn nv046745(&mut self, _line: u32) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
}

fn placement_error_code(error: placement::Error) -> u32 {
    match error {
        placement::Error::Asserted(line) => 0x1000_0000 | line,
        placement::Error::Status(status) => 0x2000_0000 | status,
        placement::Error::Levels(error) => 0x3000_0000 | (bar2_error_code(error) & 0xff),
        placement::Error::Regions => 0x4000_0000,
        placement::Error::NoSpace => 0x5000_0000,
        placement::Error::Capacity => 0x6000_0000,
        placement::Error::Foreign => 0x7000_0000,
        placement::Error::Register(status) => 0x8000_0000 | status.0,
    }
}

/// The first-open placement from the registers of this board, read in the
/// original order: LTC count and framebuffer range (region table,
/// _nv043988rm), LTC geometry (_nv045238rm), then the hidden-range chain of
/// _nv039316rm, which also rewrites the two fault-buffer size registers with
/// bit 30 set as _nv040937rm does. Those two registers are written back
/// afterwards if that changed them.
///
/// Refused, with the reason noted: a board whose PCI base/sub-class is neither
/// 3D controller (`0x030200`, headless Tesla V100) nor VGA controller
/// (`0x030000`, display-equipped Quadro GV100 / TITAN V), a register word with
/// the PRI error signature, and every input for which the original asserts or
/// fails. On `0x030000` boards with display not fused off (`0x21c04` bit 0 == 0),
/// `first_open_with_display` adds the 64 KiB `DisplayInstanceMemory` prefix
/// (`_nv037477rm`), any active `VGA_WORKSPACE_BASE` (`0x625f04`) reservation
/// (`_nv060370rm` / `_nv044084rm`), and the 4-head ISO internal-heap
/// reservation (`_nv043815rm`).
/// Assumed and not checked here: no registry override of the original
/// (RMBug1848110War, RMBar2ApertureSizeMB, RMSetMmuDummyPageSize,
/// OverrideFbSize, instance-location overrides), the GV100 defaults of the
/// objects this path does not construct (`HiddenConfig::GV100_FIRST_OPEN`),
/// and no retired page inside the top of the internal heap region.
#[inline(never)]
fn compute_placement(
    guard: &mut LockedGpuRegisters,
    verified_display: Option<placement::VerifiedDisplayClass>,
) -> Result<placement::Placement, i32> {
    let pci = guard.pci_token();
    let note = |code, value| unsafe { nv_rs_bringup_note(pci, code, value) };
    let refuse = |reason, detail| {
        note(NOTE_PLACEMENT_REFUSAL, reason);
        note(NOTE_PLACEMENT_REFUSAL, detail);
        note(NOTE_BAR2_STAGE, 0xffff_0001);
        Err(-95)
    };
    let verified = match verified_display {
        Some(v) => v,
        None => match placement::verify_vga_display_class(guard.read(PCI_CLASS_REGISTER), || {
            guard.read(placement::DISPLAY_FUSE)
        }) {
            Ok(v) => v,
            Err(placement::DisplayVerifyError::BadRegisterWord(reg)) => {
                return refuse(REFUSAL_REGISTER_WORD, reg);
            }
            Err(placement::DisplayVerifyError::Io { errno, .. }) => return Err(errno),
        },
    };
    let class = verified.pci_class;
    note(NOTE_PLACEMENT_CLASS, class);
    let base_class = class >> 8;
    if base_class != 0x03_0200 && base_class != 0x03_0000 {
        return refuse(REFUSAL_NOT_3D_CONTROLLER, class);
    }
    // Reuse the VGA display classification verified during pre_init before mc_reset /
    // mc_load ran so display-aware placement is always consistent with PDISP state.
    let (display, vga_workspace) = match verified.vga_display_present {
        Some(true) => {
            let vga = guard.read(placement::VGA_WORKSPACE_BASE)?;
            if vga == u32::MAX || vga >> 20 == 0xbad {
                return refuse(REFUSAL_REGISTER_WORD, placement::VGA_WORKSPACE_BASE);
            }
            (Some(placement::DisplayReservation::GV100), Some(vga))
        }
        Some(false) | None => (None, None),
    };
    let mut io = PlacementIo {
        registers: guard,
        first: [None; 8],
        last: [0; 8],
    };
    let read = |io: &mut PlacementIo, offset| {
        nv_rs_core::gpu::registers::RegisterIo::read32(io, offset).map_err(|_| -5)
    };
    let ltc_count = read(&mut io, placement::LTC_COUNT)?;
    let framebuffer_range = read(&mut io, placement::FRAMEBUFFER_RANGE)?;
    let ltc_geometry = read(&mut io, placement::LTC_GEOMETRY)?;
    let hidden =
        placement::hidden_aperture_bytes(&mut io, placement::HiddenConfig::GV100_FIRST_OPEN);
    let (first, last) = (io.first, io.last);
    // _nv040937rm leaves bit 30 set; this path leaves the registers as found.
    let mut index = 2;
    while index < 4 {
        if let Some(found) = first[index] {
            if found != last[index] {
                guard.write(placement_register(index), found)?;
            }
        }
        index += 1;
    }
    // A read the PRI hub rejected returns 0xbadXXXXX.
    let mut rejected = None;
    let mut index = 0;
    while index < 8 {
        note(NOTE_PLACEMENT_INPUT + index as u32, last[index]);
        if first[index].is_some() && last[index] >> 20 == 0xbad && rejected.is_none() {
            rejected = Some(placement_register(index));
        }
        index += 1;
    }
    if let Some(register) = rejected {
        return refuse(REFUSAL_REGISTER_WORD, register);
    }
    let computed = hidden.and_then(|hidden_bytes| {
        placement::first_open_with_display(
            placement::Inputs {
                framebuffer_range,
                hidden_bytes,
                ltc_geometry,
                ltc_count,
                workaround: false,
                attribute_bytes: 0,
                other_heap_bytes: 0,
            },
            display,
            vga_workspace,
        )
    });
    let computed = match computed {
        Ok(computed) => computed,
        Err(error) => return refuse(REFUSAL_PLACEMENT, placement_error_code(error)),
    };
    let pages = |address: u64| (address >> 12) as u32;
    note(
        NOTE_PLACEMENT_HIDDEN_LIMIT,
        computed.ranges.hidden_limit as u32,
    );
    note(NOTE_PLACEMENT_RESERVED_BASE, pages(computed.reserved_base));
    note(NOTE_PLACEMENT_RESERVED_SIZE, computed.reserved_size as u32);
    note(
        NOTE_PLACEMENT_COMPTAG_STORE,
        computed.comptag_store.map_or(0, pages),
    );
    note(NOTE_PLACEMENT_MMU_READ_PAGE, pages(computed.mmu_read_page));
    note(
        NOTE_PLACEMENT_MMU_WRITE_PAGE,
        pages(computed.mmu_write_page),
    );
    note(NOTE_PLACEMENT_FLUSH_PAGE, pages(computed.flush_page));
    note(NOTE_PLACEMENT_TEST_PAGE, pages(computed.test_page));
    note(
        NOTE_PLACEMENT_WPR_SIZED,
        computed.later_wpr_sized_request.map_or(0xffff_ffff, pages),
    );
    note(NOTE_PLACEMENT_INTERNAL_BASE, pages(computed.internal_base));
    Ok(computed)
}

fn bar2_error_code(error: bar2_setup::Error) -> u32 {
    match error {
        bar2_setup::Error::Unsupported => 1,
        bar2_setup::Error::Layout => 2,
        bar2_setup::Error::Address => 3,
        bar2_setup::Error::Window(_) => 4,
        bar2_setup::Error::Verify(_) => 5,
        bar2_setup::Error::Register(status) => 0x1000_0000 | status.0,
        bar2_setup::Error::Timeout(wait) => 0x2000_0000 | wait.line(),
        bar2_setup::Error::Wait(wait, _) => 0x3000_0000 | wait.line(),
        bar2_setup::Error::Cache(status) => 0x5000_0000 | status.0,
    }
}

/// Levels 5 to 9 when they run with BAR2 bound, and their results.
struct Upper<'a> {
    firmware: Option<&'a Result<LoadedPack, crate::firmware_pack::Error>>,
    /// The level asked for: 7, 8 or 9.
    level: u32,
    /// Whether `upper_levels` was reached.
    ran: bool,
    nvdec: Option<Result<(), i32>>,
    fifo: Option<Result<(), i32>>,
    graphics: Option<Result<(), i32>>,
    acr: Option<Result<(), i32>>,
    pmu: Option<Result<(), i32>>,
    runtime_retirement: Option<bar1_bringup::RuntimeRetirement>,
}

/// Levels 5 and 6 inside the BAR2 step, with level 7, level 8 or level 9.
///
/// Level 7 runs Graphics InitLocked, StateLoad and StateUnload
/// (`gr_bringup`) between the host load and the host unload of level 6, on
/// the heap as level 6 has it alone. No ACR routine is called at level 7.
///
/// Level 8 is the ACR level and does not run the Graphics level: the
/// requests the original makes before the runlist buffers come first on the
/// heap model (`acr_bringup::place_first`); when they cannot be made, level 6
/// runs on the heap as it does alone and level 8 refuses.
///
/// Level 9 places the same requests and then runs the ACR level between the
/// host load and the host unload of level 6, with `pmu_bringup` inside it
/// between the ACR load and the ACR unload: the host stays loaded and the
/// regions stay set while Graphics is loaded and the firmware processors are
/// started, as in the original.
#[inline(never)]
fn upper_levels(
    lease: &GpuLease,
    guard: &mut LockedGpuRegisters,
    plan: &bar2_setup::Plan,
    computed: &placement::Placement,
    upper: &mut Upper<'_>,
) -> Option<bar1_bringup::RuntimeRetirement> {
    let pci = guard.pci_token();
    upper.ran = true;
    let acr = upper.level >= 8;
    let top_not_run = |pci| {
        if acr {
            acr_bringup::not_run(pci);
            if upper.level >= 9 {
                pmu_bringup::not_run(pci);
            }
        } else {
            gr_bringup::not_run(pci);
        }
    };
    let Some(firmware) = upper.firmware else {
        top_not_run(pci);
        return None;
    };
    let nvdec = nvdec_bringup::run(lease, guard, firmware);
    upper.nvdec = Some(nvdec.map(|_| ()));
    let Ok(nvdec_present) = nvdec else {
        unsafe { nv_rs_bringup_note(pci, fifo_bringup::NOTE_STAGE, fifo_bringup::STAGE_NOT_RUN) };
        top_not_run(pci);
        return None;
    };
    let mut heap = computed.heap_after_test().ok();
    if !acr {
        let mut graphics = gr_bringup::Level::new(lease, firmware, computed);
        let fifo = fifo_bringup::run(lease, guard, heap, Some(&mut graphics));
        upper.fifo = Some(fifo.map(|_| ()));
        // The host load did not complete, so the level was not called.
        upper.graphics = Some(graphics.result.unwrap_or_else(|| {
            gr_bringup::not_run(pci);
            Err(-95)
        }));
        return None;
    }
    let mut placed = None;
    if let Some((after, first)) = heap
        .as_ref()
        .and_then(|model| acr_bringup::place_first(pci, model, nvdec_present))
    {
        heap = Some(after);
        placed = Some(first);
    }
    if upper.level >= 9 {
        let mut level = pmu_bringup::Level {
            lease,
            firmware,
            plan,
            computed,
            placed,
            acr: None,
            result: None,
            runtime_retirement: None,
            skip_reset: None,
            falcons_started: false,
        };
        let fifo = fifo_bringup::run(lease, guard, heap, Some(&mut level));
        upper.fifo = Some(fifo.map(|_| ()));
        if !fifo_bringup::Between::defer_fifo_unload(&level) {
            level.post_unload(guard);
        } else {
            #[cfg(not(nv_rs_edu_guest))]
            if let (Some(retirement), Some(skip_reset)) = (
                level.runtime_retirement,
                level.deferred_post_unload_skip_reset(),
            ) {
                // SAFETY: `retirement.slot` owns the deferred `RuntimeHoldState` in `LIVE_ENGINES`.
                unsafe {
                    crate::rmapi_node::set_runtime_deferred_post_unload(
                        retirement.slot,
                        skip_reset,
                    );
                }
            }
        }
        // Without a completed host load neither level was called.
        upper.acr = Some(level.acr.unwrap_or_else(|| {
            acr_bringup::not_run(pci);
            Err(-95)
        }));
        upper.pmu = Some(level.result.unwrap_or_else(|| {
            pmu_bringup::not_run(pci);
            Err(-95)
        }));
        return level.runtime_retirement;
    }
    let fifo = fifo_bringup::run(lease, guard, heap, None);
    upper.fifo = Some(fifo.map(|_| ()));
    match fifo {
        Ok(after) => {
            upper.acr = Some(acr_bringup::run(
                lease,
                guard,
                firmware,
                plan,
                computed.comptag_store,
                after,
                placed,
                None,
            ));
        }
        Err(_) => acr_bringup::not_run(pci),
    }
    None
}

/// Bring-up level 4: the BAR2 part of the GV100 KernelBus InitLocked body
/// (_nv039592rm) on the placement computed from this board's registers
/// (`compute_placement`), a read of the first page-directory words through
/// the new BAR2 mapping and through PRAMIN, then the unbind tail and the
/// saved window. Framebuffer words it wrote stay written. On success it
/// returns the heap model after the test page was released, from which a
/// later level places its own requests.
///
/// With `upper`, levels 5 to 8 run while the space is bound, between the
/// read-back diagnostics and the unbind tail, as the original has BAR2 bound
/// from KernelBus InitLocked on. The register accesses of each level are the
/// same either way.
///
/// With `bar1` (module parameter `bringup_bar1`), the BAR1 option
/// (`bar1_bringup::run`) follows while the space is still bound, and its
/// result is stored there. Without it no BAR1 access is made and the
/// function is as it was for levels 4 to 9.
#[inline(never)]
fn bar2_diag_verify(
    pci: *mut core::ffi::c_void,
    io: &mut Bar2Io<'_>,
    window: &mut pramin::Window,
    plan: &bar2_setup::Plan,
) {
    let note = |code, value| unsafe { nv_rs_bringup_note(pci, code, value) };
    let offset = plan.page_levels_va() as u32;
    for word in [offset, offset + 4] {
        match bar2_setup::Io::bar2_read32(io, word) {
            Ok(value) => note(NOTE_BAR2_SELF_MAP, value),
            Err(status) => note(NOTE_BAR2_SELF_MAP, 0x8000_0000 | status.0),
        }
    }
    let directory = plan.page_directory();
    let through_pramin =
        bar2_setup::Io::write32(io, PRAMIN_WINDOW_REGISTER, (directory >> 16) as u32).and_then(
            |()| {
                let low = bar2_setup::Io::read32(io, 0x70_0000 + (directory & 0xffff) as u32)?;
                let high = bar2_setup::Io::read32(io, 0x70_0004 + (directory & 0xffff) as u32)?;
                Ok((low, high))
            },
        );
    match through_pramin {
        Ok((low, high)) => {
            note(NOTE_BAR2_PRAMIN, low);
            note(NOTE_BAR2_PRAMIN, high);
        }
        Err(status) => note(NOTE_BAR2_PRAMIN, 0x8000_0000 | status.0),
    }
    *window = pramin::Window::new();
    let verified = bar2_setup::set_default_window(io, window, plan)
        .and_then(|()| bar2_setup::verify(io, window, plan));
    note(
        NOTE_BAR2_VERIFY,
        match verified {
            Ok(()) => 0,
            Err(error) => bar2_error_code(error),
        },
    );
}

#[inline(never)]
fn bar2_setup_run(
    pci: *mut core::ffi::c_void,
    io: &mut Bar2Io<'_>,
    window: &mut pramin::Window,
    plan: &bar2_setup::Plan,
) -> Result<(), bar2_setup::Error> {
    let note = |code, value| unsafe { nv_rs_bringup_note(pci, code, value) };
    let mut outcome = bar2_setup::set_default_window(io, window, plan);
    note(NOTE_BAR2_STAGE, 0x0001_0000 | u32::from(outcome.is_err()));
    if outcome.is_ok() {
        outcome = bar2_setup::setup_gpu_va_space(io, window, plan);
        note(NOTE_BAR2_STAGE, 0x0002_0000 | u32::from(outcome.is_err()));
    }
    if outcome.is_ok() {
        outcome = bar2_setup::commit(io, window, plan);
        note(NOTE_BAR2_STAGE, 0x0003_0000 | u32::from(outcome.is_err()));
    }
    outcome
}

pub(super) fn bar1_diagnostic_status(
    bar2_setup: Result<(), bar2_setup::Error>,
    runtime_retirement: Result<(), i32>,
) -> Result<(), i32> {
    bar2_setup.map_err(|_| -95).and(runtime_retirement)
}

fn finish_stage_teardown(
    runtime_retirement: Option<bar1_bringup::RuntimeRetirement>,
    teardown: impl FnOnce() -> Result<(), i32>,
) -> Result<(), i32> {
    let teardown_result = teardown();
    if let Some(retirement) = runtime_retirement {
        return retirement.startup.and(Err(retirement.error));
    }
    teardown_result
}

#[inline(never)]
fn bar2_bringup(
    lease: &GpuLease,
    guard: &mut LockedGpuRegisters,
    verified_display: Option<placement::VerifiedDisplayClass>,
    upper: Option<&mut Upper<'_>>,
    bar1: Option<&mut Option<Result<(), i32>>>,
) -> Result<Option<placement::InternalHeap<4>>, i32> {
    let pci = guard.pci_token();
    let note = |code, value| unsafe { nv_rs_bringup_note(pci, code, value) };
    let default_us = unsafe {
        device_software::with(lease, guard, |mut view| {
            view.with_timeout_data(|data| data.default_us)
        })
    }
    .map_err(|error| error.kernel)?
    .map_err(|_| -95)?;
    let computed = compute_placement(guard, verified_display)?;
    let saved_window = guard.read(PRAMIN_WINDOW_REGISTER)?;
    let inputs = bar2_setup::Inputs {
        visible_limit: computed.ranges.visible_limit,
        hidden_base: computed.ranges.hidden_base,
        hidden_limit: computed.ranges.hidden_limit,
        rm_aperture_limit: placement::DEFAULT_RM_APERTURE_LIMIT,
        // `bar2_setup::Plan` places [BAR1_inst, BAR2_inst, PD, PT] starting at
        // `reserved_base`. On display-enabled GV100 SKUs, DisplayInstanceMemory
        // precedes BAR1_inst inside `[computed.reserved_base .. bar1_instance_block())`;
        // on headless Tesla V100 `layout.bar1_instance == 0` so this is identical.
        reserved_base: computed.bar1_instance_block(),
        // _nv039600rm: MemoryManager+830 megabytes less 1 MiB.
        default_window: (computed.megabytes << 20) - 0x10_0000,
        flush_page: computed.flush_page,
        verify_page: computed.test_page,
    };
    let plan = match bar2_setup::Plan::new(inputs) {
        Ok(plan) => plan,
        Err(error) => {
            note(NOTE_BAR2_STAGE, 0xffff_0002);
            note(NOTE_BAR2_STAGE, bar2_error_code(error));
            return Err(-95);
        }
    };
    let mapped = unsafe { nv_rs_pci_bar2_map(pci, plan.bar2_mapping_bytes()) };
    if mapped != 0 {
        note(NOTE_BAR2_STAGE, 0xffff_0003);
        return Err(mapped);
    }
    let mut window = pramin::Window::new();
    let mut io = Bar2Io {
        registers: guard,
        default_us,
        deadline_ns: 0,
    };
    let outcome = bar2_setup_run(pci, &mut io, &mut window, &plan);
    if let Err(error) = outcome {
        note(NOTE_BAR2_STAGE, bar2_error_code(error));
    }
    if let Ok(block) = bar2_setup::Io::read32(&mut io, 0x1714) {
        note(NOTE_BAR2_BLOCK, block);
    }
    if outcome.is_ok() {
        bar2_diag_verify(pci, &mut io, &mut window, &plan);
    }
    let runtime_retirement = match (upper, &outcome) {
        (Some(upper), Ok(())) => {
            upper.runtime_retirement = upper_levels(lease, guard, &plan, &computed, upper);
            upper.runtime_retirement
        }
        _ => None,
    };
    if let Some(bar1) = bar1 {
        let retired = runtime_retirement.map_or(Ok(()), |retirement| Err(retirement.error));
        *bar1 = Some(match bar1_diagnostic_status(outcome, retired) {
            Ok(()) => bar1_bringup::run(guard, &plan, &computed, default_us),
            Err(error) => {
                bar1_bringup::not_run(pci);
                Err(error)
            }
        });
    }
    teardown_bar2(guard, default_us, saved_window, &mut window, &plan, runtime_retirement)?;
    outcome.map_err(|_| -5)?;
    Ok(computed.heap_after_test().ok())
}

#[inline(never)]
fn teardown_bar2(
    guard: &mut LockedGpuRegisters,
    default_us: u32,
    saved_window: u32,
    window: &mut pramin::Window,
    plan: &bar2_setup::Plan,
    runtime_retirement: Option<bar1_bringup::RuntimeRetirement>,
) -> Result<(), i32> {
    let pci = guard.pci_token();
    let mut io = Bar2Io {
        registers: guard,
        default_us,
        deadline_ns: 0,
    };
    let torn_down = if runtime_retirement.is_some_and(bar1_bringup::RuntimeRetirement::retains_hardware) {
        // RMAPI refused engine retirement (for example IRQ quiescence failed):
        // keep hardware BAR2 bound so retained channels/runlists do not lose
        // BAR2 access. `DeferredRuntimeHold` retains `bar2_disable_pending` and
        // unbinds BAR2 only after `retire_engine` confirms teardown.
        Err(bar2_setup::Error::Register(nv_rs_core::rmapi::status::BUSY_RETRY))
    } else if runtime_retirement.is_some() {
        bar2_setup::unbind_checked(&mut io)
    } else {
        bar2_setup::teardown(&mut io, window, plan)
    };
    let status = torn_down.map_or_else(bar2_error_code, |()| 0);
    unsafe {
        nv_rs_bringup_note(pci, NOTE_BAR2_TEARDOWN, status);
        nv_rs_pci_bar2_unmap(pci);
    }
    let restored = guard.write(PRAMIN_WINDOW_REGISTER, saved_window);
    #[cfg(not(nv_rs_edu_guest))]
    if let (Ok(()), Some(retirement)) = (torn_down, runtime_retirement) {
        unsafe { crate::rmapi_node::confirm_runtime_bar2_disabled(retirement.slot) };
    }
    restored.and(torn_down.map_err(|_| -5))
}

/// Unified owner of the GPU lock interval and hardware bring-up stages for
/// the unicast first-open stage wrappers (`stage::pre_init` / `_nv031503rm`,
/// `stage::init` / `_nv031501rm`, `stage::load` / `_nv031502rm`) and teardown.
///
/// The original takes every GPU lock for the INIT module. This owner takes
/// the selected GPU's operation mutex while the caller holds the RM API lock.
///
/// `level == 0` keeps the default no-write gate: `stage::pre_init` runs the
/// retained GPU image sanity check and stops at `state_pre_init` with
/// `NvStatus::NOT_SUPPORTED` (`-EOPNOTSUPP`), performing zero register writes.
///
/// `level >= 1` (selected by `bringup=1..=9` or `runtime_engines=1` which sets
/// `level = 9`) executes the real GV100 hardware bring-up stages through the
/// faithful unicast stage pipeline:
/// - `stage::pre_init` (`_nv031503rm`): sanity gate, cold-POST VBIOS PMU
///   Devinit (`_nv031121rm` / `_nv000283rm`) on the normal path when scratch
///   0 bit 0 and `0x2240c` bit 1 are both clear,
///   PMC/BUS register save, and pre-stage engine reset (`_nv043609rm`,
///   level >= 3).
/// - `stage::init` (`_nv031501rm`): `OBJMC` engine enable (`mc_load::load`)
///   and `OBJTMR` `StateInitLocked` (`timer_init_locked`, level >= 2).
/// - `stage::load` (`_nv031502rm`): `KernelBus` BAR2 setup (`bar2_bringup`,
///   level >= 4), Levels 5–9 (`nvdec_bringup`, `fifo_bringup`, `gr_bringup` +
///   golden GR context, `acr_bringup`, `pmu_bringup` + SEC2/FECS/GPCCS),
///   `bar1_bringup` (when `bringup_bar1=1` or persistent `run_runtime_hold`
///   when `runtime_engines=1`), reverse-order engine unload, and the faithful
///   `stage::load` tail (`gpu_e01`, `nv038618`, `gpu_4de7_and_52f9`,
///   `link_encryption`, `attach_mask`, `set_system_encryption`,
///   `record_init_status`).
/// - `teardown()`: optional post-bring-up inventory pass, unconditional
///   `PMC_ENABLE` / `BUS_INTR_EN_0` restore, and ACR WPR region check.
struct StageOwner<'a> {
    lease: &'a GpuLease,
    guard: Option<LockedGpuRegisters>,
    firmware: Option<Result<LoadedPack, firmware_pack::Error>>,
    level: u32,
    runtime: bool,
    inventory: bool,
    bar1_option: bool,
    pci_token: *mut core::ffi::c_void,
    probed_gpu: stage::ProbedGpu,
    verified_display: Option<placement::VerifiedDisplayClass>,
    gpu_1f70_190a: Option<bool>,
    gpu_52fc: bool,
    gpu_6d29: bool,
    gpu_e01: bool,
    gpu_4de7_and_52f9: bool,
    system_encryption: bool,
    /// Raw `gv100_cg` module parameter (#1803), validated at the start of
    /// the open; `run_load` maps it through `Gv100CgMode::from_param`.
    gv100_cg: u32,
    /// Baselines the opt-in OBJBUS provider saved during StateLoad; the
    /// teardown restores them in reverse order.
    #[cfg(not(nv_rs_edu_guest))]
    gv100_objbus_saved: Option<crate::gv100_objbus_load::SavedRegs>,
    /// Baselines the opt-in OBJBIF provider (`gv100_cg=2`) saved during
    /// StateLoad; the teardown restores them in reverse order.
    #[cfg(not(nv_rs_edu_guest))]
    gv100_objbif_saved: Option<crate::gv100_objbus_load::SavedRegs>,
    saved_regs: Option<(u32, u32)>,
    mc_reset_status: Option<Result<NvStatus, NvStatus>>,
    mc_load_status: Option<Result<NvStatus, NvStatus>>,
    timer_status: Option<Result<NvStatus, i32>>,
    bar2_result: Option<Result<Option<placement::InternalHeap<4>>, i32>>,
    nvdec_result: Option<Result<(), i32>>,
    fifo_result: Option<Result<(), i32>>,
    graphics_result: Option<Result<(), i32>>,
    acr_result: Option<Result<(), i32>>,
    pmu_result: Option<Result<(), i32>>,
    runtime_retirement: Option<bar1_bringup::RuntimeRetirement>,
    bar1_result: Option<Result<(), i32>>,
    upper_ran: bool,
    stage_errno: Option<i32>,
    #[cfg(test)]
    cold_post_override: Option<fn() -> Result<(), i32>>,
}

#[cfg(test)]
static PRE_INIT_CONTINUED: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);
#[cfg(test)]
static PRE_INIT_DEVINIT_ENTERED: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);
#[cfg(test)]
static FIRST_OPEN_INIT_LOAD: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);

fn run_pre_init_devinit(
    progress: crate::gpu::DevinitProgress,
    stage_errno: &mut Option<i32>,
    cold_post: impl FnOnce() -> Result<(), i32>,
) -> Result<(), NvStatus> {
    if progress == crate::gpu::DevinitProgress::DmaRetained {
        *stage_errno = Some(-5);
        return Err(NvStatus(0x40));
    }
    if let Err(error) = cold_post() {
        *stage_errno = Some(error);
        Err(NvStatus(0x40))
    } else {
        Ok(())
    }
}

fn run_init_load_after_pre_init(
    level: u32,
    pre_init: Result<NvStatus, NvStatus>,
    run: impl FnOnce(),
) {
    if level >= 1 && pre_init == Ok(NvStatus::OK) {
        run();
    }
}

impl<'a> StageOwner<'a> {
    fn new(
        lease: &'a GpuLease,
        firmware: Option<Result<LoadedPack, firmware_pack::Error>>,
        level: u32,
        runtime: bool,
        inventory: bool,
        bar1_option: bool,
        gv100_cg: u32,
    ) -> Self {
        Self {
            lease,
            guard: None,
            firmware,
            level,
            runtime,
            inventory,
            bar1_option,
            pci_token: core::ptr::null_mut(),
            probed_gpu: stage::ProbedGpu {
                gpu_id: 0,
                init_attempted: false,
                init_status: NvStatus::OK,
            },
            verified_display: None,
            gpu_1f70_190a: None,
            gpu_52fc: false,
            gpu_6d29: false,
            gpu_e01: false,
            gpu_4de7_and_52f9: false,
            system_encryption: false,
            gv100_cg,
            #[cfg(not(nv_rs_edu_guest))]
            gv100_objbus_saved: None,
            #[cfg(not(nv_rs_edu_guest))]
            gv100_objbif_saved: None,
            saved_regs: None,
            mc_reset_status: None,
            mc_load_status: None,
            timer_status: None,
            bar2_result: None,
            nvdec_result: None,
            fifo_result: None,
            graphics_result: None,
            acr_result: None,
            pmu_result: None,
            runtime_retirement: None,
            bar1_result: None,
            upper_ran: false,
            stage_errno: None,
            #[cfg(test)]
            cold_post_override: None,
        }
    }

    fn note_status(pci: *mut core::ffi::c_void, code: u32, status: Result<NvStatus, NvStatus>) {
        let value = match status {
            Ok(status) => status.0,
            Err(status) => 0x8000_0000 | status.0,
        };
        unsafe { nv_rs_bringup_note(pci, code, value) };
    }

    #[inline(never)]
    fn run_pre_init(&mut self) -> Result<ExecutedStatus, NvStatus> {
        let guard = self.guard.as_mut().ok_or(NvStatus::INVALID_LOCK_STATE)?;
        self.pci_token = guard.pci_token();
        // Original _nv000790rm pre-stage order:
        // 1. PTIMER InitLocked (line 649) so PTIMER ticks for Devinit delays.
        // 2. Cold-POST via VBIOS PMU Devinit when the normal-path scratch-0
        //    and 0x2240c posted bits are both clear.
        // 3. Engine reset (_nv043609rm, step 15 A.4).
        run_pre_init_devinit(guard.devinit_progress().get(), &mut self.stage_errno, || {
            #[cfg(test)]
            PRE_INIT_DEVINIT_ENTERED.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
            #[cfg(not(nv_rs_edu_guest))]
            {
            // Stock _nv060180rm normally reads scratch 0 (BAR0 0x1580) before
            // _nv000790rm tests 0x2240c. This mirrors only the live scratch
            // bit. On a later call after _nv059933rm sets OBJVBIOS+0x1728,
            // stock instead uses cached GPU+0x929: cached 1 with live bit 0
            // clear can make stock skip while this path launches; that cache
            // is set only after the first _nv000790rm gate, so this mismatch is
            // not reachable on ordinary first open. The display refinement
            // can only clear a live 1, so omitting it can only refuse where
            // stock launches. No hardware report has observed 0x1580 on a
            // cold card.
            let scratch0 = guard.read(nv_rs_core::gpu::acr_inputs::SCRATCH_BASE);
            let pre_devinit = guard.read(nv_rs_core::gpu::vbios_devinit::REG_DEVINIT_COMPLETED);
            let verified_cold_reset =
                matches!(pre_devinit, Ok(w) if crate::gpu::is_verified_cold_reset_word(w));
            let needs_cold_post = crate::devinit_bringup::cold_post_required(
                scratch0,
                pre_devinit,
                guard.devinit_progress().get(),
            );
            if verified_cold_reset {
                guard.mark_gv100_verified_cold_reset_seen();
                guard.retire_gv100_recovery_after_verified_reset();
            }
            if needs_cold_post {
                // PTIMER must tick for the devinit delays that follow. The
                // pre-devinit seed is intentionally non-fatal, but discarding
                // its result hid a real failure; record it as a bring-up note
                // (matching the level >= 2 timer path) so a Pascal regression
                // is observable without changing control flow.
                let timer = timer_init_locked(self.lease, guard);
                Self::note_status(
                    self.pci_token,
                    NOTE_TIMER_INIT,
                    timer.map_err(|_| NvStatus::NOT_SUPPORTED),
                );
                #[cfg(test)]
                let cold_post = self.cold_post_override.map_or_else(
                    || crate::devinit_bringup::cold_post_if_needed(guard, self.firmware.as_ref()),
                    |post| post(),
                );
                #[cfg(not(test))]
                let cold_post =
                    crate::devinit_bringup::cold_post_if_needed(guard, self.firmware.as_ref());
                cold_post?;
            }
            Ok(())
            }
            #[cfg(nv_rs_edu_guest)]
            {
                Ok(())
            }
        })?;
        #[cfg(test)]
        PRE_INIT_CONTINUED.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
        let image_fields = unsafe {
            device_software::with(self.lease, guard, |view| {
                view.parent.with_image(|image| {
                    let word = |at: usize| {
                        u32::from_le_bytes([image[at], image[at + 1], image[at + 2], image[at + 3]])
                    };
                    (
                        image[0x52fc] != 0,
                        image[0x6d29] != 0,
                        image[0xe01] != 0,
                        image[0x4de7] != 0 && image[0x52f9] != 0,
                        word(0xca4),
                        word(0x69e4),
                        word(0xdec),
                    )
                })
            })
        };
        let (gpu_52fc, gpu_6d29, gpu_e01, gpu_4de7_and_52f9, gpu_id, gpu_69e4, gpu_dec) =
            match image_fields {
                Ok(Ok(fields)) => fields,
                Ok(Err(errno)) => {
                    self.stage_errno = Some(errno);
                    return Err(NvStatus(0x40));
                }
                Err(error) => {
                    self.stage_errno = Some(error.kernel);
                    return Err(NvStatus(0x40));
                }
            };
        self.gpu_52fc = gpu_52fc;
        self.gpu_6d29 = gpu_6d29;
        self.gpu_e01 = gpu_e01;
        self.gpu_4de7_and_52f9 = gpu_4de7_and_52f9;
        self.probed_gpu.gpu_id = gpu_id;
        // On VGA-class GV100 boards with display not fused off (`0x21c04` bit 0 == 0),
        // stock 580.178.04 instantiates OBJDISP (`gpu+0x1f70`) with `+0x190a == 0`,
        // keeping `PMC_ENABLE` bit 30 (`PDISP`) enabled across `mc_reset` and `mc_load`.
        // Verify PCI class and (for VGA) display fuse once before mutating any engine
        // state, failing closed on unreadable/PRI-error registers so PDISP is never
        // cleared on a display-equipped board, and reuse the verified result in
        // `compute_placement`.
        #[cfg(not(nv_rs_edu_guest))]
        {
            let verified_display = match placement::verify_vga_display_class(
                guard.read(PCI_CLASS_REGISTER),
                || guard.read(placement::DISPLAY_FUSE),
            ) {
                Ok(v) => v,
                Err(err) => {
                    self.stage_errno = Some(err.errno());
                    return Err(NvStatus(0x40));
                }
            };
            self.verified_display = Some(verified_display);
            self.gpu_1f70_190a = verified_display.mc_gpu_1f70_190a();
        }
        let saved = match guard.read(mc_load::PMC_ENABLE) {
            Ok(v) => v,
            Err(errno) => {
                self.stage_errno = Some(errno);
                return Err(NvStatus(0x40));
            }
        };
        let saved_bus_mask = match guard.read(bus_stage::BUS_INTR_EN_0) {
            Ok(v) => v,
            Err(errno) => {
                self.stage_errno = Some(errno);
                return Err(NvStatus(0x40));
            }
        };
        self.saved_regs = Some((saved, saved_bus_mask));
        if self.level >= 3 && unsafe { nv_rs_runtime_engines() } {
            // CEs were left disabled with another PCE2LCE map (warm handoff, #134): bond the
            // bring-up record (#500) before they run. If it does not read back, stop here,
            // before the engine reset releases the CEs; teardown restores the saved
            // NV_PMC_ENABLE, which has every CE bit clear, so they stay held.
            // With nvlink=0 it still repairs a half-written map left by an earlier failed step.
            match nv_rs_core::gpu::nvlink_gv100::prebond_gv100_ce_pce2lce(guard, unsafe {
                nv_rs_nvlink_enabled()
            }) {
                Ok(false) => {}
                Ok(true) => unsafe { nv_rs_bringup_note(self.pci_token, NOTE_CE_PREBOND, 1) },
                Err(status) => {
                    unsafe { nv_rs_bringup_note(self.pci_token, NOTE_CE_PREBOND, 2) };
                    return Err(status);
                }
            }
        }
        if self.level >= 3 {
            let mut state = mc_reset::State {
                gpu_96c: 0,
                gpu_de8: 0,
                mc_1c0: 0,
                kernel_bif_2358: 0,
                intr_16d0: 0,
            };
            let reset = mc_reset::reset_engines(
                &mut McReset(guard),
                mc_reset::Inputs {
                    gpu_1f70_190a: self.gpu_1f70_190a,
                    gpu_52fc,
                    gpu_6d29,
                    gpu_2328_7f9: None,
                    gpu_69e4,
                    gpu_dec,
                },
                &mut state,
                mc_reset::EngineList::all(),
                0,
            );
            Self::note_status(self.pci_token, NOTE_MC_RESET, reset);
            unsafe { nv_rs_bringup_note(self.pci_token, NOTE_MC_RESET_ENABLE, state.gpu_de8) };
            self.mc_reset_status = Some(reset);
        }
        Ok(ExecutedStatus::completed(NvStatus::OK))
    }

    #[inline(never)]
    fn run_init(&mut self) -> Result<ExecutedStatus, NvStatus> {
        let guard = self.guard.as_mut().ok_or(NvStatus::INVALID_LOCK_STATE)?;
        let outcome = match self.mc_reset_status {
            None | Some(Ok(NvStatus::OK)) => mc_load::load(
                &mut McRegisters(guard),
                mc_load::Inputs {
                    gpu_1f70_190a: self.gpu_1f70_190a,
                    gpu_52fc: self.gpu_52fc,
                    gpu_6d29: self.gpu_6d29,
                },
            ),
            Some(Ok(status)) | Some(Err(status)) => Err(status),
        };
        Self::note_status(self.pci_token, NOTE_MC_LOAD, outcome);
        self.mc_load_status = Some(outcome);
        if self.level >= 2 && outcome == Ok(NvStatus::OK) {
            let timer = timer_init_locked(self.lease, guard);
            Self::note_status(
                self.pci_token,
                NOTE_TIMER_INIT,
                timer.map_err(|_| NvStatus::NOT_SUPPORTED),
            );
            self.timer_status = Some(timer);
        }
        Ok(ExecutedStatus::completed(NvStatus::OK))
    }

    /// Runs one opt-in clock-gating provider (#1803): reserves the save
    /// record on the kernel heap before any register write (the `gm107_cg`
    /// wrapper's allocation order, #2999), loads the tables through the
    /// provider, retains the baselines for the teardown restore, notes the
    /// skipped writes and publishes the stage status. When the heap cannot
    /// provide the record the provider loads nothing — no register is
    /// written without a baseline — and the open continues: the provider is
    /// diagnostic, never fatal.
    #[cfg(not(nv_rs_edu_guest))]
    fn run_gv100_cg_provider(
        guard: &mut LockedGpuRegisters,
        pci: *mut core::ffi::c_void,
        mode: crate::gv100_objbus_load::Gv100CgMode,
        retained: &mut Option<crate::gv100_objbus_load::SavedRegs>,
    ) {
        let status = match crate::gv100_objbus_load::SavedRegs::new() {
            Some(mut saved) => {
                let status = match mode {
                    crate::gv100_objbus_load::Gv100CgMode::Objbif => {
                        crate::gv100_objbus_load::load_objbif(guard, &mut saved)
                    }
                    crate::gv100_objbus_load::Gv100CgMode::Objbus => {
                        crate::gv100_objbus_load::load_objbus(guard, pci, &mut saved)
                    }
                    crate::gv100_objbus_load::Gv100CgMode::Off => Err(NvStatus::NOT_SUPPORTED),
                };
                let skipped = saved.skipped();
                if !saved.is_empty() {
                    *retained = Some(saved);
                }
                if skipped > 0 {
                    // SAFETY: `pci` is the live PCI adapter token for this open.
                    unsafe {
                        nv_rs_bringup_note(
                            pci,
                            crate::gv100_objbus_load::NOTE_DIAGNOSTIC,
                            skipped,
                        )
                    };
                }
                status
            }
            None => Err(NvStatus::INSUFFICIENT_RESOURCES),
        };
        Self::note_status(pci, crate::gv100_objbus_load::NOTE_STAGE, status);
    }

    #[inline(never)]
    fn run_load(&mut self) -> Result<ExecutedStatus, NvStatus> {
        let guard = self.guard.as_mut().ok_or(NvStatus::INVALID_LOCK_STATE)?;
        let pci = self.pci_token;
        let outcome = self.mc_load_status.unwrap_or(Err(NvStatus::NOT_SUPPORTED));
        // #1803: the stock StateLoad also loads the clock-gating tables: the
        // OBJBIF BLCG tables (_nv030976rm regions 0x0 and 0x8b000 —
        // registers 0x884e8 and 0x8e000) in the OBJBIF function, which the
        // traced first open runs before the OBJBUS+188 half, and the OBJBUS
        // bus-unit tables (BLCG _nv030976rm and SLCG _nv030977rm, region
        // 0x1000) in the OBJBUS+188 half. Opt in with gv100_cg=2 (OBJBIF) or
        // gv100_cg=1 (OBJBUS), in the same form as gm107_cg (#2999).
        #[cfg(not(nv_rs_edu_guest))]
        if self.level >= 3 && outcome == Ok(NvStatus::OK) {
            match crate::gv100_objbus_load::Gv100CgMode::from_param(self.gv100_cg) {
                // The SLCG register 0x884ec is not loaded: on a GV100 the
                // stock OBJBIF child callback for it (_nv019295rm, selected
                // by _nv005862rm) only returns and writes nothing; the trace
                // shows 0x884ec read-only in the following segment.
                Some(mode @ crate::gv100_objbus_load::Gv100CgMode::Objbif) => {
                    Self::run_gv100_cg_provider(
                        guard,
                        pci,
                        mode,
                        &mut self.gv100_objbif_saved,
                    );
                }
                // The 220 half already ran in the engine reset (McReset
                // bus_slot_220).
                Some(mode @ crate::gv100_objbus_load::Gv100CgMode::Objbus) => {
                    Self::run_gv100_cg_provider(
                        guard,
                        pci,
                        mode,
                        &mut self.gv100_objbus_saved,
                    );
                }
                Some(crate::gv100_objbus_load::Gv100CgMode::Off) | None => {}
            }
        }
        // Levels 7 to 9 keep BAR2 bound until their own end, so levels 5 and
        // up run inside the BAR2 step (`upper_levels`); otherwise they follow it.
        let mut upper = Upper {
            firmware: self.firmware.as_ref(),
            level: self.level,
            ran: false,
            nvdec: None,
            fifo: None,
            graphics: None,
            acr: None,
            pmu: None,
            runtime_retirement: None,
        };
        let mut bar1: Option<Result<(), i32>> = None;
        let bar2 = if self.level >= 4 && outcome == Ok(NvStatus::OK) {
            Some(bar2_bringup(
                self.lease,
                guard,
                self.verified_display,
                if self.level >= 7 {
                    Some(&mut upper)
                } else {
                    None
                },
                if self.bar1_option {
                    Some(&mut bar1)
                } else {
                    None
                },
            ))
        } else {
            if self.bar1_option {
                // The option needs the bound BAR2 space of level 4.
                bar1_bringup::not_run(pci);
                bar1 = Some(Err(-95));
            }
            None
        };
        let ran = upper.ran;
        let (upper_nvdec, upper_fifo, graphics, acr, pmu) = (
            upper.nvdec,
            upper.fifo,
            upper.graphics,
            upper.acr,
            upper.pmu,
        );
        let nvdec = match &self.firmware {
            _ if ran => upper_nvdec,
            Some(firmware) if self.level >= 5 && outcome == Ok(NvStatus::OK) => {
                Some(nvdec_bringup::run(self.lease, guard, firmware).map(|_| ()))
            }
            _ => None,
        };
        // After level 5 completed, on the heap model level 4 computed.
        let fifo = match (&bar2, &nvdec) {
            _ if ran => upper_fifo,
            (Some(Ok(heap)), Some(Ok(()))) if self.level >= 6 => {
                Some(fifo_bringup::run(self.lease, guard, *heap, None).map(|_| ()))
            }
            _ => {
                if self.level >= 6 {
                    unsafe {
                        nv_rs_bringup_note(
                            pci,
                            fifo_bringup::NOTE_STAGE,
                            fifo_bringup::STAGE_NOT_RUN,
                        )
                    };
                }
                None
            }
        };
        if self.level >= 8 && !ran {
            acr_bringup::not_run(pci);
            if self.level >= 9 {
                pmu_bringup::not_run(pci);
            }
        } else if self.level == 7 && !ran {
            gr_bringup::not_run(pci);
        }
        self.upper_ran = ran;
        self.bar2_result = bar2;
        self.nvdec_result = nvdec;
        self.fifo_result = fifo;
        self.graphics_result = graphics;
        self.acr_result = acr;
        self.pmu_result = pmu;
        self.runtime_retirement = upper.runtime_retirement;
        self.bar1_result = bar1;
        Ok(ExecutedStatus::completed(NvStatus::OK))
    }

    /// #1803: restores the table baselines the opt-in `gv100_cg` provider
    /// (OBJBUS or OBJBIF) saved during StateLoad, in reverse order, verified.
    /// The result is noted under `NOTE_RESTORE` and the restore never fails
    /// the open: the provider is opt-in and diagnostic, so a baseline that
    /// cannot be restored — a write that errors or a read-back that does not
    /// match — is carried by the note (the verified count, with bit 31 set)
    /// instead of turning the teardown into an error a load failure would be.
    /// It also never skips the PMC and bus-mask restores below (review
    /// finding F6: one failed restore must not skip the others).
    #[cfg(not(nv_rs_edu_guest))]
    fn restore_gv100_cg(&self, saved: &crate::gv100_objbus_load::SavedRegs) {
        // SAFETY: `self.lease` is the live GPU lease held for this open, so
        // taking its register I/O lock is sound; the retry on the next line
        // uses the same lease after the first attempt returned an error.
        let mut guard = match unsafe { self.lease.lock_register_io() }
            // SAFETY: same live lease as above; this is the retry branch.
            .or_else(|_| unsafe { self.lease.lock_register_io() })
        {
            Ok(guard) => guard,
            Err(_) => {
                // SAFETY: `self.pci_token` is the live PCI adapter token for
                // this open (or null, which `nv_rs_bringup_note` handles).
                unsafe {
                    nv_rs_bringup_note(
                        self.pci_token,
                        crate::gv100_objbus_load::NOTE_RESTORE,
                        0x8000_0000,
                    )
                };
                return;
            }
        };
        let (restored, failed) =
            crate::gv100_objbus_load::restore_saved_baselines(&mut guard, saved);
        let value = restored | (u32::from(failed) << 31);
        // SAFETY: `self.pci_token` is the live PCI adapter token for this
        // open (or null, which `nv_rs_bringup_note` handles).
        unsafe {
            nv_rs_bringup_note(self.pci_token, crate::gv100_objbus_load::NOTE_RESTORE, value)
        };
    }

    #[inline(never)]
    fn teardown(&mut self) -> Result<(), i32> {
        // #1803: restore the clock-gating table baselines first — they were
        // written last, so reverse order restores them first. The OBJBUS
        // tables follow the OBJBIF ones (the traced first open writes the
        // OBJBIF function first), so the OBJBUS baselines are restored before
        // the OBJBIF ones. The two modes are exclusive today, so at most one
        // record is present. The restore is noted under `NOTE_RESTORE` and
        // never fails the open: the provider is opt-in and diagnostic, so a
        // baseline that cannot be restored is carried by the note, not by the
        // open's result.
        #[cfg(not(nv_rs_edu_guest))]
        {
            if let Some(saved) = self.gv100_objbus_saved.take() {
                self.restore_gv100_cg(&saved);
            }
            if let Some(saved) = self.gv100_objbif_saved.take() {
                self.restore_gv100_cg(&saved);
            }
        }
        let Some((saved, saved_bus_mask)) = self.saved_regs.take() else {
            return Ok(());
        };
        // (Review finding F6.) The inventory is logged with the level's state,
        // as before, but its failure no longer skips the restores: both writes
        // are attempted whatever the inventory, the lock or the other write
        // returned, and the first error is reported afterwards.
        let inventory_result = if self.inventory {
            log_inventory(self.lease)
        } else {
            Ok(())
        };
        let mut regions_clear = true;
        let restored = match unsafe { self.lease.lock_register_io() }
            .or_else(|_| unsafe { self.lease.lock_register_io() })
        {
            Ok(mut guard) => {
                // A failed CE map step leaves CE0..CE8 held on a map that may be half written
                // (#500). Do not release them here unless the map reads back as the default or
                // a stock record. Another chip, and a GV100 with no CE held, write `saved` as
                // before.
                let saved = if self.level >= 3 {
                    nv_rs_core::gpu::nvlink_gv100::gv100_ce_teardown_pmc_enable(&mut guard, saved)
                } else {
                    saved
                };
                let pmc = guard.write(mc_load::PMC_ENABLE, saved);
                unsafe { nv_rs_os_busy_us(2) };
                let bus = if self.mc_reset_status.is_some() {
                    guard.write(bus_stage::BUS_INTR_EN_0, saved_bus_mask)
                } else {
                    Ok(())
                };
                let restored = nv_rs_core::gpu::level_guard::first_error([pmc, bus]);
                // Levels 8 and 9: the protected regions once more, as the last
                // register access of the run.
                if self.level >= 8 && self.upper_ran {
                    regions_clear = acr_bringup::regions_clear_at_end(&mut guard);
                }
                restored
            }
            Err(error) => Err(error),
        };
        if restored.is_err() && !self.pci_token.is_null() {
            unsafe { nv_rs_bringup_note(self.pci_token, NOTE_RESTORE_FAILED, saved) };
        }
        inventory_result?;
        restored?;
        if !regions_clear {
            return Err(-5);
        }
        Ok(())
    }

    #[inline(never)]
    fn finish_result(
        &mut self,
        pre_init_outcome: Result<NvStatus, NvStatus>,
        init_outcome: Option<Result<NvStatus, NvStatus>>,
        load_outcome: Option<Result<NvStatus, NvStatus>>,
    ) -> Result<(), i32> {
        finish_stage_teardown(self.runtime_retirement, || self.teardown())?;
        if let Some(errno) = self.stage_errno {
            return Err(errno);
        }
        if let Some(outcome) = self.mc_load_status {
            match outcome {
                Ok(NvStatus::OK) => {}
                Ok(status) | Err(status) => return Err(status_errno(status)),
            }
        }
        match self.timer_status {
            None | Some(Ok(NvStatus::OK)) => {}
            Some(Ok(status)) => return Err(status_errno(status)),
            Some(Err(error)) => return Err(error),
        }
        self.bar2_result
            .map_or(Ok(()), |result| result.map(|_| ()))?;
        self.nvdec_result.unwrap_or(Ok(()))?;
        self.fifo_result.unwrap_or(Ok(()))?;
        self.graphics_result.unwrap_or(Ok(()))?;
        self.acr_result.unwrap_or(Ok(()))?;
        self.pmu_result.unwrap_or(Ok(()))?;
        self.bar1_result.unwrap_or(Ok(()))?;
        let pre_status = pre_init_outcome.map_err(status_errno)?;
        if pre_status != NvStatus::OK {
            return Err(status_errno(pre_status));
        }
        if let Some(outcome) = init_outcome {
            let status = outcome.map_err(status_errno)?;
            if status != NvStatus::OK {
                return Err(status_errno(status));
            }
        }
        if let Some(outcome) = load_outcome {
            let status = outcome.map_err(status_errno)?;
            if status != NvStatus::OK {
                return Err(status_errno(status));
            }
        }
        if self.runtime {
            Ok(())
        } else {
            Err(-95)
        }
    }
}

impl stage::Services for StageOwner<'_> {
    fn acquire_gpu_locks(&mut self) -> Result<ExecutedStatus, NvStatus> {
        if self.guard.is_some() {
            return Err(NvStatus::INVALID_LOCK_STATE);
        }
        // First open runs on one sleepable task, which also drops the guard.
        let guard = unsafe { self.lease.lock_register_io() };
        self.guard = Some(guard.map_err(|_| NvStatus(0x40))?);
        Ok(ExecutedStatus::completed(NvStatus::OK))
    }
    fn release_gpu_locks(&mut self) {
        self.guard = None;
    }
    fn sanity(&mut self) -> Result<Sanity, NvStatus> {
        let guard = self.guard.as_mut().ok_or(NvStatus::INVALID_LOCK_STATE)?;
        unsafe {
            device_software::with(self.lease, guard, |view| {
                view.parent.with_image(|image| Sanity {
                    gpu_908: u32::from_le_bytes([
                        image[0x908],
                        image[0x909],
                        image[0x90a],
                        image[0x90b],
                    ]),
                    connected_915: image[0x915] != 0,
                    gpu_917: image[0x917] != 0,
                    gpu_918: u16::from_le_bytes([image[0x918], image[0x919]]),
                    gpu_91d: image[0x91d] != 0,
                })
            })
        }
        .map_err(|_| NvStatus(0x40))?
        .map_err(|_| NvStatus(0x40))
    }
    fn state_pre_init(&mut self) -> Result<ExecutedStatus, NvStatus> {
        if self.level == 0 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        self.run_pre_init()
    }
    fn state_init(&mut self) -> Result<ExecutedStatus, NvStatus> {
        if self.level == 0 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        self.run_init()
    }
    fn state_load(&mut self, _flags: u32) -> Result<ExecutedStatus, NvStatus> {
        if self.level == 0 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        self.run_load()
    }
    fn record_init_status(&mut self, status: NvStatus) -> Result<(), NvStatus> {
        if self.level == 0 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        let mut table = [self.probed_gpu];
        let _ = stage::set_init_status(&mut table, self.probed_gpu.gpu_id, status);
        self.probed_gpu = table[0];
        Ok(())
    }
    fn gpu_e01(&mut self) -> Result<bool, NvStatus> {
        if self.level == 0 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        Ok(self.gpu_e01)
    }
    fn nv038618(&mut self) -> Result<bool, NvStatus> {
        if self.level == 0 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        Ok(false)
    }
    fn nv033863(&mut self) -> Result<Option<Nv033863Record>, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn nv026825(&mut self, _: Nv033863Record) -> Result<ExecutedStatus, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn gpu_4de7_and_52f9(&mut self) -> Result<bool, NvStatus> {
        if self.level == 0 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        Ok(self.gpu_4de7_and_52f9)
    }
    fn instance_3b124(&mut self) -> Result<Option<bool>, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn nv060518(&mut self) -> Result<ExecutedStatus, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn link_encryption(&mut self) -> Result<bool, NvStatus> {
        if self.level == 0 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        Ok(false)
    }
    fn attach_mask(&mut self) -> Result<u32, NvStatus> {
        if self.level == 0 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        Ok(1)
    }
    fn system_encryption(&mut self) -> Result<bool, NvStatus> {
        if self.level == 0 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        Ok(self.system_encryption)
    }
    fn set_system_encryption(&mut self, enabled: bool) -> Result<(), NvStatus> {
        if self.level == 0 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        self.system_encryption = enabled;
        Ok(())
    }
    fn diagnostic(&mut self, _: stage::Diagnostic) {}
}

#[inline(never)]
fn resolve_bdf_pcie_gen_with<T>(
    pci: *mut core::ffi::c_void,
    on_bdf_error_with_map: T,
    f: impl FnOnce(u32, &[u8], u16, u8, u8, u8) -> T,
) -> T {
    // SAFETY: `nv_rs_force_pcie_gen` atomically reads the module-level `force_pcie_gen` parameter.
    let global = unsafe { nv_rs_force_pcie_gen() };
    let mut buf = [core::mem::MaybeUninit::<u8>::uninit(); 256];
    // SAFETY: `buf` provides 256 writable bytes and `nv_rs_force_pcie_gen_map_copy` returns
    // the initialized byte count bounded by `cap` (`256`).
    let n = unsafe { nv_rs_force_pcie_gen_map_copy(buf.as_mut_ptr().cast::<u8>(), 256) }.min(256);
    // SAFETY: `nv_rs_force_pcie_gen_map_copy` initialized the first `n` bytes of `buf`.
    let slice = unsafe { core::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), n) };
    let (mut domain, mut bus, mut dev, mut func) = (0u16, 0u8, 0u8, 0u8);
    // SAFETY: `pci` is the active device handle from `GpuLease`; the out-pointers are valid stack locals.
    if unsafe { nv_rs_pci_bdf(pci, &mut domain, &mut bus, &mut dev, &mut func) } {
        return f(global, slice, domain, bus, dev, func);
    }
    if !slice.trim_ascii().is_empty() {
        return on_bdf_error_with_map;
    }
    f(global, &[], 0, 0, 0, 0)
}

#[inline(never)]
pub(crate) fn effective_pcie_gen_action(
    pci: *mut core::ffi::c_void,
) -> nv_rs_core::gpu::pcie_bif::LegacyPcieGenAction {
    resolve_bdf_pcie_gen_with(
        pci,
        nv_rs_core::gpu::pcie_bif::LegacyPcieGenAction::Untouched,
        nv_rs_core::gpu::pcie_bif::resolve_pcie_gen_action_for_bdf,
    )
}

/// Returns `true` only when the unmatched global `force_pcie_gen=0` default is active for `pci`.
/// Explicit global/per-BDF `Untouched` opt-outs (`1` / `=0` / `=1`), explicit generation overrides,
/// and non-empty-map BDF lookup failures all block `idle_pcie_gen` retraining.
#[inline]
pub(crate) fn allows_idle_pcie_gen_downshift(pci: *mut core::ffi::c_void) -> bool {
    matches!(
        effective_pcie_gen_action(pci),
        nv_rs_core::gpu::pcie_bif::LegacyPcieGenAction::AutoLegacyBif
    )
}

#[inline(never)]
pub(crate) fn effective_force_pcie_gen(pci: *mut core::ffi::c_void) -> u32 {
    resolve_bdf_pcie_gen_with(
        pci,
        0,
        nv_rs_core::gpu::pcie_bif::effective_pcie_gen_for_bdf,
    )
}

enum PcieOverrideKind {
    Generic {
        req_gen: u32,
        device_max: nv_rs_core::gpu::pcie_bif::PcieSpeed,
    },
    LegacyBif {
        bif_chip: nv_rs_core::gpu::pcie_bif::LegacyBifChip,
        req_gen: Option<u32>,
    },
}

/// Applies an automatic or opt-in generic / legacy XP BIF PCIe link-speed transition (#168)
/// through a single upstream-port query, callback, and pending-port publication path.
#[inline(never)]
fn apply_pcie_gen_with_upstream<R: nv_rs_core::gpu::registers::RegisterIo>(
    pci: *mut core::ffi::c_void,
    kind: PcieOverrideKind,
    pending_restore: &mut nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore,
    io: &mut R,
    delay_us: impl FnMut(u32),
) -> Result<
    Option<(
        nv_rs_core::gpu::pcie_bif::PcieSpeed,
        nv_rs_core::gpu::pcie_bif::PcieSpeed,
        nv_rs_core::gpu::pcie_bif::PcieSpeed,
    )>,
    nv_rs_core::gpu::pcie_bif::LegacyBifError,
> {
    // SAFETY: `pci` is the active device handle (or null in unit tests, which the C helpers
    // handle by returning 0) passed by the synchronous adapter start path.
    let upstream_raw = unsafe { nv_rs_pci_upstream_max_gen(pci) };
    // SAFETY: `pci` remains valid for the duration of this synchronous PCIe override call.
    let upstream_port = unsafe { crate::gpu::read_upstream_port_id(pci) };
    // SAFETY: `pci` remains valid for the duration of this synchronous PCIe override call.
    let get_target = || unsafe { nv_rs_pci_upstream_get_target_gen(pci) };
    let set_target = |target_gen| {
        if upstream_port.is_none() {
            return -19;
        }
        // SAFETY: `pci` remains valid for the duration of this synchronous PCIe override call.
        unsafe { nv_rs_pci_upstream_set_target_gen(pci, target_gen) }
    };
    let res = match kind {
        PcieOverrideKind::Generic {
            req_gen,
            device_max,
        } => nv_rs_core::gpu::pcie_bif::apply_pcie_gen_override_with_upstream_and_pending(
            req_gen,
            device_max,
            upstream_raw,
            upstream_port,
            get_target,
            set_target,
            Some(pending_restore),
            io,
            delay_us,
        ),
        PcieOverrideKind::LegacyBif {
            bif_chip,
            req_gen: Some(req_gen),
        } => nv_rs_core::gpu::pcie_bif::apply_legacy_bif_pcie_gen_override_with_upstream_and_pending_pex(
            bif_chip,
            req_gen,
            upstream_raw,
            upstream_port,
            get_target,
            set_target,
            Some(pending_restore),
            bif_chip.is_pascal(),
            io,
            delay_us,
        ),
        PcieOverrideKind::LegacyBif {
            bif_chip,
            req_gen: None,
        } => nv_rs_core::gpu::pcie_bif::apply_legacy_bif_link_speed_with_upstream_and_pending_pex(
            bif_chip,
            upstream_raw,
            upstream_port,
            get_target,
            set_target,
            Some(pending_restore),
            bif_chip.is_pascal(),
            io,
            delay_us,
        ),
    };
    if pending_restore.upstream_tls.is_some() && pending_restore.upstream_port.is_none() {
        pending_restore.upstream_port = upstream_port;
    }
    res
}

fn publish_or_release_legacy_pcie_slot(
    lease: &GpuLease,
    pending_restore: &nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore,
) {
    if !pending_restore.is_empty() {
        lease.record_pending_legacy_pcie_restore(pending_restore);
    } else {
        lease.release_unused_legacy_pcie_slot();
    }
}

/// Applies the opt-in `force_pcie_gen` / `force_pcie_gen_map` override (#168), clamping to both
/// the GPU's `device_max` and the upstream root port / bridge `PCI_EXP_LNKCAP` max speed.
/// Returns `Ok(Some((before, target, after)))` if a link speed transition was attempted and
/// succeeded, `Ok(None)` if no override applied, or `Err(LegacyBifError)` preserving primary
/// and rollback/cleanup statuses.
#[inline(never)]
fn apply_opt_in_pcie_gen_override_with_req_gen<R: nv_rs_core::gpu::registers::RegisterIo>(
    pci: *mut core::ffi::c_void,
    req_gen: u32,
    pending_restore: &mut nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore,
    io: &mut R,
    device_max: nv_rs_core::gpu::pcie_bif::PcieSpeed,
    delay_us: impl FnMut(u32),
) -> Result<
    Option<(
        nv_rs_core::gpu::pcie_bif::PcieSpeed,
        nv_rs_core::gpu::pcie_bif::PcieSpeed,
        nv_rs_core::gpu::pcie_bif::PcieSpeed,
    )>,
    nv_rs_core::gpu::pcie_bif::LegacyBifError,
> {
    apply_pcie_gen_with_upstream(
        pci,
        PcieOverrideKind::Generic {
            req_gen,
            device_max,
        },
        pending_restore,
        io,
        delay_us,
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MemoryRestoreGate {
    AllowSameBindingOrVerified,
    RequireVerifiedEndpoint,
    SkipUnverifiedEndpoint,
}

#[derive(Debug, PartialEq, Eq)]
struct LegacyPcieStageError {
    errno: i32,
    memory_restore_gate: MemoryRestoreGate,
}

/// Attempts to recover any pending legacy PCIe control baselines stored on `lease` before
/// returning early or entering later init stages. Emits `NOTE_LEGACY_PCIE_GEN` on failure.
#[inline(never)]
pub(crate) fn try_restore_pending_legacy_pcie<R: nv_rs_core::gpu::registers::RegisterIo>(
    lease: &GpuLease,
    pci: *mut core::ffi::c_void,
    io: &mut R,
    delay_us: impl FnMut(u32),
) -> Result<nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore, i32> {
    let mut pending = nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore::default();
    let mut memory_restore_gate = MemoryRestoreGate::AllowSameBindingOrVerified;
    try_restore_pending_legacy_pcie_into(
        lease,
        pci,
        io,
        delay_us,
        &mut pending,
        &mut memory_restore_gate,
    )?;
    Ok(pending)
}

#[inline(never)]
fn try_restore_pending_legacy_pcie_into<R: nv_rs_core::gpu::registers::RegisterIo>(
    lease: &GpuLease,
    pci: *mut core::ffi::c_void,
    io: &mut R,
    delay_us: impl FnMut(u32),
    out: &mut nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore,
    memory_restore_gate: &mut MemoryRestoreGate,
) -> Result<(), i32> {
    *memory_restore_gate = MemoryRestoreGate::AllowSameBindingOrVerified;
    let mut pending = match lease.pending_legacy_pcie_restore() {
        Ok(pending) => pending,
        Err(err) => {
            *memory_restore_gate = match err {
                crate::gpu::PendingLegacyPcieLoadError::UnverifiedBridge(_) => {
                    MemoryRestoreGate::RequireVerifiedEndpoint
                }
                crate::gpu::PendingLegacyPcieLoadError::UnverifiedEndpoint(_) => {
                    MemoryRestoreGate::SkipUnverifiedEndpoint
                }
            };
            // SAFETY: `pci` is valid and `nv_rs_bringup_note` copies immediate status words.
            unsafe {
                nv_rs_bringup_note(pci, NOTE_LEGACY_PCIE_GEN, 0x8100_0000);
            }
            return Err(err.errno());
        }
    };
    if !pending.is_empty() {
        let expected_port = pending.upstream_port;
        // SAFETY: `pci` remains valid for the duration of this synchronous PCIe restore call.
        let current_port = unsafe { crate::gpu::read_upstream_port_id(pci) };
        let restore_res = pending.try_restore_with_upstream(
            io,
            current_port,
            // SAFETY: `pci` remains valid for the duration of this synchronous PCIe restore call.
            |target_gen| unsafe {
                crate::gpu::restore_upstream_target_gen(pci, expected_port, target_gen)
            },
            delay_us,
        );
        lease.set_pending_legacy_pcie_restore(&pending);
        if let Err(err) = restore_res {
            // SAFETY: `pci` is valid and `nv_rs_bringup_note` copies immediate status words.
            unsafe {
                nv_rs_bringup_note(
                    pci,
                    NOTE_LEGACY_PCIE_GEN,
                    0x8100_0000 | (err.0 & 0x00ff_ffff),
                );
            }
            return Err(-5);
        }
    }
    crate::gpu::copy_pending_legacy_pcie(out, &pending);
    Ok(())
}

/// Runs the generic opt-in PCIe link-speed stage with full `GpuLease` pending-restore
/// recovery, pre-mutation slot reservation, and cross-open/cross-rebind persistence.
/// Always attempts pending recovery BEFORE checking `force_pcie_gen`, so disabling the
/// override on a subsequent open still enforces restoration before proceeding.
#[inline(never)]
pub(crate) fn run_generic_pcie_gen_stage<R: nv_rs_core::gpu::registers::RegisterIo>(
    lease: &GpuLease,
    pci: *mut core::ffi::c_void,
    io: &mut R,
    device_max: nv_rs_core::gpu::pcie_bif::PcieSpeed,
    mut delay_us: impl FnMut(u32),
) -> Result<
    Option<(
        nv_rs_core::gpu::pcie_bif::PcieSpeed,
        nv_rs_core::gpu::pcie_bif::PcieSpeed,
        nv_rs_core::gpu::pcie_bif::PcieSpeed,
    )>,
    i32,
> {
    let mut pending_pcie_restore =
        try_restore_pending_legacy_pcie(lease, pci, io, &mut delay_us)?;
    let req_gen = effective_force_pcie_gen(pci);
    if req_gen < 2 || !lease.reserve_legacy_pcie_slot()? {
        return Ok(None);
    }
    let outcome = apply_opt_in_pcie_gen_override_with_req_gen(
        pci,
        req_gen,
        &mut pending_pcie_restore,
        io,
        device_max,
        delay_us,
    );
    publish_or_release_legacy_pcie_slot(lease, &pending_pcie_restore);
    let summary = outcome.as_ref().ok().copied().flatten();
    record_legacy_pcie_gen_outcome(pci, outcome)?;
    Ok(summary)
}

#[inline(never)]
pub(crate) fn record_legacy_pcie_gen_outcome(
    pci: *mut core::ffi::c_void,
    outcome: Result<
        Option<(
            nv_rs_core::gpu::pcie_bif::PcieSpeed,
            nv_rs_core::gpu::pcie_bif::PcieSpeed,
            nv_rs_core::gpu::pcie_bif::PcieSpeed,
        )>,
        nv_rs_core::gpu::pcie_bif::LegacyBifError,
    >,
) -> Result<(), i32> {
    match outcome {
        Ok(Some((before, target, after))) => {
            let note = ((before as u32) << 16) | ((target as u32) << 8) | (after as u32);
            // SAFETY: `pci` is valid and `nv_rs_bringup_note` copies only immediate note words.
            unsafe {
                nv_rs_bringup_note(pci, NOTE_LEGACY_PCIE_GEN, note);
                if after < target {
                    nv_rs_bringup_note(
                        pci,
                        NOTE_LEGACY_PCIE_SHORTFALL,
                        pcie_shortfall_note_value(target, after),
                    );
                }
            }
            Ok(())
        }
        Ok(None) => Ok(()),
        Err(err) => {
            // SAFETY: `pci` is valid and `nv_rs_bringup_note` records immediate status diagnostics.
            unsafe {
                nv_rs_bringup_note(
                    pci,
                    NOTE_LEGACY_PCIE_GEN,
                    0x8000_0000 | (err.status.0 & 0x7fff_ffff),
                );
                if let Some(cleanup_status) = err.cleanup_status {
                    nv_rs_bringup_note(
                        pci,
                        NOTE_LEGACY_PCIE_GEN,
                        0x8100_0000 | (cleanup_status.0 & 0x00ff_ffff),
                    );
                    return Err(-5);
                }
            }
            Ok(())
        }
    }
}

#[inline(never)]
fn run_legacy_pcie_gen_stage(
    lease: &GpuLease,
    pci: *mut core::ffi::c_void,
    chip_id: nv_rs_core::gpu::legacy_hal::chip::ChipId,
    guard: &mut LockedGpuRegisters,
) -> Result<(), LegacyPcieStageError> {
    // Recover any unrecovered temporary PCIe control baselines from an earlier failed open
    // before running automatic training, an override, or continuing into later init stages
    // (even if the link already reached target or opt-out `force_pcie_gen=1` / per-BDF `=0`/`=1`).
    let mut pending_pcie_restore = nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore::default();
    let mut memory_restore_gate = MemoryRestoreGate::AllowSameBindingOrVerified;
    if let Err(errno) = try_restore_pending_legacy_pcie_into(
        lease,
        pci,
        guard,
        // SAFETY: `nv_rs_os_busy_us` is a scalar delay helper with no aliasing invariants.
        |us| unsafe { nv_rs_os_busy_us(us) },
        &mut pending_pcie_restore,
        &mut memory_restore_gate,
    ) {
        return Err(LegacyPcieStageError {
            errno,
            memory_restore_gate,
        });
    }
    // Stock 580.178.04 automatic Maxwell/Pascal XP BIF link training (`force_pcie_gen=0` with no
    // per-BDF opt-out) or explicit `force_pcie_gen` / `force_pcie_gen_map` override (#168).
    // Explicit global `force_pcie_gen=1` or per-BDF `=0`/`=1` leaves the link untouched.
    // Reserve a module-lifetime recovery slot BEFORE mutating hardware so removal can never drop
    // an unrecovered baseline.
    let kind = match effective_pcie_gen_action(pci) {
        nv_rs_core::gpu::pcie_bif::LegacyPcieGenAction::Untouched => return Ok(()),
        nv_rs_core::gpu::pcie_bif::LegacyPcieGenAction::AutoLegacyBif => {
            let Some(bif_chip) = nv_rs_core::gpu::pcie_bif::LegacyBifChip::from_chip_id(chip_id)
            else {
                return Ok(());
            };
            PcieOverrideKind::LegacyBif {
                bif_chip,
                req_gen: None,
            }
        }
        nv_rs_core::gpu::pcie_bif::LegacyPcieGenAction::OptInOverride(req_gen) => {
            if let Some(bif_chip) =
                nv_rs_core::gpu::pcie_bif::LegacyBifChip::from_chip_id(chip_id)
            {
                PcieOverrideKind::LegacyBif {
                    bif_chip,
                    req_gen: Some(req_gen),
                }
            } else {
                PcieOverrideKind::Generic {
                    req_gen,
                    device_max: nv_rs_core::gpu::pcie_bif::PcieSpeed::Gen3,
                }
            }
        }
    };
    if !lease.reserve_legacy_pcie_slot().map_err(|errno| LegacyPcieStageError {
        errno,
        memory_restore_gate: MemoryRestoreGate::SkipUnverifiedEndpoint,
    })? {
        return Ok(());
    }
    let outcome = apply_pcie_gen_with_upstream(
        pci,
        kind,
        &mut pending_pcie_restore,
        guard,
        // SAFETY: `nv_rs_os_busy_us` delays deterministically for PCIe link poll backoff.
        |us| unsafe { nv_rs_os_busy_us(us) },
    );
    publish_or_release_legacy_pcie_slot(lease, &pending_pcie_restore);
    record_legacy_pcie_gen_outcome(pci, outcome).map_err(|errno| LegacyPcieStageError {
        errno,
        memory_restore_gate: MemoryRestoreGate::AllowSameBindingOrVerified,
    })
}

#[inline(never)]
fn run_legacy_pcie_gen_or_restore_memory_baselines(
    lease: &GpuLease,
    pci: *mut core::ffi::c_void,
    chip_id: nv_rs_core::gpu::legacy_hal::chip::ChipId,
    guard: &mut LockedGpuRegisters,
) -> Result<(), i32> {
    if let Err(err) = run_legacy_pcie_gen_stage(lease, pci, chip_id, guard) {
        if err.memory_restore_gate != MemoryRestoreGate::SkipUnverifiedEndpoint {
            restore_retained_memory_baselines(
                lease,
                pci,
                guard,
                err.memory_restore_gate == MemoryRestoreGate::RequireVerifiedEndpoint,
            );
        }
        return Err(err.errno);
    }
    Ok(())
}

/// Reads the opt-in `gv100_cg` module parameter (#1803, same form as
/// `gm107_cg`, #2999) and rejects a value no provider serves. The first-open
/// caller runs it before the cold-IRQ admit and any PMC route write, so an
/// invalid value fails with -EINVAL before any hardware is mutated.
#[cfg(not(nv_rs_edu_guest))]
fn validated_gv100_cg() -> Result<u32, i32> {
    // SAFETY: `nv_rs_gv100_cg` takes no arguments and only returns the
    // value of the read-only `gv100_cg` module parameter.
    let value = unsafe { nv_rs_gv100_cg() };
    if crate::gv100_objbus_load::Gv100CgMode::from_param(value).is_none() {
        return Err(-22);
    }
    Ok(value)
}

#[inline(never)]
fn run_first_open_stages(
    lease: &GpuLease,
    inventory: bool,
    runtime: bool,
    level: u32,
    gv100_cg: u32,
) -> Result<(), i32> {
    #[cfg(not(nv_rs_edu_guest))]
    if level >= 1 {
        unsafe { crate::rmapi_node::check_pci_runtime_recovery(lease.pci_token()) }?;
        restore_pending_legacy_pcie_if_open_active(lease, level)?;
    }
    if inventory {
        log_inventory(lease)?;
    }
    // Opt-in PCIe link-speed override for Volta / CMP 100-210 & legacy hosts (#168).
    #[cfg(not(nv_rs_edu_guest))]
    if level >= 1 {
        let pci = lease.pci_token();
        // SAFETY: `lease` is active for this first-open sequence.
        let mut guard = unsafe { lease.lock_register_io() }?;
        let _ = run_generic_pcie_gen_stage(
            lease,
            pci,
            &mut guard,
            nv_rs_core::gpu::pcie_bif::PcieSpeed::Gen3,
            // SAFETY: `nv_rs_os_busy_us` delays deterministically for PCIe link poll backoff.
            |us| unsafe { nv_rs_os_busy_us(us) },
        )?;
    }
    // Level 4+ needs the firmware container (level 4 can run cold-POST Devinit
    // on an un-posted GV100 before BAR2 placement; level 5+ loads ACR/PMU).
    // Request it while the register lock is not held (`request_firmware` may sleep).
    let firmware = if level >= 4 {
        let pci = unsafe { lease.lock_register_io() }?.pci_token();
        Some(unsafe { LoadedPack::request_gv100(pci) })
    } else {
        None
    };
    let bar1_option = unsafe { nv_rs_bringup_bar1() };
    let mut stages = StageOwner::new(
        lease,
        firmware,
        level,
        runtime,
        inventory,
        bar1_option,
        gv100_cg,
    );
    let pre_init_outcome = stage::pre_init(&mut stages);
    #[cfg(not(test))]
    let mut init_outcome = None;
    #[cfg(test)]
    let init_outcome = None;
    #[cfg(not(test))]
    let mut load_outcome = None;
    #[cfg(test)]
    let load_outcome = None;
    run_init_load_after_pre_init(level, pre_init_outcome, || {
        #[cfg(test)]
        FIRST_OPEN_INIT_LOAD.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
        #[cfg(not(test))]
        {
        let init = stage::init(&mut stages);
        init_outcome = Some(init);
        if init == Ok(NvStatus::OK) {
            load_outcome = Some(stage::load(&mut stages, 0));
        }
        }
    });
    stages.finish_result(pre_init_outcome, init_outcome, load_outcome)
}

/// Note codes for Maxwell (`GM107`–`GM206`) & Pascal (`GP100`–`GP108`) pre-GSP bring-up.
const NOTE_LEGACY_CHIP: u32 = 0x4c47_0001;
const NOTE_LEGACY_STAGE: u32 = 0x4c47_0002;
const NOTE_LEGACY_ACR: u32 = 0x4c47_0003;
const NOTE_LEGACY_FECS_SZ: u32 = 0x4c47_0004;
const NOTE_LEGACY_FW: u32 = 0x4c47_0005;
const NOTE_LEGACY_ACR_MB0: u32 = 0x4c47_0006;
const NOTE_LEGACY_HBM_RESTORE_FAIL: u32 = 0x4c47_0007;
const NOTE_LEGACY_HBM_LOCK_FAIL: u32 = 0x4c47_0008;
/// GM107's FECS/GPCCS may still be running. After a failed netlist start, the reset or the cleanup
/// could not confirm a quiet GR (value: the errno of the start). After a warm stop or a failed
/// activation, the unload failed (value: its errno), or was skipped because the engines are not
/// known to have stopped (`-EBUSY`).
const NOTE_LEGACY_GR_UNLOAD_FAIL: u32 = 0x4c47_000b;
const NOTE_LEGACY_PCIE_GEN: u32 = 0x4c47_0009;
const NOTE_LEGACY_INA3221: u32 = 0x4c47_0024;
/// The start of the power counter of a GM107: 0, or the status that explains why it does not run. After the
/// end of the runtime: the status with which its registers could not be put back.
#[cfg(not(nv_rs_edu_guest))]
const NOTE_GM107_BA_POWER: u32 = 0x4c47_00bf;
#[cfg(not(nv_rs_edu_guest))]
const NOTE_LEGACY_IRQ_FAIL: u32 = 0x4c47_0025;
/// Kepler (GK10x) diagnostic VRAM size, measured by `read_kepler_fb_bytes`
/// and logged on the first-open refusal (low/high 32-bit halves; 0/0 = refused).
const NOTE_KEPLER_VRAM_LO: u32 = 0x4c47_0009;
const NOTE_KEPLER_VRAM_HI: u32 = 0x4c47_000a;
/// `0x100ce0` on a legacy board that is refused because no memory size was measured.
const NOTE_LEGACY_NO_VRAM: u32 = 0x4c47_0020;
/// PCIe override completed below the requested clamped generation
/// (value: observed generation in bits 7:0, requested target in bits 15:8).
const NOTE_LEGACY_PCIE_SHORTFALL: u32 = 0x4c47_0026;

/// Packs requested and observed generation for `NOTE_LEGACY_PCIE_SHORTFALL`.
fn pcie_shortfall_note_value(
    target: nv_rs_core::gpu::pcie_bif::PcieSpeed,
    observed: nv_rs_core::gpu::pcie_bif::PcieSpeed,
) -> u32 {
    ((target as u32) << 8) | observed as u32
}

#[cfg(not(nv_rs_edu_guest))]
const NOTE_GM107_ELCG_VALID: u32 = 0x4c47_00b4;
#[cfg(not(nv_rs_edu_guest))]
const NOTE_GM107_ELCG_ENABLED: u32 = 0x4c47_00b5;
#[cfg(not(nv_rs_edu_guest))]
const NOTE_GM107_ELCG_RESTORE: u32 = 0x4c47_00b6;
#[cfg(not(nv_rs_edu_guest))]
const NOTE_GM107_CG_APPLIED: u32 = 0x4c47_00b8;
#[cfg(not(nv_rs_edu_guest))]
const NOTE_GM107_CG_SKIPPED: u32 = 0x4c47_00b9;
#[cfg(not(nv_rs_edu_guest))]
const NOTE_GM107_CG_RESTORE: u32 = 0x4c47_00ba;
#[cfg(not(nv_rs_edu_guest))]
const NOTE_GM107_GDDR5_APPLIED: u32 = 0x4c47_00bc;
#[cfg(not(nv_rs_edu_guest))]
const NOTE_GM107_GDDR5_CONFIG0: u32 = 0x4c47_00bd;
#[cfg(not(nv_rs_edu_guest))]
const NOTE_GM107_GDDR5_RESTORE: u32 = 0x4c47_00be;
/// `gp104_mclk_p0=1`: `gp104_mclk_check::Preflight::note_word`, or `u32::MAX` when the
/// snapshot read failed.
#[cfg(not(nv_rs_edu_guest))]
const NOTE_GP104_MCLK_VERDICT: u32 = 0x4c47_0460;
/// `gp104_mclk_check::teardown_note`: `0` when the memory clock words did not change.
#[cfg(not(nv_rs_edu_guest))]
const NOTE_GP104_MCLK_TEARDOWN: u32 = 0x4c47_0461;
/// VBIOS Memory Clock Table row for 3003 MHz (`min | max << 16`), `0` for none, or
/// `0x8000_0000 | (status & 0x3fff_ffff)` when the table did not parse (bit 30 stays clear, so
/// the value never equals `NOTE_GP104_MCLK_RANGE_NO_TABLE`).
#[cfg(not(nv_rs_edu_guest))]
const NOTE_GP104_MCLK_RANGE: u32 = 0x4c47_0462;
/// `NOTE_GP104_MCLK_RANGE` value when no heap room for the table could be had. Bit 30 is set,
/// which no parse-error value has.
#[cfg(not(nv_rs_edu_guest))]
const NOTE_GP104_MCLK_RANGE_NO_TABLE: u32 = 0xc000_0000;
/// A `gp104_mclk_p0` value this build does not serve (treated as off).
#[cfg(not(nv_rs_edu_guest))]
const NOTE_GP104_MCLK_PARAM: u32 = 0x4c47_0463;
/// `+ i`: word `i` of the start snapshot (`gp104_mclk_check::Snapshot::first_difference` order).
#[cfg(not(nv_rs_edu_guest))]
const NOTE_GP104_MCLK_RAW: u32 = 0x4c47_0470;

#[cfg(not(nv_rs_edu_guest))]
struct ColdIrqPublish(*mut core::ffi::c_void);

#[cfg(not(nv_rs_edu_guest))]
impl Drop for ColdIrqPublish {
    fn drop(&mut self) {
        crate::rmapi_engine::set_cold_irq_handle(self.0, core::ptr::null_mut());
    }
}

/// Owns a cold PCI IRQ registration and its published `COLD_IRQ_HANDLE` slot.
/// Struct field drop order guarantees `_publish` clears the global slot before
/// `_irq` closes and frees the underlying C IRQ owner.
#[cfg(not(nv_rs_edu_guest))]
struct PublishedColdIrq {
    _publish: ColdIrqPublish,
    _irq: ColdRegistration,
}

#[cfg(not(nv_rs_edu_guest))]
impl PublishedColdIrq {
    fn new(pci: *mut core::ffi::c_void, irq: ColdRegistration) -> Self {
        crate::rmapi_engine::set_cold_irq_handle(pci, irq.raw_ptr());
        Self {
            _publish: ColdIrqPublish(pci),
            _irq: irq,
        }
    }
}

const LEGACY_ACR_MAX_IMAGE: usize = 24_576;

struct LegacyAcrScratch {
    ws: nv_rs_core::gpu::firmware_unpack::Workspace,
    image: [u8; LEGACY_ACR_MAX_IMAGE],
    meta: [u8; 64],
}

/// Loads and runs the REA-verified Maxwell/Pascal ACR HS Falcon binary from the packed
/// `gm20x.fw` / `gp100.fw` / `gp10x.fw` container onto `falcon_base` (`0x10a000` PMU or
/// `0x087000` SEC2), returning `MAILBOX0` after Falcon halt.
#[inline(never)]
fn run_legacy_acr_hs_falcon(
    guard: &mut LockedGpuRegisters,
    pack: &nv_rs_core::gpu::firmware_pack::Pack<'_>,
    chip_id: nv_rs_core::gpu::legacy_hal::chip::ChipId,
    falcon_base: u32,
) -> Result<u32, i32> {
    use nv_rs_core::gpu::firmware_unpack::{self, Limits};

    let Some((acr_bundle, sig_bundle)) = chip_id.acr_firmware_bundles() else {
        return Ok(0);
    };

    let img_rec = pack.tagged(acr_bundle, 0x23).ok_or(-2)?;
    let hdr_rec = pack.tagged(acr_bundle, 0x18).ok_or(-2)?;
    // SAFETY: `nv_rs_clock_store_alloc` returns a zero-initialized or null heap buffer of the requested size.
    let ptr = unsafe { nv_rs_clock_store_alloc(core::mem::size_of::<LegacyAcrScratch>()) };
    if ptr.is_null() {
        return Err(-12);
    }
    struct ScratchGuard(*mut core::ffi::c_void);
    impl Drop for ScratchGuard {
        fn drop(&mut self) {
            // SAFETY: `self.0` was allocated by `nv_rs_clock_store_alloc` above and is freed once on drop.
            let _ = unsafe { nv_rs_clock_store_free(self.0) };
        }
    }
    let _free = ScratchGuard(ptr);
    let scratch = unsafe { &mut *ptr.cast::<LegacyAcrScratch>() };

    let limits = Limits {
        max_output: LEGACY_ACR_MAX_IMAGE,
        max_blocks: 1024,
        max_symbols: 1_000_000,
    };
    let img_len = firmware_unpack::unpack(
        img_rec.header,
        img_rec.stored,
        &mut scratch.image,
        &mut scratch.ws,
        limits,
    )
    .map_err(|_| -22)?
    .bytes();
    let hdr_len = firmware_unpack::unpack(
        hdr_rec.header,
        hdr_rec.stored,
        &mut scratch.meta,
        &mut scratch.ws,
        Limits {
            max_output: 64,
            max_blocks: 64,
            max_symbols: 4096,
        },
    )
    .map_err(|_| -22)?
    .bytes();
    if hdr_len < 36 {
        return Err(-22);
    }

    let rd32 = |buf: &[u8], off: usize| -> u32 {
        u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
    };
    let os_code_off = rd32(&scratch.meta, 0) as usize;
    let os_code_sz = rd32(&scratch.meta, 4) as usize;
    let os_data_off = rd32(&scratch.meta, 8) as usize;
    let os_data_sz = rd32(&scratch.meta, 12) as usize;
    let app_code_off = rd32(&scratch.meta, 20) as usize;
    let app_code_sz = rd32(&scratch.meta, 24) as usize;

    // Patch 16-byte HS signature (prod tag 0x3d when SCP debug-mode bit is clear, else dbg 0x39).
    if let Some(loc_rec) = pack.tagged(sig_bundle, 0x3b) {
        if loc_rec.stored.len() >= 4 {
            let patch_loc = rd32(loc_rec.stored, 0) as usize;
            let scp_ctl = guard.read(falcon_base + 0x1008).unwrap_or(0);
            let is_debug = (scp_ctl & (1 << 20)) != 0;
            let sig_rec = if is_debug {
                pack.tagged(sig_bundle, 0x39)
                    .or_else(|| pack.tagged(sig_bundle, 0x3d))
            } else {
                pack.tagged(sig_bundle, 0x3d)
                    .or_else(|| pack.tagged(sig_bundle, 0x39))
            };
            if let Some(sig) = sig_rec {
                if sig.stored.len() >= 16 && patch_loc + 16 <= img_len {
                    for i in 0..16 {
                        scratch.image[patch_loc + i] = sig.stored[i];
                    }
                }
            }
        }
    }

    // Every range that is uploaded lies in the image, up to the end of its last 4-byte word.
    // Checked before the first write to the falcon.
    for (start, len) in [
        (os_code_off, os_code_sz),
        (app_code_off, app_code_sz),
        (os_data_off, os_data_sz),
    ] {
        if start + len.next_multiple_of(4) > img_len {
            return Err(-22);
        }
    }

    // `gp100_cold_post` leaves PRE_OS running on the PMU (Nouveau `gm200_devinit_preos`), and this
    // upload goes to the same falcon: stop it and clear its IMEM/DMEM first, as Nouveau does before
    // every signed firmware (`nvkm_falcon_fw_boot` -> `gm200_flcn_fw_reset`). Only here, after the
    // records have unpacked and their ranges are checked, so that a bad firmware file leaves the
    // PMU alone.
    // SAFETY: the option is a read-only module parameter; the call has no other effect.
    #[cfg(not(nv_rs_edu_guest))]
    if chip_id == nv_rs_core::gpu::legacy_hal::chip::ChipId::Gp100
        && unsafe { nv_rs_gp100_cold_post() }
    {
        crate::gp100_pmu_reset::reset_pmu(guard)?;
    }

    // Wait for Falcon IMEM/DMEM scrubbing idle (`DMACTL` bits 2:1).
    for _ in 0..10_000 {
        let dma = guard.read(falcon_base + 0x10c)?;
        if (dma & 0x6) == 0 {
            break;
        }
        unsafe { nv_rs_os_busy_us(1) };
    }

    // Helper: upload a 4-byte aligned IMEM slice (with optional SEC bit for HS app code).
    let mut load_imem =
        |dst_off: usize, src_off: usize, len: usize, sec: bool| -> Result<(), i32> {
            let sec_bit = if sec { 1u32 << 28 } else { 0 };
            guard.write(
                falcon_base + 0x180,
                (dst_off as u32 & 0xffff) | (1 << 24) | sec_bit,
            )?;
            let mut off = 0usize;
            while off < len {
                if (dst_off + off) % 256 == 0 {
                    guard.write(falcon_base + 0x188, ((dst_off + off) >> 8) as u32)?;
                }
                let w = rd32(&scratch.image, src_off + off);
                guard.write(falcon_base + 0x184, w)?;
                off += 4;
            }
            Ok(())
        };

    load_imem(os_code_off, os_code_off, os_code_sz, false)?;
    load_imem(app_code_off, app_code_off, app_code_sz, true)?;

    // Upload OS/app data into DMEM (`DMEMC` +0x1c0 auto-inc, `DMEMD` +0x1c4).
    guard.write(falcon_base + 0x1c0, 1 << 24)?;
    let mut off = 0usize;
    while off < os_data_sz {
        let w = rd32(&scratch.image, os_data_off + off);
        guard.write(falcon_base + 0x1c4, w)?;
        off += 4;
    }

    // Kick Falcon HS execution at BOOTVEC=0 and wait for CPUCTL.HALTED (bit 4).
    guard.write(falcon_base + 0x040, 0)?;
    guard.write(falcon_base + 0x104, 0)?;
    guard.write(falcon_base + 0x100, 0x2)?;
    for _ in 0..200_000 {
        let cpuctl = guard.read(falcon_base + 0x100)?;
        if (cpuctl & 0x10) != 0 {
            return guard.read(falcon_base + 0x040);
        }
        unsafe { nv_rs_os_busy_us(1) };
    }
    Err(-110)
}

/// Executes a slice of `legacy_hal::MmioOp` against a locked BAR0 register guard,
/// returning the last read value (if any). A poll that reads a lost BAR0 or never
/// matches reports `-5` (`-EIO`) / `-110` (`-ETIMEDOUT`) instead of continuing
/// silently with a stale readback.
#[inline(never)]
fn exec_legacy_mmio_ops(
    guard: &mut LockedGpuRegisters,
    ops: &[nv_rs_core::gpu::legacy_hal::MmioOp],
) -> Result<u32, i32> {
    use nv_rs_core::gpu::legacy_hal::MmioOp;
    nv_rs_core::gpu::legacy_hal::pre_gsp_boot::exec_mmio_ops(
        |op| match op {
            MmioOp::Write32 { reg, val } => guard.write(reg, val).map(|()| 0),
            MmioOp::Read32 { reg } => guard.read(reg),
            MmioOp::Poll32 { .. } => Err(-22),
        },
        ops,
        || unsafe { nv_rs_os_busy_us(1) },
    )
    .map_err(|error| match error {
        nv_rs_core::gpu::legacy_hal::pre_gsp_boot::ExecError::Register(errno) => errno,
        nv_rs_core::gpu::legacy_hal::pre_gsp_boot::ExecError::BusLost => -5,
        nv_rs_core::gpu::legacy_hal::pre_gsp_boot::ExecError::Timeout => -110,
    })
}

/// Live pre-GSP bring-up for Maxwell (`GM107`–`GM206`) and Pascal (`GP100`–`GP108`),
/// wired directly to `nv_rs_core::gpu::legacy_hal::{chip, mmu_v1, mmu_v2_pascal, pre_gsp_boot, fifo}`.
///
/// GV100 (Volta) never enters this function and remains 100% on the existing faithful
/// `run_first_open_stages` path.
#[inline(never)]
fn boot_maxwell_pascal_pre_gsp(
    lease: &GpuLease,
    profile: &'static nv_rs_core::gpu::legacy_hal::chip::ChipProfile,
    level: u32,
    runtime: bool,
) -> Result<(), i32> {
    use nv_rs_core::gpu::legacy_hal::chip::ChipId;
    if !runtime || level == 0 || profile.id != ChipId::Gp100 {
        return boot_maxwell_pascal_pre_gsp_inner(lease, profile, level, runtime, None);
    }
    // SAFETY: sleepable first-open context with no register lock held.
    let mut guard = unsafe { lease.lock_register_io()? };
    let owner_slot = crate::gpu_registry::key_for(lease)?.index() as usize;
    let (page, baseline) = prepare_gp100_runtime_flush(owner_slot, &mut guard)?;
    drop(guard);

    let result = boot_maxwell_pascal_pre_gsp_inner(lease, profile, level, runtime, baseline);
    let mut guard = match unsafe { lease.lock_register_io() } {
        Ok(guard) => guard,
        Err(error) => {
            if let Err(page) = PascalFlushOwnerStore::retain_reserved(page) {
                return Err(PascalFlushRetireFailure {
                    error: -16,
                    owner: Some(page),
                }
                .preserve());
            }
            return Err(error);
        }
    };
    let retired = retire_pascal_flush_page(page, &mut guard);
    result.and(retired)
}

#[inline(never)]
fn prepare_gp100_runtime_flush(
    owner_slot: usize,
    guard: &mut LockedGpuRegisters,
) -> Result<(PascalFlushPage, Option<nv_rs_core::gpu::hbm_clock::HbmCoeff>), i32> {
    let baseline = guard.refresh_gp100_hbm_baseline()?;
    PascalFlushOwnerStore::prepare(owner_slot, guard)?;
    let page = match PascalFlushPage::allocate(owner_slot, guard) {
        Ok(verified) => verified,
        Err(error) => {
            PascalFlushOwnerStore::cancel(owner_slot, guard.pci_token());
            return Err(error);
        }
    };
    if let Err(error) = page.program(guard) {
        return retire_pascal_flush_page(page, guard).and(Err(error));
    }
    Ok((page, baseline))
}

fn retire_pascal_flush_page(
    page: PascalFlushPage,
    guard: &mut LockedGpuRegisters,
) -> Result<(), i32> {
    match page.retire(guard) {
        Ok(()) => Ok(()),
        Err(failure) => Err(failure.preserve()),
    }
}

#[allow(dead_code)] // backing/mapping tokens document and retain the force-close ownership set
struct PascalFlushPage {
    owner_slot: usize,
    pci: *mut core::ffi::c_void,
    dma: crate::dma::LinuxDma,
    backing: nv_rs_core::dma::Backing,
    mapping: nv_rs_core::dma::DeviceMapping,
}

enum PascalFlushOwnerState {
    Reserved(*mut core::ffi::c_void),
    Retiring(*mut core::ffi::c_void),
    Retained(PascalFlushPage),
    RetainedConflict(PascalFlushPage, PascalFlushPage),
    MarkerConflict(*mut core::ffi::c_void, PascalFlushPage),
}

struct PascalFlushOwnerStore(
    core::cell::UnsafeCell<[Option<PascalFlushOwnerState>; crate::gpu_registry::MAX_GPUS]>,
);

// Every access is serialized by the same IRQ-saving registry lock that owns
// the stable GPU slot index. DMA cleanup and MMIO happen only after releasing it.
unsafe impl Sync for PascalFlushOwnerStore {}

static PASCAL_FLUSH_OWNERS: PascalFlushOwnerStore = PascalFlushOwnerStore(
    core::cell::UnsafeCell::new([const { None }; crate::gpu_registry::MAX_GPUS]),
);

impl PascalFlushOwnerStore {
    fn lock() -> usize {
        // SAFETY: `nv_rs_gpu_registry_lock` acquires the registry spinlock and returns saved IRQ flags.
        unsafe { nv_rs_gpu_registry_lock() }
    }

    fn unlock(flags: usize) {
        // SAFETY: `flags` was returned by `PascalFlushOwnerStore::lock` on this thread.
        unsafe { nv_rs_gpu_registry_unlock(flags) }
    }

    fn prepare(slot: usize, guard: &mut LockedGpuRegisters) -> Result<(), i32> {
        let pci = guard.pci_token();
        let flags = Self::lock();
        let slots = unsafe { &mut *PASCAL_FLUSH_OWNERS.0.get() };
        let target = &mut slots[slot];
        let retained = match target.take() {
            None => {
                *target = Some(PascalFlushOwnerState::Reserved(pci));
                None
            }
            Some(PascalFlushOwnerState::Retained(page)) if page.pci == pci => {
                *target = Some(PascalFlushOwnerState::Retiring(pci));
                Some(page)
            }
            Some(state) => {
                *target = Some(state);
                Self::unlock(flags);
                return Err(-16);
            }
        };
        Self::unlock(flags);
        if let Some(page) = retained {
            match page.retire_unreserved(guard) {
                Ok(()) => Self::transition_marker(slot, pci, true, None)?,
                Err(failure) => {
                    let error = failure.error;
                    Self::transition_marker(slot, pci, false, failure.owner)?;
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    fn cancel(slot: usize, pci: *mut core::ffi::c_void) {
        let flags = Self::lock();
        let target = &mut unsafe { &mut *PASCAL_FLUSH_OWNERS.0.get() }[slot];
        if matches!(target, Some(PascalFlushOwnerState::Reserved(owner)) if *owner == pci) {
            *target = None;
        }
        Self::unlock(flags);
    }

    fn begin_retire(page: &PascalFlushPage) -> Result<(), i32> {
        let slot = page.owner_slot;
        let flags = Self::lock();
        let target = &mut unsafe { &mut *PASCAL_FLUSH_OWNERS.0.get() }[slot];
        let result = match target {
            Some(PascalFlushOwnerState::Reserved(pci)) if *pci == page.pci => {
                *target = Some(PascalFlushOwnerState::Retiring(page.pci));
                Ok(())
            }
            _ => Err(-16),
        };
        Self::unlock(flags);
        result
    }

    fn retain_reserved(page: PascalFlushPage) -> Result<(), PascalFlushPage> {
        let slot = page.owner_slot;
        let pci = page.pci;
        let flags = Self::lock();
        let target = &mut unsafe { &mut *PASCAL_FLUSH_OWNERS.0.get() }[slot];
        if matches!(target, Some(PascalFlushOwnerState::Reserved(owner)) if *owner == pci) {
            *target = Some(PascalFlushOwnerState::Retained(page));
            Self::unlock(flags);
            return Ok(());
        }
        Self::unlock(flags);
        Err(page)
    }

    fn transition_marker(
        slot: usize,
        pci: *mut core::ffi::c_void,
        reserve: bool,
        retained: Option<PascalFlushPage>,
    ) -> Result<(), i32> {
        let flags = Self::lock();
        let target = &mut unsafe { &mut *PASCAL_FLUSH_OWNERS.0.get() }[slot];
        let result = if matches!(target, Some(PascalFlushOwnerState::Retiring(owner)) if *owner == pci)
        {
            *target = retained.map(PascalFlushOwnerState::Retained).or_else(|| {
                reserve.then_some(PascalFlushOwnerState::Reserved(pci))
            });
            Ok(())
        } else {
            Err(-16)
        };
        Self::unlock(flags);
        result
    }

    fn retain_retiring(page: PascalFlushPage) {
        let slot = page.owner_slot;
        let pci = page.pci;
        let flags = Self::lock();
        let target = &mut unsafe { &mut *PASCAL_FLUSH_OWNERS.0.get() }[slot];
        *target = match target.take() {
            Some(PascalFlushOwnerState::Retiring(owner)) if owner == pci => {
                Some(PascalFlushOwnerState::Retained(page))
            }
            Some(PascalFlushOwnerState::Retained(prior)) => {
                Some(PascalFlushOwnerState::RetainedConflict(prior, page))
            }
            Some(PascalFlushOwnerState::Reserved(owner))
            | Some(PascalFlushOwnerState::Retiring(owner)) => {
                Some(PascalFlushOwnerState::MarkerConflict(owner, page))
            }
            Some(PascalFlushOwnerState::RetainedConflict(first, second)) => {
                // A conflict state rejects every new prepare, so a third owner
                // cannot be produced through the serialized runtime path.
                *target = Some(PascalFlushOwnerState::RetainedConflict(first, second));
                Self::unlock(flags);
                return;
            }
            Some(PascalFlushOwnerState::MarkerConflict(owner, prior)) => {
                *target = Some(PascalFlushOwnerState::MarkerConflict(owner, prior));
                Self::unlock(flags);
                return;
            }
            None => Some(PascalFlushOwnerState::Retained(page)),
        };
        Self::unlock(flags);
    }
}

struct PascalFlushRetireFailure {
    error: i32,
    owner: Option<PascalFlushPage>,
}

impl PascalFlushRetireFailure {
    fn preserve(self) -> i32 {
        let error = self.error;
        if let Some(owner) = self.owner {
            PascalFlushOwnerStore::retain_retiring(owner);
        }
        error
    }
}

impl PascalFlushPage {
    fn allocate(owner_slot: usize, guard: &mut LockedGpuRegisters) -> Result<Self, i32> {
        use nv_rs_core::dma::Backend;
        use nv_rs_core::gpu::acr_inputs::FLUSH_BYTES;
        let mut dma = unsafe { crate::dma::LinuxDma::from_owned_pci(guard.pci_token(), 32) }
            .map_err(|error| error.0)?;
        let backing = match dma.allocate(FLUSH_BYTES, FLUSH_BYTES) {
            Ok(backing) => backing,
            Err(error) => return dma.close_in_place().map_err(|e| e.0).and(Err(error.0)),
        };
        let mapping = match dma.map(&backing) {
            Ok(mapping) => mapping,
            Err(error) => {
                dma.release(&backing).map_err(|e| e.0)?;
                dma.close_in_place().map_err(|e| e.0)?;
                return Err(error.0);
            }
        };
        if mapping.address == 0 || mapping.address % FLUSH_BYTES != 0
            || mapping.address.checked_add(FLUSH_BYTES).is_none_or(|end| end > 1u64 << 32)
        {
            dma.unmap(&backing, &mapping).map_err(|e| e.0)?;
            dma.release(&backing).map_err(|e| e.0)?;
            dma.close_in_place().map_err(|e| e.0)?;
            return Err(-22);
        }
        Ok(Self {
            owner_slot,
            pci: guard.pci_token(),
            dma,
            backing,
            mapping,
        })
    }

    fn program(&self, guard: &mut LockedGpuRegisters) -> Result<(), i32> {
        use nv_rs_core::gpu::acr_inputs::{FLUSH_ADDRESS_REGISTER, FLUSH_ADDRESS_SHIFT};
        let previous = guard.read(FLUSH_ADDRESS_REGISTER)?;
        let address = (self.mapping.address >> FLUSH_ADDRESS_SHIFT) as u32;
        unsafe { nv_rs_bringup_note(guard.pci_token(), 0x4c47_00e0, previous) };
        guard.write(FLUSH_ADDRESS_REGISTER, address)?;
        if guard.read(FLUSH_ADDRESS_REGISTER)? != address {
            return Err(-5);
        }
        unsafe { nv_rs_bringup_note(guard.pci_token(), 0x4c47_00e1, address) };
        Ok(())
    }

    fn retire(self, guard: &mut LockedGpuRegisters) -> Result<(), PascalFlushRetireFailure> {
        if let Err(error) = PascalFlushOwnerStore::begin_retire(&self) {
            return Err(PascalFlushRetireFailure { error, owner: Some(self) });
        }
        let slot = self.owner_slot;
        let pci = self.pci;
        match self.retire_unreserved(guard) {
            Ok(()) => PascalFlushOwnerStore::transition_marker(slot, pci, false, None)
                .map_err(|error| PascalFlushRetireFailure { error, owner: None }),
            Err(failure) => Err(failure),
        }
    }

    fn retire_unreserved(
        mut self,
        guard: &mut LockedGpuRegisters,
    ) -> Result<(), PascalFlushRetireFailure> {
        use nv_rs_core::gpu::acr_inputs::FLUSH_ADDRESS_REGISTER;
        // SAFETY: `guard` holds the device register lock and its `pci_token()` is live for the duration of this call.
        let status = unsafe { nv_rs_pci_quiesce_dma(guard.pci_token()) };
        if status != 0 {
            return Err(PascalFlushRetireFailure { error: status, owner: Some(self) });
        }
        // Do not republish the previous driver's retired IOVA. Keep the
        // new mapping alive if clearing the register cannot be verified.
        let idle = match guard.read(0x88004) {
            Ok(idle) => idle,
            Err(error) => return Err(PascalFlushRetireFailure { error, owner: Some(self) }),
        };
        if idle == u32::MAX || (idle & 0xfff0_0000) == 0xbad0_0000 || idle & 4 != 0 {
            return Err(PascalFlushRetireFailure { error: -5, owner: Some(self) });
        }
        if let Err(error) = guard.write(FLUSH_ADDRESS_REGISTER, 0) {
            return Err(PascalFlushRetireFailure { error, owner: Some(self) });
        }
        match guard.read(FLUSH_ADDRESS_REGISTER) {
            Ok(0) => {}
            Ok(_) => return Err(PascalFlushRetireFailure { error: -5, owner: Some(self) }),
            Err(error) => return Err(PascalFlushRetireFailure { error, owner: Some(self) }),
        }
        // All device reachability checks above have succeeded. Let the one
        // owned DMA context retire its mapping, backing and PCI reference as a
        // single cleanup operation; a partial unmap must never be retried.
        if let Err(error) = unsafe { self.dma.force_close() } {
            return Err(PascalFlushRetireFailure {
                error: error.0,
                owner: Some(self),
            });
        }
        Ok(())
    }
}

/// The CPU may not write the sensor's I2C port.
#[cfg(not(nv_rs_edu_guest))]
const INA3221_PORT_LOCKED: u8 = 9;

#[cfg(not(nv_rs_edu_guest))]
enum LegacyIna3221Poll {
    /// Monitor responded with valid TI INA3221 Mfg/Die IDs.
    Identified(nv_rs_core::gpu::pmgr_i2c::Ina3221Reading),
    /// Bus error, NACK, or unexpected Mfg/Die IDs, with a compact diagnostic reason and
    /// `NV_PMGR_I2C_OVERRIDE` readback byte after attempting bit-bang enable (`0x07`). With code
    /// [`INA3221_PORT_LOCKED`] nothing was tried, and the byte is the port's access mask.
    Unavailable {
        code: u8,
        override_rb: u8,
        retryable: bool,
    },
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn poll_legacy_ina3221(
    lease: &GpuLease,
    cfg: nv_rs_core::rmapi::nvml_ctrl::VbiosIna3221,
    pascal: bool,
    probe_override: bool,
) -> LegacyIna3221Poll {
    use nv_rs_core::gpu::pmgr_i2c::{
        ina3221_read_board_power_fxp8_8, pascal_port_locked, port_reg, I2cError, OFF_OVERRIDE,
        OVERRIDE_SCL_OUT, OVERRIDE_SDA_OUT, OVERRIDE_SIGNALS_ENABLE,
    };
    use nv_rs_core::gpu::registers::RegisterIo;

    let Ok(mut regs) = (unsafe { lease.lock_register_io() }) else {
        return LegacyIna3221Poll::Unavailable {
            code: 1,
            override_rb: 0,
            retryable: true,
        };
    };
    if pascal && let Some(mask) = pascal_port_locked(&mut regs, u32::from(cfg.port)) {
        return LegacyIna3221Poll::Unavailable {
            code: INA3221_PORT_LOCKED,
            override_rb: mask as u8,
            retryable: false,
        };
    }
    match ina3221_read_board_power_fxp8_8(
        &mut regs,
        u32::from(cfg.port),
        cfg.addr_7bit,
        [
            u32::from(cfg.shunts_fxp8_8[0]),
            u32::from(cfg.shunts_fxp8_8[1]),
            u32::from(cfg.shunts_fxp8_8[2]),
        ],
        |us| unsafe { nv_rs_os_busy_us(us) },
    ) {
        Ok(reading) => {
            if !reading.is_ti_3221() {
                return LegacyIna3221Poll::Unavailable {
                    code: 7,
                    override_rb: 0,
                    retryable: false,
                };
            }
            LegacyIna3221Poll::Identified(reading)
        }
        Err(err) => {
            let (code, retryable) = match err {
                I2cError::InvalidPort => (2, false),
                I2cError::BusError => (3, false),
                I2cError::NoAck => (4, true),
                I2cError::Timeout => (5, true),
                I2cError::BusBusy => (6, true),
                I2cError::InvalidSample => (8, true),
            };
            let override_rb = if probe_override && !matches!(err, I2cError::InvalidSample) {
                if let Some(ov_reg) = port_reg(u32::from(cfg.port), OFF_OVERRIDE) {
                    if let Ok(prev) = regs.read32(ov_reg) {
                        let _ = regs.write32(
                            ov_reg,
                            OVERRIDE_SIGNALS_ENABLE | OVERRIDE_SCL_OUT | OVERRIDE_SDA_OUT,
                        );
                        let rb = regs.read32(ov_reg).unwrap_or(0) as u8;
                        let _ = regs.write32(ov_reg, prev & !OVERRIDE_SIGNALS_ENABLE);
                        rb
                    } else {
                        0
                    }
                } else {
                    0
                }
            } else {
                0
            };
            LegacyIna3221Poll::Unavailable {
                code,
                override_rb,
                retryable,
            }
        }
    }
}

/// The board power of one reading of the monitor, or `None` when it is not a plausible one.
///
/// `topology` makes the board power from the inputs of the monitor, as stock does. Without it, or
/// when it has rows that are not known, the power is the sum of the inputs.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn board_power(
    lease: &GpuLease,
    cfg: &nv_rs_core::rmapi::nvml_ctrl::VbiosIna3221,
    reading: &nv_rs_core::gpu::pmgr_i2c::Ina3221Reading,
    topology: Option<&crate::rmapi_node::PowerTopologyRef>,
) -> Option<nv_rs_core::rmapi::nvml_ctrl::BoardPower> {
    use nv_rs_core::rmapi::nvml_ctrl::BoardPower;
    // SAFETY: the lease keeps its PCI token live for the call.
    let pstate = unsafe { crate::rmapi_node::live_pstate(lease.pci_token()) };
    let make = |table: Option<&_>| BoardPower::from_reading(cfg, reading, pstate, table);
    let power = topology.map_or_else(|| make(None), |t| t.with_table(make));
    nv_rs_core::gpu::thermal_power::is_valid_power_mw(power.mw).then_some(power)
}

/// One poll of the board power by the CPU's own I2C, with its note. Sets `sensor` to `None` when
/// polling again cannot help.
///
/// The first poll notes every result. A later poll goes on silently, with one exception: it ends
/// the polling, with the note, when it finds that the CPU may not write the port. The first poll
/// misses that when it cannot read the port's mask. [`board_power`] makes the power of a reading.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn poll_cpu_board_power(
    lease: &GpuLease,
    chip: nv_rs_core::gpu::legacy_hal::chip::ChipId,
    sensor: &mut Option<nv_rs_core::rmapi::nvml_ctrl::VbiosIna3221>,
    topology: Option<&crate::rmapi_node::PowerTopologyRef>,
    first: bool,
) -> Option<nv_rs_core::rmapi::nvml_ctrl::BoardPower> {
    let cfg = (*sensor)?;
    let (power, result) = match poll_legacy_ina3221(lease, cfg, chip.is_pascal(), first) {
        LegacyIna3221Poll::Identified(reading) => {
            (board_power(lease, &cfg, &reading, topology), first.then_some(0))
        }
        LegacyIna3221Poll::Unavailable {
            code,
            override_rb,
            retryable,
        } => {
            let report = first || code == INA3221_PORT_LOCKED;
            if report && !retryable {
                *sensor = None;
            }
            let result = (u32::from(code) << 8) | u32::from(override_rb);
            (None, report.then_some(result))
        }
    };
    if let Some(result) = result {
        let hdr = (u32::from(cfg.port) << 24) | (u32::from(cfg.addr_7bit) << 16);
        // SAFETY: the lease keeps its PCI token live for the call.
        unsafe { nv_rs_bringup_note(lease.pci_token(), NOTE_LEGACY_INA3221, hdr | result) };
    }
    power
}

/// A running [`Meter`](nv_rs_core::gpu::ba_power::Meter), on the heap: the stack frame of
/// [`boot_maxwell_pascal_pre_gsp_inner`] has no room for it.
#[cfg(not(nv_rs_edu_guest))]
struct BaPowerMeter(crate::nvdec_bringup::Storage);

#[cfg(not(nv_rs_edu_guest))]
impl BaPowerMeter {
    /// Allocates first, so that `start` writes no register when there is no memory.
    fn new(
        start: impl FnOnce() -> Result<nv_rs_core::gpu::ba_power::Meter, nv_rs_abi::NvStatus>,
    ) -> Result<Self, nv_rs_abi::NvStatus> {
        use nv_rs_core::gpu::ba_power::Meter;
        let storage = crate::nvdec_bringup::Storage::zeroed(core::mem::size_of::<Meter>())
            .filter(|storage| storage.aligned_for::<Meter>())
            .ok_or(nv_rs_core::rmapi::status::NO_MEMORY)?;
        let meter = start()?;
        // SAFETY: the storage is owned here, large enough and aligned.
        unsafe { storage.pointer.cast::<Meter>().write(meter) };
        Ok(Self(storage))
    }

    fn get(&self) -> &nv_rs_core::gpu::ba_power::Meter {
        // SAFETY: `new` wrote a `Meter`, and `self` owns the storage.
        unsafe { self.0.pointer.cast().as_ref() }
    }

    fn get_mut(&mut self) -> &mut nv_rs_core::gpu::ba_power::Meter {
        // SAFETY: as in `get`, and `self` is borrowed for writing.
        unsafe { self.0.pointer.cast().as_mut() }
    }
}

/// Starts the power counter of a GM107 (`nv_rs_core::gpu::ba_power`), from the tables of its VBIOS
/// and its leakage fuse. The note gives the result, never the fuse.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn start_ba_power(lease: &GpuLease) -> Option<BaPowerMeter> {
    use nv_rs_core::gpu::ba_power::{BaPower, Meter};
    use nv_rs_core::gpu::registers::RegisterIo;
    use nv_rs_core::rmapi::nvml_ctrl as rom;
    use nv_rs_core::rmapi::status;
    type Tables = (rom::VbiosPwrDevices, rom::VbiosPwrEquations);

    // SAFETY: the caller holds the runtime session of `lease`, so BAR0 stays mapped until the guard
    // drops.
    let mut registers = unsafe { lease.lock_register_io() }.ok()?;
    let started = (|| {
        // 2.4 KiB, too much for the stack.
        let mut tables = crate::nvdec_bringup::Storage::zeroed(core::mem::size_of::<Tables>())
            .filter(|storage| storage.aligned_for::<Tables>())
            .ok_or(status::NO_MEMORY)?;
        // SAFETY: the storage is owned here, large enough and aligned, and every field of the two
        // tables may be 0.
        let (devices, equations) = unsafe { tables.pointer.cast::<Tables>().as_mut() };
        let mut read = |at: u64| registers.read32(u32::try_from(at).ok()?).ok();
        if !rom::try_read_prom_vbios_pwr_devices_into(&mut read, true, devices)
            || !rom::try_read_prom_vbios_pwr_equations_into(&mut read, true, equations)
        {
            return Err(status::OBJECT_NOT_FOUND);
        }
        let rail = rom::read_prom_vbios_volt_pwm_v50(|at| read(at).unwrap_or(u32::MAX));
        // The ROM and the fuses are read in turn, never at the same time.
        let read = core::cell::RefCell::new(read);
        let one = |at| (read.try_borrow_mut().ok()?)(at);
        let iddq_ma = rom::try_read_prom_iddq_ma(true, one, one);
        let counter = iddq_ma.and_then(|iddq_ma| BaPower::new(devices, equations, iddq_ma));
        drop(read);
        let (Some(counter), Some(rail)) = (counter, rail) else {
            return Err(status::NOT_SUPPORTED);
        };
        BaPowerMeter::new(|| Meter::start(&mut registers, counter, rail))
    })();
    let result = started.as_ref().err().map_or(0, |error| error.0);
    // SAFETY: the lease keeps its PCI token live for the call.
    unsafe { nv_rs_bringup_note(lease.pci_token(), NOTE_GM107_BA_POWER, result) };
    started.ok()
}

/// Puts back what the registers of the counter held before [`start_ba_power`]. A failure is noted.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn stop_ba_power(lease: &GpuLease, meter: &nv_rs_core::gpu::ba_power::Meter) {
    // SAFETY: as in `start_ba_power`.
    let stopped = unsafe { lease.lock_register_io() }
        .map_err(|errno| errno as u32)
        .and_then(|mut registers| meter.stop(&mut registers).map_err(|error| error.0));
    if let Err(error) = stopped {
        // SAFETY: the lease keeps its PCI token live for the call.
        unsafe { nv_rs_bringup_note(lease.pci_token(), NOTE_GM107_BA_POWER, error) };
    }
}

/// The core clock of a Tesla P4 in open loop (`nv_rs_core::gpu::gp104_open_loop`), opt-in with the
/// module parameter `p4_gpc_ndiv`, stock divergence SD-5499: stock asks its PMU for every clock,
/// this driver writes the multipliers at the boot voltage.
///
/// [`start`](Self::start) reads the VBIOS's words and writes nothing. Each telemetry tick of the
/// runtime worker (200 ms) moves the clocks to where they belong for the chip's temperature, the
/// load and the parameter. [`stop`](Self::stop) puts the VBIOS's words back when the worker
/// leaves its loop, which every unbind, module unload, suspend, AER recovery and removal goes
/// through.
#[cfg(not(nv_rs_edu_guest))]
struct P4Clock {
    clock: nv_rs_core::gpu::gp104_open_loop::OpenLoop,
    gpu_id: u32,
    /// The RM activity epoch at the last tick.
    epoch: u32,
    /// What the log said last: the multiplier and the error, so a tick that changes nothing says nothing.
    shown: Option<(u16, Option<nv_rs_core::gpu::gp104_open_loop::Error>)>,
}

#[cfg(not(nv_rs_edu_guest))]
impl P4Clock {
    /// The temperature the log shows when the sensor gave none.
    const NO_CELSIUS: i32 = -128;
    /// How often [`stop`](Self::stop) tries the restore.
    const STOP_TRIES: u32 = 5;

    /// The parameter: 0 leaves the clocks alone, any other value is the core NDIV asked for.
    fn wanted() -> u16 {
        // SAFETY: gpu_owner.c returns a module parameter with READ_ONCE; no argument, no state.
        let ndiv = unsafe { nv_rs_p4_gpc_ndiv() };
        u16::try_from(ndiv).unwrap_or(u16::MAX)
    }

    fn log(
        pci: *mut core::ffi::c_void,
        what: &core::ffi::CStr,
        first: u32,
        second: u32,
        hex: bool,
    ) {
        // SAFETY: a NUL-terminated string, the token of the adapter the caller holds, and numbers.
        unsafe { nv_rs_p4_clock_log(pci, what.as_ptr().cast(), first, second, hex) };
    }

    fn log_error(
        pci: *mut core::ffi::c_void,
        what: &core::ffi::CStr,
        error: nv_rs_core::gpu::gp104_open_loop::Error,
    ) {
        use nv_rs_core::gpu::gp104_open_loop::Error;
        let (first, second) = match error {
            Error::Request(register, word) | Error::Rail(register, word) => (register, word),
            Error::Register(status) => (u32::MAX, status.0),
            Error::Chip(word) => (0, word),
            Error::Board(word) => (0x8_8000, word),
            Error::Halted => (u32::MAX, u32::MAX),
        };
        Self::log(pci, what, first, second, true);
    }

    /// The controller of a Tesla P4 whose clocks and rail are as the VBIOS leaves them, or none.
    /// Finishes a restore kept from an earlier stop first. Without the parameter or the PMU
    /// `session`, no controller starts and nothing else is read.
    #[inline(never)]
    fn start(lease: &GpuLease, session: bool) -> Option<Self> {
        use nv_rs_core::gpu::gp104_open_loop::{self as open_loop, OpenLoop};
        let pci = lease.pci_token();
        // A restore that an earlier runtime stop could not finish is finished first, whatever the
        // parameter is now; until it is, no controller starts.
        if let Some(retained) = lease.p4_clock_retained() {
            // SAFETY: as below.
            let mut guard = unsafe { lease.lock_register_io() }.ok()?;
            let finished = OpenLoop::resume(&mut guard, retained).and_then(|mut clock| {
                // SAFETY: a busy wait of the settle time, with no lock but the register guard held.
                let stopped = clock.stop(&mut guard, |us| unsafe { nv_rs_os_busy_us(us) });
                if stopped.is_err() {
                    // This stop may have moved some requests before it failed: the record kept
                    // is the updated one, so that the next start takes those words for its own.
                    lease.retain_p4_clock(Some(clock.retained()));
                }
                stopped
            });
            match finished {
                Ok(()) => {
                    lease.retain_p4_clock(None);
                    Self::log(
                        pci,
                        c"p4_gpc_ndiv: finished the earlier restore, the VBIOS clocks are back",
                        0,
                        0,
                        false,
                    );
                }
                Err(error) => {
                    Self::log_error(
                        pci,
                        c"p4_gpc_ndiv: the earlier restore is still not finished,",
                        error,
                    );
                    return None;
                }
            }
        }
        if !session || Self::wanted() == 0 {
            return None;
        }
        // SAFETY: the runtime worker holds the lease for the whole park session; BAR0 stays mapped
        // until the guard drops.
        let mut guard = unsafe { lease.lock_register_io() }.ok()?;
        match OpenLoop::find(&mut guard) {
            Ok(clock) => {
                let rail = clock.rail();
                Self::log(
                    pci,
                    c"p4_gpc_ndiv: found the VBIOS clocks, core kHz and highest kHz:",
                    nv_rs_core::gpu::nafll_clock::gp10x_khz(clock.ndiv()),
                    nv_rs_core::gpu::nafll_clock::gp10x_khz(open_loop::MAX_NDIV),
                    false,
                );
                Self::log(
                    pci,
                    c"p4_gpc_ndiv: rail PWM 0 period and duty:",
                    rail[0],
                    rail[1],
                    true,
                );
                Self::log(
                    pci,
                    c"p4_gpc_ndiv: rail PWM 1 period and duty:",
                    rail[2],
                    rail[3],
                    true,
                );
                // SAFETY: the lease keeps its PCI token live for the call.
                let gpu_id = unsafe { nv_rs_pci_gpu_id(pci) };
                Some(Self {
                    clock,
                    gpu_id,
                    epoch: crate::rmapi_node::gpu_activity_epoch(gpu_id),
                    shown: None,
                })
            }
            Err(error) => {
                Self::log_error(pci, c"p4_gpc_ndiv: not started,", error);
                None
            }
        }
    }

    /// One tick. A failed step is logged; the library has put the VBIOS's words back and keeps
    /// them there until [`stop`](Self::stop).
    #[inline(never)]
    fn tick(&mut self, lease: &GpuLease) {
        use nv_rs_core::gpu::{
            ctxsw_dump::NV_PGRAPH_STATUS, gp104_open_loop::Sample, thermal_power,
        };
        if self.clock.halted() && self.clock.restored() {
            return;
        }
        let pci = lease.pci_token();
        // SAFETY: as in `start`.
        let Ok(mut guard) = (unsafe { lease.lock_register_io() }) else {
            return;
        };
        let epoch = crate::rmapi_node::gpu_activity_epoch(self.gpu_id);
        // Work since the last tick: an RM call that schedules work, or graphics/compute busy now.
        // A status that does not read counts as busy; the rail and the temperature still decide.
        let busy = epoch != self.epoch || guard.read(NV_PGRAPH_STATUS) != Ok(0);
        self.epoch = epoch;
        let sensor = guard
            .read(0)
            .ok()
            .and_then(thermal_power::DieSensor::for_pmc_boot0);
        let celsius = sensor.and_then(|sensor| {
            let word = guard
                .read(thermal_power::temperature_register(Some(sensor)))
                .ok()?;
            thermal_power::die_temperature_celsius(Some(sensor), |_| word)
        });
        // SAFETY: gpu_owner.c returns a module parameter with READ_ONCE; no argument, no state.
        let idle = unsafe { nv_rs_idle_pstate() };
        // SAFETY: as above.
        let delay_s = unsafe { nv_rs_idle_pstate_delay_s() };
        // Five ticks a second.
        let idle_after = idle.then(|| delay_s.saturating_mul(5).max(1));
        let sample = Sample {
            celsius,
            busy,
            wanted: Self::wanted(),
            idle_after,
        };
        // SAFETY: a busy wait of the settle time, with no lock but the register guard held.
        let result = self
            .clock
            .settle(&mut guard, sample, |us| unsafe { nv_rs_os_busy_us(us) });
        drop(guard);
        let now = (self.clock.ndiv(), result.err());
        if self.shown == Some(now) {
            return;
        }
        self.shown = Some(now);
        match result {
            Ok(()) => Self::log(
                pci,
                c"p4_gpc_ndiv: core kHz and chip temperature:",
                nv_rs_core::gpu::nafll_clock::gp10x_khz(now.0),
                celsius.unwrap_or(Self::NO_CELSIUS) as u32,
                false,
            ),
            Err(error) if self.clock.restored() => Self::log_error(
                pci,
                c"p4_gpc_ndiv: stopped, the VBIOS clocks are back,",
                error,
            ),
            Err(error) => Self::log_error(
                pci,
                c"p4_gpc_ndiv: stopped, the VBIOS clocks are NOT back yet (retried each tick),",
                error,
            ),
        }
    }

    /// Puts the VBIOS's words back, up to [`Self::STOP_TRIES`] times 1 ms apart. An error is logged
    /// and returned as an errno.
    ///
    /// A restore that still fails is kept with the GPU (`retain_p4_clock`), with the words this
    /// driver owns, and the next runtime start finishes it before anything else. A word of
    /// somebody else is never written.
    #[inline(never)]
    fn stop(mut self, lease: &GpuLease) -> Result<(), i32> {
        let pci = lease.pci_token();
        let mut last = None;
        for attempt in 0..Self::STOP_TRIES {
            if attempt != 0 {
                // SAFETY: a busy wait with no lock held.
                unsafe { nv_rs_os_busy_us(1000) };
            }
            // SAFETY: as in `start`.
            let Ok(mut guard) = (unsafe { lease.lock_register_io() }) else {
                continue;
            };
            // SAFETY: as in `tick`.
            match self
                .clock
                .stop(&mut guard, |us| unsafe { nv_rs_os_busy_us(us) })
            {
                Ok(()) => {
                    Self::log(
                        pci,
                        c"p4_gpc_ndiv: the VBIOS clocks are back, core kHz:",
                        nv_rs_core::gpu::nafll_clock::gp10x_khz(self.clock.ndiv()),
                        0,
                        false,
                    );
                    return Ok(());
                }
                // A word of somebody else is never written, however often this is tried.
                Err(error) => last = Some(error),
            }
        }
        // Kept with the GPU, so that the next runtime start finishes it (`start`).
        lease.retain_p4_clock(Some(self.clock.retained()));
        match last {
            Some(error) => {
                Self::log_error(pci, c"p4_gpc_ndiv: the VBIOS clocks are NOT back,", error)
            }
            None => Self::log(
                pci,
                c"p4_gpc_ndiv: the VBIOS clocks are NOT back, no register lock",
                0,
                0,
                false,
            ),
        }
        Err(-5)
    }
}

/// The [`P4Clock`] of a runtime session, on the heap: `boot_maxwell_pascal_pre_gsp_inner` holds
/// only this vector header, so its stack frame stays under the module gate's 1,024 bytes.
#[cfg(not(nv_rs_edu_guest))]
struct P4ClockSlot(crate::kernel_vec::AutoKernelVec<P4Clock>);

#[cfg(not(nv_rs_edu_guest))]
impl P4ClockSlot {
    /// [`P4Clock::start`] on a GP104; empty on any other chip. If the controller cannot be kept
    /// on the heap it is dropped before it wrote anything, and the clocks stay the VBIOS's.
    #[inline(never)]
    fn start(
        lease: &GpuLease,
        chip: nv_rs_core::gpu::legacy_hal::chip::ChipId,
        session: bool,
    ) -> Self {
        let mut slot = Self(crate::kernel_vec::AutoKernelVec(
            crate::kernel_vec::KernelVec::new(),
        ));
        if chip != nv_rs_core::gpu::legacy_hal::chip::ChipId::Gp104 {
            return slot;
        }
        if let Some(clock) = P4Clock::start(lease, session) {
            if slot.0 .0.push(clock).is_none() {
                P4Clock::log(
                    lease.pci_token(),
                    c"p4_gpc_ndiv: not started, no memory for the controller",
                    0,
                    0,
                    false,
                );
            }
        }
        slot
    }

    #[inline(never)]
    fn tick(&mut self, lease: &GpuLease) {
        if let Some(clock) = self.0 .0.iter_mut().next() {
            clock.tick(lease);
        }
    }

    #[inline(never)]
    fn stop(&mut self, lease: &GpuLease) -> Result<(), i32> {
        match self.0 .0.pop_owned() {
            Some(clock) => clock.stop(lease),
            None => Ok(()),
        }
    }
}

/// One reading of the counter in mW. `None` also when it is outside the range of a board.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn poll_ba_power(lease: &GpuLease, meter: &mut nv_rs_core::gpu::ba_power::Meter) -> Option<u32> {
    // SAFETY: as in `start_ba_power`.
    let mut registers = unsafe { lease.lock_register_io() }.ok()?;
    meter
        .poll(&mut registers)
        .filter(|&mw| nv_rs_core::gpu::thermal_power::is_valid_power_mw(mw))
}

/// One poll of the board power by the runtime worker, published as live telemetry: through the LS
/// PMU when its `session` is up, else by the CPU's own I2C. A GM107 without a sensor has the GPU's
/// own `counter` for it. `first` is the poll at startup.
///
/// Returns the published power in mW. `None`: nothing was published, because the RM API lock was
/// busy. The reading stays in this frame, so the caller's frame does not hold it.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn poll_and_publish_board_power(
    lease: &GpuLease,
    chip: nv_rs_core::gpu::legacy_hal::chip::ChipId,
    session: Option<&mut crate::gp104_pmu_i2c::Session>,
    sensor: &mut Option<nv_rs_core::rmapi::nvml_ctrl::VbiosIna3221>,
    topology: Option<&crate::rmapi_node::PowerTopologyRef>,
    counter: Option<&mut nv_rs_core::gpu::ba_power::Meter>,
    first: bool,
) -> Option<Option<u32>> {
    let pci = lease.pci_token();
    let power = match (*sensor, session) {
        (None, _) if first => {
            // SAFETY: the lease keeps its PCI token live for the call.
            unsafe { nv_rs_bringup_note(pci, NOTE_LEGACY_INA3221, 0xff00_0000) };
            // The counter has its first value at the next poll.
            None
        }
        (None, _) => counter
            .and_then(|meter| poll_ba_power(lease, meter))
            .map(Into::into),
        (Some(cfg), Some(session)) if first => {
            let hdr = (u32::from(cfg.port) << 24) | (u32::from(cfg.addr_7bit) << 16);
            let power = session
                .poll_ina3221(lease, cfg)
                .and_then(|reading| board_power(lease, &cfg, &reading, topology));
            let result = hdr | if power.is_some() { 0 } else { 0x0500 };
            // SAFETY: the lease keeps its PCI token live for the call.
            unsafe { nv_rs_bringup_note(pci, NOTE_LEGACY_INA3221, result) };
            power
        }
        // Serialize PRAMIN window (`0x1700`) access against `rmapi_engine.rs`, which moves
        // `0x1700` under `rm_api` without `lock_register_io()`. Skip this tick when `rm_api` is
        // busy instead of racing or clearing the last reading.
        (Some(cfg), Some(session)) => poll_parked_pmu_power_with(
            // SAFETY: `nv_rs_runtime_park_wait` released `rm_api` while parked; `ApiGuard`
            // releases it on drop.
            || unsafe { ApiGuard::try_acquire() },
            || session.poll_ina3221(lease, cfg),
        )?
        .and_then(|reading| board_power(lease, &cfg, &reading, topology)),
        (Some(_), None) => poll_cpu_board_power(lease, chip, sensor, topology, first),
    };
    // SAFETY: the lease keeps its PCI handle live for the call.
    unsafe { crate::rmapi_node::update_live_telemetry(pci, 0, None, power, None, first) };
    Some(power.map(|p| p.mw))
}

/// Pre-GSP Pascal chips that run the LS PMU board-power session (`gp104_pmu_i2c`).
///
/// GP104 and GP106 share the GP10x ACR/SEC2/PMU HAL: the GP106 getter slots
/// (`tools/gp106/pmu_i2c_bundles.py`, chip HAL 0x20) return the same bundles
/// the `gp104-runtime.fw` container carries - ACR HS `0x1143150`, ACR unload
/// image `0x11413c0` with signatures `0x11410e8`, PMU LS `0x1143768`, PMU boot
/// loader `0x11432e0` and SEC2 boot loader `0x11401d8`. The PMU super-surface
/// size for chip word 0x20 is `0x20_7a00`, as for GP104.
#[cfg(not(nv_rs_edu_guest))]
const fn pascal_pmu_i2c_chip(id: nv_rs_core::gpu::legacy_hal::chip::ChipId) -> bool {
    match id {
        nv_rs_core::gpu::legacy_hal::chip::ChipId::Gp104
        | nv_rs_core::gpu::legacy_hal::chip::ChipId::Gp106 => true,
        _ => false,
    }
}

/// Chips routed through the Pascal PMU Devinit cold-POST path (`devinit_bringup::gp104_runtime_vram`).
#[cfg(not(nv_rs_edu_guest))]
const fn pascal_cold_post_chip(id: nv_rs_core::gpu::legacy_hal::chip::ChipId) -> bool {
    nv_rs_core::gpu::vbios_devinit::PascalDevinitChip::from_chip_id(id).is_some()
}

/// Decoded GM107 GR netlist (`0x1147e08`, `_nv032796rm`) held in heap storage so
/// `boot_maxwell_pascal_pre_gsp_inner` keeps its stack frame small.
struct Gm107NetlistStorage {
    storage: nvdec_bringup::Storage,
    bytes: usize,
}

impl Gm107NetlistStorage {
    fn bytes(&self) -> &[u8] {
        // SAFETY: `self.storage` is exclusively owned, valid for `GM107_GR_NETLIST_MAX_BYTES`,
        // and `self.bytes <= GM107_GR_NETLIST_MAX_BYTES` bytes were initialized by `unpack`.
        unsafe {
            core::slice::from_raw_parts(self.storage.pointer.cast::<u8>().as_ptr(), self.bytes)
        }
    }
}

/// Decodes GM107's GR netlist (`0x1147e08`) from `gm20x.fw` in sleepable context before BAR0
/// is locked. Returns `None` if `gm20x.fw` is absent or predates `0x1147e08`, keeping older
/// firmware packs non-breaking.
#[inline(never)]
fn prepare_gm107_netlist(
    firmware: &Result<LoadedPack, firmware_pack::Error>,
) -> Option<Gm107NetlistStorage> {
    use nv_rs_core::gpu::{firmware_unpack, legacy_hal::pre_gsp_boot};

    let pack = firmware.as_ref().ok()?.pack().ok()?;
    let record = pack.descriptor(pre_gsp_boot::GM107_GR_NETLIST_DESCRIPTOR)?;
    let bytes = record.header.decoded_size as usize;
    if bytes == 0 || bytes > pre_gsp_boot::GM107_GR_NETLIST_MAX_BYTES {
        return None;
    }
    let storage = nvdec_bringup::Storage::zeroed(pre_gsp_boot::GM107_GR_NETLIST_MAX_BYTES)?;
    let workspace =
        nvdec_bringup::Storage::zeroed(core::mem::size_of::<firmware_unpack::Workspace>())
            .filter(|w| w.aligned_for::<firmware_unpack::Workspace>())?;
    // SAFETY: `storage` and `workspace` are freshly zeroed, exclusively owned, and aligned
    // (`bytes <= GM107_GR_NETLIST_MAX_BYTES`; `workspace` checked via `aligned_for`).
    let (output, work) = unsafe {
        (
            core::slice::from_raw_parts_mut(storage.pointer.cast::<u8>().as_ptr(), bytes),
            &mut *workspace
                .pointer
                .cast::<firmware_unpack::Workspace>()
                .as_ptr(),
        )
    };
    firmware_unpack::unpack(
        record.header,
        record.stored,
        output,
        work,
        firmware_unpack::Limits {
            max_output: bytes,
            max_blocks: 4096,
            max_symbols: 1 << 24,
        },
    )
    .ok()?;
    pre_gsp_boot::extract_gm107_fecs_images(output).ok()?;
    drop(workspace);
    Some(Gm107NetlistStorage { storage, bytes })
}

#[inline(never)]
fn boot_gm107_netlist_fecs(
    pci: *mut core::ffi::c_void,
    guard: &mut LockedGpuRegisters,
    netlist: &Gm107NetlistStorage,
) -> Result<Option<u64>, i32> {
    use nv_rs_core::gpu::legacy_hal::{
        chip::ChipId,
        pre_gsp_boot::{self, Gm107FecsError},
    };

    let Ok(images) = pre_gsp_boot::extract_gm107_fecs_images(netlist.bytes()) else {
        return Ok(None);
    };
    let result = pre_gsp_boot::boot_gm107_fecs_gpccs(
        ChipId::Gm107,
        &images,
        &mut McRegisters(guard),
        &mut |us| {
            // SAFETY: `nv_rs_os_busy_us` is a pure busy-delay helper safe in register-lock context.
            unsafe { nv_rs_os_busy_us(us) }
        },
    );
    let errno = |err| match err {
        Gm107FecsError::ScrubTimeout
        | Gm107FecsError::ReadyTimeout
        | Gm107FecsError::QueryTimeout => -110,
        Gm107FecsError::Register(st) => status_errno(st),
        Gm107FecsError::BusLost
        | Gm107FecsError::ResetFailed
        | Gm107FecsError::VerifyMismatch
        | Gm107FecsError::MailboxNotCleared => -5,
        Gm107FecsError::UnsupportedChip
        | Gm107FecsError::NetlistInvalid
        | Gm107FecsError::InvalidSize => -22,
    };
    pre_gsp_boot::gm107_netlist_step4_outcome(result, |err| {
        // SAFETY: the caller's lease keeps `pci` live.
        unsafe { nv_rs_bringup_note(pci, NOTE_LEGACY_GR_UNLOAD_FAIL, errno(err) as u32) }
    })
    .map_err(errno)
}

/// Unloads GM107's netlist Falcons if this start `booted` them and the engines are `retired`.
/// Falcons left loaded are logged, because the caller may have an earlier error to return.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn unload_gm107_netlist_fecs(
    lease: &GpuLease,
    pci: *mut core::ffi::c_void,
    booted: bool,
    retired: bool,
) -> Result<(), i32> {
    use nv_rs_core::gpu::legacy_hal::{chip::ChipId, pre_gsp_boot};

    pre_gsp_boot::unload_booted_gm107_netlist(
        booted,
        retired,
        || {
            // SAFETY: Caller holds the runtime stop or activation-failure path with no active
            // register lock guard on this lease.
            let mut guard = unsafe { lease.lock_register_io() }?;
            let ok = pre_gsp_boot::unload_gm107_fecs_gpccs(
                ChipId::Gm107,
                &mut McRegisters(&mut guard),
                &mut |us| {
                    // SAFETY: `nv_rs_os_busy_us` is a pure busy-delay helper safe in register-lock context.
                    unsafe { nv_rs_os_busy_us(us) }
                },
            );
            if ok {
                Ok(())
            } else {
                Err(-5)
            }
        },
        // SAFETY: `lease` keeps `pci` live, and the register lock is released by now.
        |err| unsafe { nv_rs_bringup_note(pci, NOTE_LEGACY_GR_UNLOAD_FAIL, err as u32) },
    )
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
unsafe fn poll_and_publish_legacy_fbpa_ecc(
    lease: &GpuLease,
    pci: *mut core::ffi::c_void,
    partition_mask: u16,
) {
    // SAFETY: `lease` is an active runtime `GpuLease`; `lock_register_io` synchronizes BAR0 register reads.
    let Ok(mut regs) = (unsafe { lease.lock_register_io() }) else {
        let empty = nv_rs_core::gpu::hbm_clock::FbpaEccSnapshot::zero();
        // SAFETY: `pci` is an active registered PCI token for this runtime.
        unsafe { crate::rmapi_node::update_live_ecc(pci, &empty) };
        return;
    };
    let ecc = nv_rs_core::gpu::hbm_clock::poll_fbpa_ecc_partitions(&mut regs, partition_mask);
    drop(regs);
    // SAFETY: `pci` is an active registered PCI token for this runtime.
    unsafe { crate::rmapi_node::update_live_ecc(pci, &ecc) };
}

#[inline(never)]
#[cfg(any(not(nv_rs_edu_guest), test))]
fn probe_gp104_fb_for_startup<F>(
    runtime: bool,
    chip_id: nv_rs_core::gpu::legacy_hal::chip::ChipId,
    probed_vram_present: bool,
    probe: F,
) -> Result<Option<crate::devinit_bringup::Gp104FramebufferFacts>, i32>
where
    F: FnOnce() -> Result<crate::devinit_bringup::Gp104FramebufferFacts, i32>,
{
    if runtime && chip_id == nv_rs_core::gpu::legacy_hal::chip::ChipId::Gp104 && probed_vram_present
    {
        probe().map(Some)
    } else {
        Ok(None)
    }
}

#[inline(never)]
#[cfg(any(not(nv_rs_edu_guest), test))]
fn probe_gp104_fb_or_restore_baselines<F>(
    lease: &GpuLease,
    pci: *mut core::ffi::c_void,
    runtime: bool,
    chip_id: nv_rs_core::gpu::legacy_hal::chip::ChipId,
    probed_vram_present: bool,
    guard: &mut LockedGpuRegisters,
    probe: F,
) -> Result<Option<crate::devinit_bringup::Gp104FramebufferFacts>, i32>
where
    F: FnOnce(&mut LockedGpuRegisters) -> Result<crate::devinit_bringup::Gp104FramebufferFacts, i32>,
{
    match probe_gp104_fb_for_startup(runtime, chip_id, probed_vram_present, || probe(guard)) {
        Ok(facts) => Ok(facts),
        Err(errno) => {
            restore_retained_refusal_baselines(lease, pci, guard);
            Err(errno)
        }
    }
}

#[inline(never)]
fn boot_maxwell_pascal_pre_gsp_inner(
    lease: &GpuLease,
    profile: &'static nv_rs_core::gpu::legacy_hal::chip::ChipProfile,
    level: u32,
    runtime: bool,
    gp100_baseline: Option<nv_rs_core::gpu::hbm_clock::HbmCoeff>,
) -> Result<(), i32> {
    use nv_rs_core::gpu::legacy_hal::{chip::ChipId, mmu_v2_pascal, pre_gsp_boot, MmioOp};

    // Kepler GK10x is recognized (admission, identity, classes, VRAM sizing),
    // but the 470.256.02 pre-GSP HAL (devinit, MMU/TLB, FIFO, GR/FECS/PMU/ACR
    // and firmware route) is not ported. Refuse before touching BAR0 or
    // requesting firmware, so a Kepler open is a pure -EOPNOTSUPP refusal.
    if profile.id.is_kepler() {
        let pci = lease.pci_token();
        if unsafe { nv_rs_hardware_inventory() } {
            // Read-only diagnostic: run the measured FBPA sizing arm end-to-end
            // and log lo/hi halves. A read failure must not change the refusal.
            let bytes = match unsafe { lease.lock_register_io() } {
                Ok(mut guard) => nv_rs_core::mmu::vram::read_vram_bytes_for_family(
                    nv_rs_core::gpu::chip_arch::ArchFamily::Kepler,
                    |reg| guard.read(reg).ok(),
                )
                .unwrap_or(0),
                Err(_) => 0,
            };
            unsafe {
                nv_rs_bringup_note(pci, NOTE_KEPLER_VRAM_LO, bytes as u32);
                nv_rs_bringup_note(pci, NOTE_KEPLER_VRAM_HI, (bytes >> 32) as u32);
            }
        }
        return Err(-95);
    }

    let pci = lease.pci_token();
    #[cfg(not(nv_rs_edu_guest))]
    let gm107_elcg_mode = if level != 0 && runtime && profile.id == ChipId::Gm107 {
        nv_rs_core::gpu::maxwell_elcg::ElcgMode::from_param(unsafe { nv_rs_gm107_elcg() })
            .ok_or(-22)?
    } else {
        nv_rs_core::gpu::maxwell_elcg::ElcgMode::Off
    };
    // SAFETY: `lease` keeps `pci` live for the duration of these C shim calls.
    unsafe {
        let _ = nv_rs_pci_bus_master(pci, true);
        open_trace_note(pci, 0x06);
        nv_rs_bringup_note(pci, NOTE_LEGACY_CHIP, profile.hal_index);
        nv_rs_bringup_note(pci, NOTE_LEGACY_STAGE, 1);
    }
    if level == 0 {
        return Err(-95);
    }
    #[cfg(not(nv_rs_edu_guest))]
    if runtime {
        let _api = unsafe { ApiGuard::acquire() };
        unsafe { crate::rmapi_node::check_pci_runtime_recovery(pci) }?;
    }
    // Load the Maxwell/Pascal pre-GSP firmware pack (gm20x.fw / gp100.fw / gp10x.fw) in
    // sleepable context before locking BAR0 register I/O.
    let legacy_fw = unsafe { LoadedPack::request_legacy(pci, profile.id) };
    #[cfg(not(nv_rs_edu_guest))]
    let gp104_runtime_fw = if runtime && pascal_pmu_i2c_chip(profile.id) {
        // SAFETY: called in sleepable first-open context with no register lock held and a valid `pci` token.
        Some(unsafe { LoadedPack::request_gp104_runtime(pci) })
    } else {
        None
    };
    match &legacy_fw {
        Ok(loaded) => {
            let count = loaded.pack().map(|p| p.len()).unwrap_or(0);
            unsafe { nv_rs_bringup_note(pci, NOTE_LEGACY_FW, count) };
        }
        Err(error) => {
            // The pack is the ACR/HS image. RM queries still run without it, so
            // the open continues; GSP firmware aborts because that image is the RM.
            let what = profile.id.missing_firmware_log();
            // SAFETY: the lease keeps `pci` alive, and `what` is a static C string.
            unsafe {
                nv_rs_bringup_note(pci, NOTE_LEGACY_FW, 0);
                nv_rs_legacy_fw_log(pci, what.as_ptr(), error.errno());
            }
        }
    }
    // The edu guest build has no runtime stop to unload the Falcons in, so it doesn't boot them.
    let gm107_netlist = if cfg!(not(nv_rs_edu_guest)) && runtime && profile.id == ChipId::Gm107 {
        prepare_gm107_netlist(&legacy_fw)
    } else {
        None
    };

    #[cfg(not(nv_rs_edu_guest))]
    if pascal_pmu_i2c_chip(profile.id) {
        if let Err(error) =
            crate::gp104_pmu_i2c::reconcile_recovery(lease, gp104_runtime_fw.as_ref())
        {
            restore_retained_refusal_baselines_unlocked(lease, pci);
            return Err(error);
        }
    }

    // The firmware of a GP100's signed graphics start (`gp100_signed_gr`) is requested here for the
    // same reason; a missing or damaged file fails the open. On a board nobody has tested it on, and
    // so far also with good files, the start goes on as without the parameter.
    #[cfg(not(nv_rs_edu_guest))]
    if runtime
        && profile.id == ChipId::Gp100
        && crate::gp100_signed_gr::enabled()
        && crate::gp100_signed_gr::board_tested(pci, lease.device()?)
    {
        let pack = legacy_fw.as_ref().map_err(|error| error.errno());
        // SAFETY: the lease keeps `pci` alive and no spinlock is held here.
        if let Err(error) = unsafe { crate::gp100_signed_gr::request(pci, pack) } {
            // As at the refusal without a memory size below: a memory clock or PCIe baseline that
            // an earlier session left changed must not stay so because every open fails here.
            restore_retained_refusal_baselines_unlocked(lease, pci);
            return Err(error);
        }
        crate::gp100_signed_gr::log_not_started(pci);
    }
    #[cfg(not(nv_rs_edu_guest))]
    let gm107_cg_mode = if profile.id == ChipId::Gm107 {
        nv_rs_core::gpu::gm107_clock_gating::Gm107CgMode::from_param(unsafe { nv_rs_gm107_cg() })
            .ok_or(-22)?
    } else {
        nv_rs_core::gpu::gm107_clock_gating::Gm107CgMode::Off
    };
    #[cfg(not(nv_rs_edu_guest))]
    let gm107_gddr5_profile = if profile.id == ChipId::Gm107 {
        nv_rs_core::gpu::gm107_gddr5_timings::Gm107Gddr5Profile::from_param(unsafe {
            nv_rs_gm107_gddr5_profile()
        })
        .ok_or(-22)?
    } else {
        nv_rs_core::gpu::gm107_gddr5_timings::Gm107Gddr5Profile::Stock
    };
    #[cfg(not(nv_rs_edu_guest))]
    if profile.id == ChipId::Gm107 {
        let early_pci_device = lease.device().unwrap_or(0);
        if gm107_gddr5_has_pending_candidate(pci, lease, early_pci_device) {
            // Replay any pending GDDR5 baseline in recovery-only (`Stock`) mode before
            // unrelated startup failures (VRAM/FECS/activation/ELCG) can bypass recovery.
            apply_gm107_gddr5_timings(
                pci,
                lease,
                early_pci_device,
                nv_rs_core::gpu::gm107_gddr5_timings::Gm107Gddr5Profile::Stock,
            )?;
        }
    }

    // SAFETY: sleepable first-open context with no register lock held.
    let mut guard = unsafe { lease.lock_register_io() }?;
    let gp100_baseline = if profile.id == ChipId::Gp100 && (!runtime || level == 0) {
        guard.refresh_gp100_hbm_baseline()?
    } else {
        gp100_baseline
    };

    // Opt-in cold POST of a never-started Tesla P100 (GP100) from its own VBIOS DEVINIT
    // on the PMU (module parameter `gp100_cold_post`, default off), before the VRAM-size
    // read below sees a cold card's `0x100ce0` at or below 512 MiB. Off: no call, no
    // register access, and a cold card is refused below (stock divergence SD-130).
    #[cfg(not(nv_rs_edu_guest))]
    if runtime
        && profile.id == nv_rs_core::gpu::legacy_hal::chip::ChipId::Gp100
        && unsafe { nv_rs_gp100_cold_post() }
    {
        if let Err(error) = crate::gp100_devinit::post_if_cold(&mut guard) {
            restore_retained_refusal_baselines(lease, pci, &mut guard);
            return Err(error);
        }
    }

    // 0. 3-tier VRAM sizing (Maxwell: per-FBPA CSTATUS sum of `_nv043986rm`/`_nv043987rm`,
    //    Pascal `0x100ce0` bitfield; stock uses `_nv041679rm` from GP102, GP100 takes `_nv043987rm`),
    //    NV_PMC_ENABLE (0x200) & NV_PTOP_DEVICE_INFO (0x22700, _nv028142rm) runlist discovery.
    let family = if profile.id.is_pascal() {
        nv_rs_core::gpu::chip_arch::ArchFamily::Pascal
    } else if profile.id.is_maxwell_gen1() {
        // GM107/GM108 (HAL 0x18/0x19) take `_nv043986rm`; `hal_index <= 1` never matched (#245).
        nv_rs_core::gpu::chip_arch::ArchFamily::Maxwell1
    } else {
        nv_rs_core::gpu::chip_arch::ArchFamily::Maxwell2
    };
    #[cfg(nv_rs_edu_guest)]
    let posted_vram = None;
    #[cfg(not(nv_rs_edu_guest))]
    let posted_vram = if runtime && pascal_cold_post_chip(profile.id) {
        // SAFETY: nv_rs_pascal_cold_post_unverified (gpu_owner.c) takes no arguments and only
        // returns a read-only (0400) module parameter that is fixed once the module is loaded.
        let allow_unverified = unsafe { nv_rs_pascal_cold_post_unverified() };
        match crate::devinit_bringup::gp104_runtime_vram(
            &mut guard,
            lease.device()?,
            allow_unverified,
            &legacy_fw,
        ) {
            Ok(vram) => vram,
            Err(error) => {
                restore_retained_refusal_baselines(lease, pci, &mut guard);
                return Err(error);
            }
        }
    } else {
        None
    };
    let probed_vram_bytes = posted_vram.or_else(|| {
        // Devinit sets up the memory of a P100. While `0x2240c` does not say that it ran, a size
        // in `0x100ce0` is no reason to use that memory.
        if profile.id == ChipId::Gp100 {
            return nv_rs_core::gpu::vbios_devinit::gp104_posted_vram_bytes(&mut guard);
        }
        nv_rs_core::mmu::vram::read_vram_bytes_for_family(family, |reg| guard.read(reg).ok())
    });
    // Capacity admission precedes every dependent hardware setup (PCIe and HBM
    // restore/tune below): a cold GP100 with no physical probe fails here with
    // -5 before any NEW obligation is created. Pre-existing retained state is
    // not orphaned: a pending HBM/GDDR5X baseline stays owned by the lease and
    // is retried on the next open, and the wrapper-owned flush page is retired
    // or retained by its own path - this early return does not claim complete
    // initial hardware quiescence. The configured vram_limit_mb clamp is
    // applied after admission, so a probed board with a small administrative
    // limit stays admitted and is clamped, never rejected.
    let pci_device = lease.device()?;
    let vram_bytes = match nv_rs_core::mmu::vram::legacy_runtime_capacity(
        profile.id,
        pci_device,
        probed_vram_bytes,
        effective_vram_limit_mb(pci),
        runtime,
    ) {
        // `None` only in diagnostic bring-up (`runtime_engines=0`), which publishes no memory.
        Ok(size) => size,
        Err(errno) => {
            // No NEW obligation exists yet, but a retained HBM, GDDR5X, or PCIe
            // baseline from an earlier session still belongs to this board:
            // attempt its restore so repeated failed opens cannot leave it
            // dangling. Tuning and initialization stay refused.
            restore_retained_refusal_baselines(lease, pci, &mut guard);
            let raw = guard
                .read(nv_rs_core::mmu::vram::LOCAL_MEMORY_RANGE)
                .unwrap_or(u32::MAX);
            // SAFETY: `pci` is the live token of `lease`, the text is static and NUL-terminated, and
            // the options are read-only module parameters.
            unsafe {
                let cold_post_option =
                    if profile.id == nv_rs_core::gpu::legacy_hal::chip::ChipId::Gp100 {
                        nv_rs_gp100_cold_post()
                    } else {
                        nv_rs_pascal_cold_post_unverified()
                    };
                let what = nv_rs_core::mmu::vram::no_vram_size_log(
                    profile.id,
                    pci_device,
                    cold_post_option,
                );
                nv_rs_bringup_note(pci, NOTE_LEGACY_NO_VRAM, raw);
                nv_rs_legacy_fw_log(pci, what.as_ptr(), errno);
            }
            return Err(errno);
        }
    };
    // USERD-BAR1 eligibility keeps the base semantics for every legacy chip
    // (physically probed and clamped to at least 256 MiB); it is deliberately
    // independent of the GP100 admission gate above.
    // USERD eligibility uses the base pre-promotion computation: the
    // probed value (or the absent-probe fallback) clamped by the limit.
    // A small measured probe must NOT be promoted by the RM fallback when
    // deciding whether USERD BAR1 setup may run.
    let eligible_bytes = nv_rs_core::mmu::vram::clamp_vram_bytes(
        probed_vram_bytes.unwrap_or(16 * 1024 * 1024 * 1024),
        effective_vram_limit_mb(pci),
    );
    let userd_eligible =
        nv_rs_core::mmu::vram::legacy_userd_eligible(probed_vram_bytes.is_some(), eligible_bytes);
    #[cfg(not(nv_rs_edu_guest))]
    let gp104_fb = probe_gp104_fb_or_restore_baselines(
        lease,
        pci,
        runtime,
        profile.id,
        probed_vram_bytes.is_some(),
        &mut guard,
        crate::devinit_bringup::gp104_framebuffer_facts,
    )?;
    run_legacy_pcie_gen_or_restore_memory_baselines(lease, pci, profile.id, &mut guard)?;
    // Opt-in GP100 (Tesla P100 / CMP 100-100) HBM2 clock override (default 0=stock, #1 #170).
    // Any pending baseline from an earlier failed restore or unverified tune lives in `KernelGpu`
    // (outliving this call) and MUST be restored before any new tuning or ACR/FECS bring-up.
    if profile.id == nv_rs_core::gpu::legacy_hal::chip::ChipId::Gp100 {
        if let Some(pending) = gp100_baseline {
            if restore_gp100_hbm_baseline(pci, &mut guard, pending) {
                lease.clear_gp100_hbm_baseline();
            } else {
                return Err(-5);
            }
        }
        if guard.reserve_gp100_hbm_slot() {
            match apply_opt_in_gp100_hbm(pci, &mut guard) {
                Gp100HbmTuneOutcome::Unchanged => {
                    lease.release_unused_gp100_hbm_slot();
                }
                Gp100HbmTuneOutcome::Tuned { baseline } => {
                    lease.record_gp100_hbm_baseline(baseline);
                }
                Gp100HbmTuneOutcome::FailedUnverified { baseline } => {
                    lease.record_gp100_hbm_baseline(baseline);
                    if restore_gp100_hbm_baseline(pci, &mut guard, baseline) {
                        lease.clear_gp100_hbm_baseline();
                    }
                    return Err(-5);
                }
            }
        }
    }
    // Opt-in Pascal GP102/GP104 GDDR5X runtime memory-timing tightening (#171).
    // Any pending baseline from an earlier failed restore or failed rollback lives in
    // `RETAINED_GDDR5X_BASELINES` (outliving this call) and MUST be restored before any
    // new tuning or ACR/FECS bring-up.
    if profile.id.is_pascal() {
        run_pascal_gddr5x_startup_stage(lease, pci, &mut guard)?;
    }

    // What ACR answered, or `None` when it did not run.
    let mut acr: Option<Result<u32, i32>> = None;
    let mut fault_intr_on = false;
    let init_res: Result<(u64, bool), i32> = (|| {
        let _pmc_enable = guard.read(0x0000_0200).unwrap_or(0);
        let _ptop = pre_gsp_boot::parse_ptop_device_info(|reg| guard.read(reg).ok());
        // CE0 serves runlist 4 and CE2 shares runlist 0 with GR0 on the GTX 750 Ti, the Quadro
        // K1200, the Tesla M10, the GTX 850M and the Quadro M2000M.
        if runtime
            && profile.id == ChipId::Gm107
            && matches!(pci_device, 0x1380 | 0x1391 | 0x13b0 | 0x13bc | 0x13bd)
        {
            mc_load::enable_gm107_copy_engines(&mut McRegisters(&mut guard))
                .map_err(status_errno)?;
        }
        // GM10x (GM107/GM108) lacks GM20x's per-VAS big-page bit (0x100c80 bit 11) and
        // selects 128 KiB big pages globally at init (`_nv045759rm`, #1337): clear `0x100c80`
        // bit 0 and set broadcast LTC `0x17e264` bit 1 before any page directory is bound.
        if runtime && profile.id.is_maxwell_gen1() {
            nv_rs_core::gpu::legacy_hal::mmu_v1::init_gm10x_big_page_128k(
                profile.id,
                &mut McRegisters(&mut guard),
            )
            .map_err(status_errno)?;
        }
        // 1. ACR bootstrap plan (`_nv016915rm` GM10X unsupported, `_nv016827rm` GM20X PMU,
        //    `_nv016828rm` GP100 PMU, `_nv016888rm` GP102..GP108 SEC2) + WPR1 bounds query
        //    + live HS Falcon ACR execution when the extracted firmware pack is installed.
        match pre_gsp_boot::acr_bootstrap_plan(profile.id) {
            Ok(plan) => {
                unsafe { nv_rs_bringup_note(pci, NOTE_LEGACY_ACR, plan.falcon_base) };
                let wpr_ops = pre_gsp_boot::encode_wpr_query_mmio();
                let _ = exec_legacy_mmio_ops(&mut guard, &wpr_ops)?;
                if let Ok(loaded) = &legacy_fw {
                    if let Ok(pack) = loaded.pack() {
                        let result = run_legacy_acr_hs_falcon(
                            &mut guard,
                            &pack,
                            profile.id,
                            plan.falcon_base,
                        );
                        if let Ok(mb0) = result {
                            unsafe { nv_rs_bringup_note(pci, NOTE_LEGACY_ACR_MB0, mb0) };
                        }
                        acr = Some(result);
                    }
                }
            }
            Err(_) => {
                // GM107/GM108: ACR not supported (`0x56`), proceed cleanly without ACR.
                unsafe { nv_rs_bringup_note(pci, NOTE_LEGACY_ACR, 0) };
            }
        }

        // 2. PMU PRI engine reset (`_nv052252rm` on GP102..GP108: `0x10a3c0` + 10 readbacks).
        if profile.pmu_pri_reset {
            let mut pmu_ops = [MmioOp::Read32 { reg: 0 }; 11];
            if let Ok(n) = pre_gsp_boot::pmu_pri_reset_mmio(profile.id, false, &mut pmu_ops) {
                let _ = exec_legacy_mmio_ops(&mut guard, &pmu_ops[..n])?;
            }
        }

        // 3. Pascal `0xb069` single-queue replayable fault interrupt (`_nv040696rm`: `0x160 = 0x200`).
        if profile.id.is_pascal() {
            if let Ok(op) =
                mmu_v2_pascal::fault_intr_mmio(mmu_v2_pascal::PASCAL_FAULT_QUEUE_REPLAYABLE, true)
            {
                fault_intr_on = true;
                let _ = exec_legacy_mmio_ops(&mut guard, &[op])?;
            }
        }

        // 4. GM107 non-secure FECS/GPCCS netlist boot (`0x1147e08` in `gm20x.fw`, `_nv032796rm`)
        //    or FECS golden context size discovery (`FECS_METHOD_DISCOVER_IMAGE_SIZE = 0x10`).
        //    If netlist boot fails and cleanup confirms a quiescent GR state, fall through
        //    to the legacy discovery path below so init is no worse than master.
        let netlist_ctx_size = if let Some(netlist) = gm107_netlist.as_ref() {
            boot_gm107_netlist_fecs(pci, &mut guard, netlist)?
        } else {
            None
        };
        let main_ctx_size = if let Some(sz) = netlist_ctx_size {
            sz
        } else {
            pre_gsp_boot::discover_fecs_ctx_size(|ops| exec_legacy_mmio_ops(&mut guard, ops))?
        };
        unsafe {
            nv_rs_bringup_note(pci, NOTE_LEGACY_FECS_SZ, main_ctx_size as u32);
            nv_rs_bringup_note(pci, NOTE_LEGACY_STAGE, 2);
        }
        Ok((main_ctx_size, netlist_ctx_size.is_some()))
    })();
    let (main_ctx_size, gm107_netlist_booted) = match init_res {
        Ok(pair) => pair,
        Err(err) => {
            restore_retained_memory_baselines(lease, pci, &mut guard, false);
            // A diagnostic start (`bringup=`) leaves the interrupt on however it ends.
            if runtime && fault_intr_on {
                mask_pascal_fault_intr(&mut guard);
            }
            return Err(err);
        }
    };

    // Nothing after this point starts FECS, so a FECS that does not run now means no CUDA for this
    // whole runtime. GP100 has its own line below.
    if runtime && profile.id.no_compute_log().is_none() {
        let cpuctl = guard
            .read(pre_gsp_boot::NV_PGRAPH_PRI_FECS_CPUCTL)
            .unwrap_or(u32::MAX);
        if pre_gsp_boot::fecs_is_stopped(cpuctl) {
            let (acr_state, acr_mailbox) = match acr {
                None => (1, 0),
                Some(Ok(mailbox)) => (0, mailbox),
                Some(Err(err)) => (err, 0),
            };
            // SAFETY: `pci` is the live token of `lease`; the callee only prints one line.
            unsafe { nv_rs_legacy_no_compute_log(pci, cpuctl, acr_state, acr_mailbox) };
        }
    }

    drop(guard);

    #[cfg(nv_rs_edu_guest)]
    let _ = (vram_bytes, userd_eligible, main_ctx_size, gm107_netlist_booted);

    #[cfg(not(nv_rs_edu_guest))]
    if runtime {
        let vram_bytes = vram_bytes.ok_or(-5)?;
        unsafe extern "C" {
            fn nv_rs_pci_is_removed(pci: *mut core::ffi::c_void) -> bool;
        }
        // SAFETY: `lease` keeps `pci` live. ApiGuard holds the RM API lock for activation,
        // initial telemetry and retirement. Parked ticks use the non-blocking node lock.
        unsafe {
            // Register and publish a storm-guarded cold PCI IRQ owner for Pascal
            // (`GP100`..`GP108` share `NV_PMC_INTR_EN_{SET,CLEAR}_0` `0x160`/`0x180`
            // and `XVE_EOI` `0x88704` with GV100) before `activate_legacy_runtime()`
            // runs. `ColdRegistration::register_with_slot` verifies all PMC enable
            // banks (including `PMC_BIT_HUB`) are masked before Linux registers the
            // vector; `PMC_BIT_HUB` stays masked until HUB interrupt servicing is
            // wired and tested so no unserviced hardware source can fire on shared
            // INTx or remain armed across quiesce. `LiveEngine::activate_legacy`
            // immediately binds and arms the storm-guarded `PFIFO | PGRAPH` servicer
            // (scheduling a bounded delayed retry on transient failure). Declared
            // before `_api` so teardown runs `deactivate_runtime` -> drop `_api` ->
            // clear `COLD_IRQ_HANDLE` -> `nv_rs_irq_close_notify`.
            let _pascal_irq = if profile.id.is_pascal() {
                // Reserve the deferred-close slot OUTSIDE `LockedGpuRegisters` so any
                // table-full reclamation runs without violating the register-lock order.
                let reserved_slot = crate::irq::reserve_deferred_close_slot(pci);
                match lease.lock_register_io() {
                    Ok(mut g) => {
                        let reg_res = match reserved_slot {
                            Ok(slot) => ColdRegistration::register_with_slot(&mut g, slot),
                            Err(err) => Err(err),
                        };
                        match reg_res {
                            Ok(irq) => {
                                drop(g);
                                Some(PublishedColdIrq::new(pci, irq))
                            }
                            Err(err) => {
                                nv_rs_bringup_note(pci, NOTE_LEGACY_IRQ_FAIL, err as u32);
                                // Verify ALL PMC interrupt enable banks (bank 0 including
                                // PFIFO/PGRAPH/HUB AND bank 1) are masked before entering
                                // degraded polled-only fallback without a cold IRQ owner.
                                if let Err(mask_status) =
                                    nv_rs_core::gpu::gv100_irq_service::StormGuardedServicer::mask_all(
                                        &mut g,
                                    )
                                {
                                    // Cannot confirm all PMC interrupt banks are masked: fail
                                    // closed instead of entering degraded polled-only mode.
                                    restore_retained_memory_baselines(lease, pci, &mut g, false);
                                    drop(g);
                                    return Err(if mask_status == NvStatus(0xf) {
                                        -19
                                    } else {
                                        status_errno(mask_status)
                                    });
                                }
                                // Degraded polled-only fallback: `NOTE_LEGACY_IRQ_FAIL` is recorded,
                                // all PMC enable banks (`0x140 == 0 && 0x144 == 0`) are verified
                                // masked so no unowned interrupt can fire, no cold IRQ owner is
                                // published, and activation continues with polled PFIFO/PGRAPH
                                // servicing (`0x2080_1702` / deferred poll).
                                drop(g);
                                None
                            }
                        }
                    }
                    Err(err) => {
                        // Cannot lock register IO to confirm Pascal's replayable-fault
                        // interrupt is masked: fail closed instead of activating runtime.
                        // Because register IO is unavailable here (e.g. `-ENODEV` on device
                        // removal), any opt-in HBM/GDDR5X tuning baseline cannot be restored
                        // on this open and remains retained in `lease` /
                        // `RETAINED_GDDR5X_BASELINES` so the next open retries restoration
                        // before applying any new tuning.
                        nv_rs_bringup_note(pci, NOTE_LEGACY_IRQ_FAIL, err as u32);
                        return Err(err);
                    }
                }
            } else {
                None
            };
            // `nv_rs_runtime_park_wait` drops the RM API lock while parked and takes it
            // again at stop, so the caller must own it across activate, park and
            // deactivate, as the GV100 path (`ApiGuard`) and `ga10x::open` do. Without
            // it this thread exits holding the lock and the next remove deadlocks.
            let defer_gp104_irq_arm = profile.id == ChipId::Gp104
                && gp104_runtime_fw.as_ref().is_some_and(Result::is_ok);
            let _api = ApiGuard::acquire();
            if let Err(failure) = crate::rmapi_node::activate_legacy_runtime(
                pci,
                profile,
                main_ctx_size,
                vram_bytes,
                nv_rs_core::mmu::vram::legacy_board_vram_window(
                    profile.id,
                    pci_device,
                    probed_vram_bytes,
                    vram_bytes,
                ),
                userd_eligible,
                gp104_fb,
                defer_gp104_irq_arm,
            ) {
                // The runtime stop below never runs, so take back here what this start changed,
                // in the same order.
                if profile.id.is_pascal()
                    && let Ok(mut guard) = lease.lock_register_io()
                {
                    restore_retained_memory_baselines(lease, pci, &mut guard, false);
                    mask_pascal_fault_intr(&mut guard);
                }
                // The activation error is the one to return; an unload that failed or was skipped is
                // in the log.
                let _ = unload_gm107_netlist_fecs(
                    lease,
                    pci,
                    gm107_netlist_booted,
                    failure.retirement.is_ok(),
                );
                return Err(failure.error);
            }
            let (mut legacy_ina3221, power_topology) = crate::rmapi_node::legacy_power_tables(pci);
            let mut pmu_i2c_err: Option<i32> = None;
            let mut pmu_i2c = match (legacy_ina3221, gp104_runtime_fw.as_ref()) {
                (Some(_), Some(fw)) => {
                    let mut retired_pages =
                        crate::kernel_vec::AutoKernelVec(crate::kernel_vec::KernelVec::<u64>::new());
                    let mut reserved_ranges = crate::kernel_vec::AutoKernelVec(
                        crate::kernel_vec::KernelVec::<nv_rs_core::gpu::pmu_i2c::ReservedRange>::new(),
                    );
                    let constraints_ok = crate::rmapi_node::legacy_pmu_i2c_carve_constraints(
                        pci,
                        &mut retired_pages.0,
                        &mut reserved_ranges.0,
                    );
                    let res = crate::gp104_pmu_i2c::Session::start(
                        lease,
                        fw,
                        probed_vram_bytes,
                        vram_bytes,
                        constraints_ok.then_some(retired_pages.0.as_slice()),
                        reserved_ranges.0.as_slice(),
                    );
                    match res {
                        Ok(session) => Some(session),
                        Err(crate::gp104_pmu_i2c::StartError::Clean(_)) => None,
                        Err(crate::gp104_pmu_i2c::StartError::Unresolved(err)) => {
                            pmu_i2c_err = Some(err);
                            None
                        }
                    }
                }
                _ => None,
            };
            let mut park_err: Option<i32> = pmu_i2c_err;
            // GP104 leaves PGRAPH/FECS gated until `gp104_pmu_i2c::Session::start` finishes;
            // arming earlier causes repeated `NOTE_IRQ_STORM(-5)` retries against PRI-faulting
            // `PGRAPH_INTR`. Skip arming if `Session::start` returned an unresolved error, or if
            // `NV_PMC_ENABLE_PGRAPH` is still clear (e.g. `StartError::Clean` rolled back PGRAPH
            // or `Session::start` did not run).
            // Deliberate divergence from stock's activation-time arm order (stock divergence SD-5255).
            #[cfg(not(nv_rs_edu_guest))]
            if defer_gp104_irq_arm {
                if park_err.is_some() {
                    crate::rmapi_node::arm_legacy_pgraph_irq(pci, false);
                } else {
                    use nv_rs_core::gpu::legacy_hal::pre_gsp_boot::{
                        NV_PMC_ENABLE, NV_PMC_ENABLE_PGRAPH,
                    };
                    let pgraph_enabled = lease
                        .lock_register_io()
                        .ok()
                        .and_then(|mut g| g.read(NV_PMC_ENABLE).ok())
                        .is_some_and(|v| {
                            nv_rs_core::gpu::legacy_hal::readable_u32(v)
                                && (v & NV_PMC_ENABLE_PGRAPH) != 0
                        });
                    if pgraph_enabled {
                        crate::rmapi_node::arm_legacy_pgraph_irq(pci, true);
                    } else {
                        nv_rs_bringup_note(
                            pci,
                            crate::rmapi_node::NOTE_PGRAPH_ARM_SKIPPED,
                            crate::rmapi_node::PGRAPH_ARM_SKIP_PGRAPH_GATED,
                        );
                    }
                }
            }
            let pascal_ecc_mask = if profile.id.is_pascal() {
                crate::rmapi_node::gpu_ecc_partition_mask(pci)
            } else {
                0
            };
            #[cfg(not(nv_rs_edu_guest))]
            let mut gp102_events_started = false;
            if park_err.is_none() {
                #[cfg(not(nv_rs_edu_guest))]
                let energy_gpu_id = nv_rs_pci_gpu_id(pci);
                #[cfg(not(nv_rs_edu_guest))]
                let energy_start_ns = crate::clock::LinuxClock.monotonic_ns();
                #[cfg(not(nv_rs_edu_guest))]
                // Integrated energy resets to 0 on a new runtime worker (stock divergence SD-3278).
                crate::rmapi_node::reset_live_energy_mj(energy_gpu_id);
                // The counter measures the GPU core. This is the power of the board only if the VBIOS has a
                // channel for it; without one (laptops) stock shows no power.
                #[cfg(not(nv_rs_edu_guest))]
                let mut ba_power = if legacy_ina3221.is_none()
                    && profile.id == ChipId::Gm107
                    && power_topology.is_some_and(|t| {
                        t.with_table(|t| t.is_some_and(|t| t.power_channel().is_some()))
                    }) {
                    start_ba_power(lease)
                } else {
                    None
                };
                let init_power_mw = poll_and_publish_board_power(
                    lease,
                    profile.id,
                    pmu_i2c.as_mut(),
                    &mut legacy_ina3221,
                    power_topology.as_ref(),
                    ba_power.as_mut().map(BaPowerMeter::get_mut),
                    true,
                )
                .flatten();
                #[cfg(not(nv_rs_edu_guest))]
                let mut energy = nv_rs_core::gpu::thermal_power::EnergyAccumulator::new(
                    energy_start_ns,
                    init_power_mw,
                );
                if pascal_ecc_mask != 0 {
                    poll_and_publish_legacy_fbpa_ecc(lease, pci, pascal_ecc_mask);
                }
                nv_rs_bringup_note(pci, NOTE_LEGACY_STAGE, 3);
                #[cfg(not(nv_rs_edu_guest))]
                let gp104_mclk_start = if profile.id == ChipId::Gp104 {
                    gp104_mclk_check_start(pci, lease)
                } else {
                    None
                };
                if let Some(what) = profile.id.no_compute_log() {
                    nv_rs_legacy_fw_log(pci, what.as_ptr(), -95);
                }
                #[cfg(not(nv_rs_edu_guest))]
                if profile.id == nv_rs_core::gpu::legacy_hal::chip::ChipId::Gp102 {
                    crate::gp102_events::start(pci, &mut |op| {
                        // SAFETY: `_api` holds `nv_rs_rm_api_lock` and no other locks are held here.
                        crate::rmapi_node::with_rmapi_node_lock_from_api(op);
                    });
                    gp102_events_started = true;
                }
                #[cfg(not(nv_rs_edu_guest))]
                if profile.id == ChipId::Gp100 {
                    // GP100 runtime interrupts (`gp100_events`): take an MSI vector of the GPU's
                    // own so non-stall engine interrupts become the RM events libcuda waits on.
                    crate::gp100_events::start(pci);
                }
                #[cfg(not(nv_rs_edu_guest))]
                {
                    let now_ns = crate::clock::LinuxClock.monotonic_ns();
                    crate::rmapi_node::add_live_energy_mj(
                        energy_gpu_id,
                        energy.record_startup_interval(now_ns),
                    );
                }
                #[cfg(not(nv_rs_edu_guest))]
                let (gm107_elcg_saved, gm107_elcg_err) = if profile.id == ChipId::Gm107 {
                    match apply_gm107_elcg(pci, lease, pci_device, gm107_elcg_mode) {
                        Ok(saved) => (saved, None),
                        Err(err) => (None, Some(err)),
                    }
                } else {
                    (None, None)
                };
                #[cfg(nv_rs_edu_guest)]
                let gm107_elcg_err: Option<i32> = None;
                #[cfg(not(nv_rs_edu_guest))]
                let (gm107_cg_saved, gm107_cg_err) = if profile.id == ChipId::Gm107 {
                    let effective_cg_mode = if gm107_elcg_err.is_some() {
                        nv_rs_core::gpu::gm107_clock_gating::Gm107CgMode::Off
                    } else {
                        gm107_cg_mode
                    };
                    match apply_gm107_cg(pci, lease, pci_device, effective_cg_mode) {
                        Ok(saved) => (saved, None),
                        Err(err) => (None, Some(err)),
                    }
                } else {
                    (None, None)
                };
                #[cfg(nv_rs_edu_guest)]
                let gm107_cg_err: Option<i32> = None;
                #[cfg(not(nv_rs_edu_guest))]
                let (gm107_gddr5_saved, gm107_gddr5_err) = if profile.id == ChipId::Gm107 {
                    let effective_gddr5_profile =
                        if gm107_elcg_err.is_some() || gm107_cg_err.is_some() {
                            nv_rs_core::gpu::gm107_gddr5_timings::Gm107Gddr5Profile::Stock
                        } else {
                            gm107_gddr5_profile
                        };
                    match apply_gm107_gddr5_timings(
                        pci,
                        lease,
                        pci_device,
                        effective_gddr5_profile,
                    ) {
                        Ok(saved) => (saved, None),
                        Err(err) => (None, Some(err)),
                    }
                } else {
                    (None, None)
                };
                #[cfg(nv_rs_edu_guest)]
                let gm107_gddr5_err: Option<i32> = None;
                // The controller starts only with the GP104 PMU session up (its start leaves
                // PGRAPH running, which the load signal reads); an earlier unfinished restore is
                // finished either way.
                #[cfg(not(nv_rs_edu_guest))]
                let mut p4_clock = P4ClockSlot::start(lease, profile.id, pmu_i2c.is_some());
                if let Some(err) = gm107_elcg_err.or(gm107_cg_err).or(gm107_gddr5_err) {
                    park_err = Some(err);
                } else {
                    loop {
                        match nv_rs_runtime_park_wait(pci) {
                            0 => break,
                            1 => {
                                // GM107: reset PGRAPH and start its Falcons again from the netlist of
                                // the start. The golden image in VRAM stays valid. Stock divergence SD-5450.
                                let rc = match gm107_netlist.as_ref().filter(|_| gm107_netlist_booted) {
                                    Some(netlist) => lease.lock_register_io().and_then(|mut guard| {
                                        boot_gm107_netlist_fecs(pci, &mut guard, netlist)?.map(|_| ()).ok_or(-5)
                                    }),
                                    None => Err(-95),
                                };
                                nv_rs_runtime_gr_reset_complete(pci, rc.err().unwrap_or(0));
                                crate::rmapi_engine::notify_gr_reset_complete(pci);
                            }
                            2 => {
                                if let Some(_power_mw) = poll_and_publish_board_power(
                                    lease,
                                    profile.id,
                                    pmu_i2c.as_mut(),
                                    &mut legacy_ina3221,
                                    power_topology.as_ref(),
                                    ba_power.as_mut().map(BaPowerMeter::get_mut),
                                    false,
                                ) {
                                    #[cfg(not(nv_rs_edu_guest))]
                                    {
                                        // Integrate board energy from worker power readings
                                        // (stock divergence SD-3278).
                                        let now_ns = crate::clock::LinuxClock.monotonic_ns();
                                        crate::rmapi_node::add_live_energy_mj(
                                            energy_gpu_id,
                                            energy.record(now_ns, _power_mw),
                                        );
                                    }
                                }
                                if pascal_ecc_mask != 0 {
                                    poll_and_publish_legacy_fbpa_ecc(lease, pci, pascal_ecc_mask);
                                }
                                #[cfg(not(nv_rs_edu_guest))]
                                if gp102_events_started {
                                    crate::gp102_events::recheck_parked_stall(pci);
                                }
                                #[cfg(not(nv_rs_edu_guest))]
                                p4_clock.tick(lease);
                            }
                            3 => nv_rs_runtime_hshub_complete(pci, -95),
                            rc => {
                                if rc < 0 {
                                    park_err = Some(rc);
                                }
                                break;
                            }
                        }
                    }
                }
                // The clocks go back to the VBIOS's before the PMU session stops.
                #[cfg(not(nv_rs_edu_guest))]
                if let Err(err) = p4_clock.stop(lease) {
                    park_err = park_err.or(Some(err));
                }
                #[cfg(not(nv_rs_edu_guest))]
                if let Some(meter) = &ba_power {
                    stop_ba_power(lease, meter.get());
                }
                #[cfg(not(nv_rs_edu_guest))]
                if let Some(start) = gp104_mclk_start.as_ref() {
                    gp104_mclk_check_end(pci, lease, start);
                }
                #[cfg(not(nv_rs_edu_guest))]
                if let Some((snap, slot_idx)) = gm107_gddr5_saved {
                    if let Err(err) = restore_gm107_gddr5_timings(pci, lease, &snap, slot_idx) {
                        park_err = park_err.or(Some(err));
                    }
                }
                #[cfg(not(nv_rs_edu_guest))]
                if let Some((saved, saved_len, slot_idx)) = gm107_cg_saved {
                    if let Err(err) = restore_gm107_cg(pci, lease, saved, saved_len, slot_idx) {
                        park_err = park_err.or(Some(err));
                    }
                }
                #[cfg(not(nv_rs_edu_guest))]
                if let Some(slot_idx) = gm107_elcg_saved {
                    if let Err(err) = restore_gm107_elcg(pci, lease, slot_idx) {
                        park_err = park_err.or(Some(err));
                    }
                }
            }
            #[cfg(not(nv_rs_edu_guest))]
            let events_stop_err = if gp102_events_started {
                let abandoned = nv_rs_pci_is_removed(pci);
                crate::gp102_events::stop(pci, abandoned, &mut |op| {
                    // SAFETY: `_api` holds `nv_rs_rm_api_lock` and no other locks are held here.
                    crate::rmapi_node::with_rmapi_node_lock_from_api(op);
                })
                .err()
            } else {
                None
            };
            let stop_err = if let Some(session) = pmu_i2c.take() {
                let pack_ref = gp104_runtime_fw
                    .as_ref()
                    .and_then(|r| r.as_ref().ok())
                    .and_then(|l| l.pack().ok());
                session.stop(lease, pack_ref.as_ref()).err()
            } else {
                None
            };
            #[cfg(not(nv_rs_edu_guest))]
            let stop_err = events_stop_err.or(stop_err);
            // Invalidate live power and volatile ECC telemetry on legacy runtime retirement so a
            // stopped producer never leaves stale readings or baselines in RMAPI GPU facts.
            crate::rmapi_node::update_live_telemetry(pci, 0, None, None, None, true);
            #[cfg(not(nv_rs_edu_guest))]
            crate::rmapi_node::reset_live_energy_mj(nv_rs_pci_gpu_id(pci));
            if pascal_ecc_mask != 0 {
                crate::rmapi_node::clear_live_ecc(pci);
            }
            let mut restore_err: Option<i32> = None;
            if profile.id.is_pascal() {
                match lease.lock_register_io() {
                    Ok(mut g) => {
                        if let Some(base) = lease.gp100_hbm_baseline() {
                            if restore_gp100_hbm_baseline(pci, &mut g, base) {
                                lease.clear_gp100_hbm_baseline();
                            } else {
                                restore_err = Some(-5);
                            }
                        }
                        match lookup_retained_gddr5x_baseline(lease, pci) {
                            RetainedGddr5xLookup::Verified(snap) => {
                                if nv_rs_core::gpu::gddr5x_timings::restore_baseline(&mut g, &snap)
                                    .is_ok()
                                {
                                    clear_retained_gddr5x_baseline(lease, pci);
                                } else if restore_err.is_none() {
                                    restore_err = Some(-5);
                                }
                            }
                            RetainedGddr5xLookup::UnresolvedIdentity => {
                                if restore_err.is_none() {
                                    restore_err = Some(-5);
                                }
                            }
                            RetainedGddr5xLookup::None => {}
                        }
                        mask_pascal_fault_intr(&mut g);
                    }
                    Err(err) => {
                        if lease.gp100_hbm_baseline().is_some() {
                            nv_rs_bringup_note(pci, NOTE_LEGACY_HBM_LOCK_FAIL, err as u32);
                            restore_err = Some(err);
                        }
                        if !matches!(
                            lookup_retained_gddr5x_baseline(lease, pci),
                            RetainedGddr5xLookup::None
                        ) && restore_err.is_none()
                        {
                            restore_err = Some(err);
                        }
                    }
                }
            }
            #[cfg(not(nv_rs_edu_guest))]
            if profile.id == ChipId::Gp100 {
                crate::gp100_events::stop(pci);
            }
            let retired = crate::rmapi_node::deactivate_runtime(pci);
            // Only reset PGRAPH to unload the netlist Falcons after RMAPI confirms engines
            // retired; otherwise leave active work undisturbed as master does.
            if let Err(err) =
                unload_gm107_netlist_fecs(lease, pci, gm107_netlist_booted, retired.is_ok())
            {
                restore_err = restore_err.or(Some(err));
            }
            return stop_err.or(restore_err).or(park_err).map_or(retired, Err);
        }
    }

    let mut restore_err: Option<i32> = None;
    let has_gp100_hbm = lease.gp100_hbm_baseline().is_some();
    let gddr5x_state = lookup_retained_gddr5x_baseline(lease, pci);
    if matches!(gddr5x_state, RetainedGddr5xLookup::UnresolvedIdentity) {
        restore_err = Some(-5);
    }
    let has_verified_gddr5x = matches!(gddr5x_state, RetainedGddr5xLookup::Verified(_));
    if has_gp100_hbm || has_verified_gddr5x {
        match unsafe { lease.lock_register_io() } {
            Ok(mut g) => {
                if let Some(base) = lease.gp100_hbm_baseline() {
                    if restore_gp100_hbm_baseline(pci, &mut g, base) {
                        lease.clear_gp100_hbm_baseline();
                    } else {
                        restore_err = Some(-5);
                    }
                }
                if let RetainedGddr5xLookup::Verified(snap) =
                    lookup_retained_gddr5x_baseline(lease, pci)
                {
                    if nv_rs_core::gpu::gddr5x_timings::restore_baseline(&mut g, &snap).is_ok() {
                        clear_retained_gddr5x_baseline(lease, pci);
                    } else if restore_err.is_none() {
                        restore_err = Some(-5);
                    }
                }
            }
            Err(err) => {
                if has_gp100_hbm {
                    unsafe { nv_rs_bringup_note(pci, NOTE_LEGACY_HBM_LOCK_FAIL, err as u32) };
                }
                if restore_err.is_none() {
                    restore_err = Some(err);
                }
            }
        }
    }

    if let Some(err) = restore_err {
        Err(err)
    } else if runtime {
        Ok(())
    } else {
        Err(-95)
    }
}

/// Resolves the effective opt-in downward VRAM ceiling (MiB) for `pci`, honoring
/// per-BDF `vram_limit_mb_map` overrides over the global `vram_limit_mb` (#174).
/// Kept `#[inline(never)]` so the 256-byte map buffer stays out of caller frames.
#[inline(never)]
pub(crate) fn effective_vram_limit_mb(pci: *mut core::ffi::c_void) -> u32 {
    let global = unsafe { nv_rs_vram_limit_mb() };
    let mut map_buf = core::mem::MaybeUninit::<[u8; 256]>::uninit();
    let map_len =
        unsafe { nv_rs_vram_limit_mb_map_copy(map_buf.as_mut_ptr().cast::<u8>(), 256) }.min(256);
    if map_len == 0 {
        return global;
    }
    let mut dom = 0u16;
    let mut bus = 0u8;
    let mut dev = 0u8;
    let mut func = 0u8;
    if unsafe { nv_rs_pci_bdf(pci, &mut dom, &mut bus, &mut dev, &mut func) } {
        let slice = unsafe { core::slice::from_raw_parts(map_buf.as_ptr().cast::<u8>(), map_len) };
        nv_rs_core::mmu::vram::effective_vram_limit_mb_for_bdf(global, slice, dom, bus, dev, func)
    } else {
        global
    }
}

enum Gp100HbmTuneOutcome {
    Unchanged,
    Tuned {
        baseline: nv_rs_core::gpu::hbm_clock::HbmCoeff,
    },
    FailedUnverified {
        baseline: nv_rs_core::gpu::hbm_clock::HbmCoeff,
    },
}

/// Masks the replayable fault interrupt that a Pascal start enabled. Best effort: the GPU stops
/// here either way.
#[inline(never)]
fn mask_pascal_fault_intr(guard: &mut LockedGpuRegisters) {
    use nv_rs_core::gpu::legacy_hal::mmu_v2_pascal;

    if let Ok(op) =
        mmu_v2_pascal::fault_intr_mmio(mmu_v2_pascal::PASCAL_FAULT_QUEUE_REPLAYABLE, false)
    {
        let _ = exec_legacy_mmio_ops(guard, &[op]);
    }
}

/// Restores any pending retained legacy PCIe baseline before read-only inventory logging or
/// later refusal exits when `level > 0`. Performs zero register writes when `level == 0` or no
/// baseline is pending, leaving fresh overrides to the post-admission stage. If PCIe recovery
/// fails (including bridge identity uncertainty), attempts best-effort restoration of any
/// retained memory baselines before returning the original PCIe error.
#[inline(never)]
fn restore_pending_legacy_pcie_if_open_active(
    lease: &GpuLease,
    level: u32,
) -> Result<(), i32> {
    if level == 0 {
        return Ok(());
    }
    // SAFETY: `lease` is active for this first-open sequence and no register lock is held.
    let mut guard = unsafe { lease.lock_register_io() }?;
    let pci = guard.pci_token();
    let mut pending_pcie_restore = nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore::default();
    let mut memory_restore_gate = MemoryRestoreGate::AllowSameBindingOrVerified;
    // SAFETY: `nv_rs_os_busy_us` is a scalar delay helper with no aliasing invariants.
    match try_restore_pending_legacy_pcie_into(
        lease,
        pci,
        &mut guard,
        |us| unsafe { nv_rs_os_busy_us(us) },
        &mut pending_pcie_restore,
        &mut memory_restore_gate,
    ) {
        Ok(()) => Ok(()),
        Err(errno) => {
            if memory_restore_gate != MemoryRestoreGate::SkipUnverifiedEndpoint {
                restore_retained_memory_baselines(
                    lease,
                    pci,
                    &mut guard,
                    memory_restore_gate == MemoryRestoreGate::RequireVerifiedEndpoint,
                );
            }
            Err(errno)
        }
    }
}

/// Best-effort restore of retained memory and PCIe baselines on an early open refusal
/// before `run_legacy_pcie_gen_stage` runs. Any unresolved baseline stays retained.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn restore_retained_refusal_baselines_unlocked(lease: &GpuLease, pci: *mut core::ffi::c_void) {
    // SAFETY: sleepable first-open refusal context, and no register lock is held.
    if let Ok(mut guard) = unsafe { lease.lock_register_io() } {
        restore_retained_refusal_baselines(lease, pci, &mut guard);
    }
}

#[inline(never)]
fn restore_retained_refusal_baselines(
    lease: &GpuLease,
    pci: *mut core::ffi::c_void,
    guard: &mut LockedGpuRegisters,
) {
    let mut pending_pcie_restore = nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore::default();
    let mut memory_restore_gate = MemoryRestoreGate::AllowSameBindingOrVerified;
    let _ = try_restore_pending_legacy_pcie_into(
        lease,
        pci,
        guard,
        // SAFETY: `nv_rs_os_busy_us` is a scalar delay helper with no aliasing invariants.
        |us| unsafe { nv_rs_os_busy_us(us) },
        &mut pending_pcie_restore,
        &mut memory_restore_gate,
    );
    if memory_restore_gate != MemoryRestoreGate::SkipUnverifiedEndpoint {
        restore_retained_memory_baselines(
            lease,
            pci,
            guard,
            memory_restore_gate == MemoryRestoreGate::RequireVerifiedEndpoint,
        );
    }
}

/// Best-effort restore of retained GP100 HBM and GDDR5X baselines that an earlier
/// session left changed, for a start that ends here. Each baseline is dropped only
/// after a verified restore. When `require_verified_endpoint` is true (bridge-only
/// uncertainty), only records matching a verified physical endpoint identity are restored.
#[inline(never)]
fn restore_retained_memory_baselines(
    lease: &GpuLease,
    pci: *mut core::ffi::c_void,
    guard: &mut LockedGpuRegisters,
    require_verified_endpoint: bool,
) {
    if let Some(base) = lease.gp100_hbm_baseline() {
        if !require_verified_endpoint || lease.legacy_pcie_endpoint_identity().is_verifiable() {
            if restore_gp100_hbm_baseline(pci, guard, base) {
                lease.clear_gp100_hbm_baseline();
            }
        }
    }
    if let RetainedGddr5xLookup::Verified(snap) = lookup_retained_gddr5x_baseline(lease, pci) {
        if nv_rs_core::gpu::gddr5x_timings::restore_baseline(guard, &snap).is_ok() {
            clear_retained_gddr5x_baseline(lease, pci);
        }
    }
}

#[inline(never)]
fn restore_gp100_hbm_baseline(
    pci: *mut core::ffi::c_void,
    guard: &mut LockedGpuRegisters,
    base: nv_rs_core::gpu::hbm_clock::HbmCoeff,
) -> bool {
    let ok = nv_rs_core::gpu::hbm_clock::restore_hbm_for_profile(
        guard,
        &nv_rs_core::gpu::hbm_clock::PROFILE_GP100,
        base,
        |us| unsafe { nv_rs_os_busy_us(us) },
    );
    if !ok {
        unsafe { nv_rs_bringup_note(pci, NOTE_LEGACY_HBM_RESTORE_FAIL, base.0) };
    }
    ok
}

#[cfg(not(nv_rs_edu_guest))]
#[derive(Clone, Copy)]
struct Gm107DieIdentity {
    boot0: u32,
    pci_device: u16,
    subsys: u32,
    dsn: u64,
    silicon_uuid: [u8; 16],
}

#[cfg(not(nv_rs_edu_guest))]
const EMPTY_GM107_DIE_IDENTITY: Gm107DieIdentity = Gm107DieIdentity {
    boot0: 0,
    pci_device: 0,
    subsys: 0,
    dsn: 0,
    silicon_uuid: [0u8; 16],
};

#[cfg(not(nv_rs_edu_guest))]
#[inline]
fn copy_uuid16(dst: &mut [u8; 16], src: &[u8; 16]) {
    let mut i = 0;
    while i < 16 {
        dst[i] = src[i];
        i += 1;
    }
}

#[cfg(not(nv_rs_edu_guest))]
#[inline]
fn sanitize_pci_dsn(raw: u64) -> u64 {
    if (raw as u32) == u32::MAX || ((raw >> 32) as u32) == u32::MAX {
        0
    } else {
        raw
    }
}

#[cfg(not(nv_rs_edu_guest))]
fn read_gm107_die_identity(
    pci: *mut core::ffi::c_void,
    lease: &GpuLease,
    guard: &mut LockedGpuRegisters,
    pci_device: u16,
) -> Result<Gm107DieIdentity, i32> {
    let boot0 = lease.boot()?.boot0;
    if boot0 == 0 || nv_rs_core::gpu::hbm_clock::is_bus_error(boot0) {
        return Err(-5);
    }
    let subsys = guard.read(0x0008_802c).map_err(|_| -5)?;
    if nv_rs_core::gpu::hbm_clock::is_bus_error(subsys) {
        return Err(-5);
    }
    // SAFETY: `pci` is the live PCI device token for this open GPU lease.
    let dsn = sanitize_pci_dsn(unsafe { nv_rs_pci_dsn(pci) });
    let silicon_uuid = nv_rs_core::rmapi::gpu::try_compute_gpu_uuid_from_fuses(|off| {
        u32::try_from(off).ok().and_then(|o| guard.read(o).ok())
    })
    .filter(|u| !nv_rs_core::le::idx::eq(u, &[0u8; 16]))
    .unwrap_or([0u8; 16]);
    Ok(Gm107DieIdentity {
        boot0,
        pci_device,
        subsys,
        dsn,
        silicon_uuid,
    })
}

#[cfg(not(nv_rs_edu_guest))]
fn gm107_die_has_unique_id(ident: &Gm107DieIdentity) -> bool {
    ident.dsn != 0 || !nv_rs_core::le::idx::eq(&ident.silicon_uuid, &[0u8; 16])
}

#[cfg(not(nv_rs_edu_guest))]
fn gm107_die_matches(stored: &Gm107DieIdentity, current: &Gm107DieIdentity) -> bool {
    if stored.boot0 != current.boot0
        || stored.pci_device != current.pci_device
        || stored.subsys != current.subsys
    {
        return false;
    }
    let stored_has_uuid = !nv_rs_core::le::idx::eq(&stored.silicon_uuid, &[0u8; 16]);
    let current_has_uuid = !nv_rs_core::le::idx::eq(&current.silicon_uuid, &[0u8; 16]);
    if stored_has_uuid
        && current_has_uuid
        && !nv_rs_core::le::idx::eq(&stored.silicon_uuid, &current.silicon_uuid)
    {
        return false;
    }
    if stored.dsn != 0 && current.dsn != 0 && stored.dsn != current.dsn {
        return false;
    }
    let uuid_match = stored_has_uuid
        && current_has_uuid
        && nv_rs_core::le::idx::eq(&stored.silicon_uuid, &current.silicon_uuid);
    let dsn_match = stored.dsn != 0 && stored.dsn == current.dsn;
    uuid_match || dsn_match
}

#[cfg(not(nv_rs_edu_guest))]
fn gm107_die_may_match_ambiguous(stored: &Gm107DieIdentity, current: &Gm107DieIdentity) -> bool {
    if stored.boot0 != current.boot0
        || stored.pci_device != current.pci_device
        || stored.subsys != current.subsys
    {
        return false;
    }
    if stored.dsn != 0 && current.dsn != 0 && stored.dsn != current.dsn {
        return false;
    }
    if !nv_rs_core::le::idx::eq(&stored.silicon_uuid, &[0u8; 16])
        && !nv_rs_core::le::idx::eq(&current.silicon_uuid, &[0u8; 16])
        && !nv_rs_core::le::idx::eq(&stored.silicon_uuid, &current.silicon_uuid)
    {
        return false;
    }
    !gm107_die_matches(stored, current)
}

#[cfg(not(nv_rs_edu_guest))]
#[derive(Clone, Copy)]
struct Gm107ElcgRecoverySlot {
    occupied: bool,
    pending: bool,
    in_recovery: bool,
    module_pinned: bool,
    has_saved: bool,
    ident: Gm107DieIdentity,
    saved: nv_rs_core::gpu::maxwell_elcg::ElcgSaved,
}

#[cfg(not(nv_rs_edu_guest))]
const EMPTY_GM107_ELCG_SLOT: Gm107ElcgRecoverySlot = Gm107ElcgRecoverySlot {
    occupied: false,
    pending: false,
    in_recovery: false,
    module_pinned: false,
    has_saved: false,
    ident: EMPTY_GM107_DIE_IDENTITY,
    saved: nv_rs_core::gpu::maxwell_elcg::ElcgSaved::zeroed(),
};

#[cfg(not(nv_rs_edu_guest))]
struct Gm107ElcgRecoveryTable(core::cell::UnsafeCell<[Gm107ElcgRecoverySlot; 32]>);
#[cfg(not(nv_rs_edu_guest))]
// SAFETY: All access to the inner array is serialized by `GM107_ELCG_LOCK`.
unsafe impl Sync for Gm107ElcgRecoveryTable {}

#[cfg(not(nv_rs_edu_guest))]
static GM107_ELCG_LOCK: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
#[cfg(not(nv_rs_edu_guest))]
static GM107_ELCG_PENDING_COUNT: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);
#[cfg(not(nv_rs_edu_guest))]
static GM107_ELCG_RECOVERY: Gm107ElcgRecoveryTable =
    Gm107ElcgRecoveryTable(core::cell::UnsafeCell::new([EMPTY_GM107_ELCG_SLOT; 32]));

#[cfg(not(nv_rs_edu_guest))]
struct Gm107ElcgLockGuard;
#[cfg(not(nv_rs_edu_guest))]
impl Gm107ElcgLockGuard {
    fn lock() -> Self {
        while GM107_ELCG_LOCK
            .compare_exchange_weak(
                false,
                true,
                core::sync::atomic::Ordering::Acquire,
                core::sync::atomic::Ordering::Relaxed,
            )
            .is_err()
        {
            core::hint::spin_loop();
        }
        Self
    }
}
#[cfg(not(nv_rs_edu_guest))]
impl Drop for Gm107ElcgLockGuard {
    fn drop(&mut self) {
        GM107_ELCG_LOCK.store(false, core::sync::atomic::Ordering::Release);
    }
}

#[cfg(not(nv_rs_edu_guest))]
#[inline]
fn gm107_elcg_module_get() -> bool {
    // SAFETY: Calls into module-lifetime FFI helpers; `nv_rs_gpu_module_get` only runs after `init_committed`.
    unsafe { nv_rs_gpu_module_init_committed() && nv_rs_gpu_module_get() }
}

#[cfg(not(nv_rs_edu_guest))]
#[inline]
fn gm107_elcg_module_put() {
    // SAFETY: Balances one prior successful `gm107_elcg_module_get` pin held by the caller's slot.
    unsafe { nv_rs_gpu_module_put() }
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn init_elcg_saved_zero(
    slot: &mut core::mem::MaybeUninit<nv_rs_core::gpu::maxwell_elcg::ElcgSaved>,
) -> &mut nv_rs_core::gpu::maxwell_elcg::ElcgSaved {
    // SAFETY: Zeroing every byte of `ElcgSaved` yields a valid `ElcgMode::Off`, `None` idle filters, and zeroed `orig`.
    unsafe {
        let p = slot.as_mut_ptr() as *mut u8;
        let mut i = 0;
        while i < core::mem::size_of::<nv_rs_core::gpu::maxwell_elcg::ElcgSaved>() {
            p.add(i).write_volatile(0);
            i += 1;
        }
        slot.assume_init_mut()
    }
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn copy_elcg_saved(
    dst: &mut nv_rs_core::gpu::maxwell_elcg::ElcgSaved,
    src: &nv_rs_core::gpu::maxwell_elcg::ElcgSaved,
) {
    dst.mode = src.mode;
    dst.valid_mask = src.valid_mask;
    dst.enabled_mask = src.enabled_mask;
    dst.idle0 = src.idle0;
    dst.idle1 = src.idle1;
    let mut i = 0;
    while i < nv_rs_core::gpu::maxwell_elcg::ELCG_SLOT_COUNT {
        // SAFETY: `dst.orig[i]` is uniquely borrowed and aligned; volatile store prevents LLVM from emitting `memcpy`.
        unsafe { core::ptr::write_volatile(&mut dst.orig[i], src.orig[i]) };
        i += 1;
    }
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn clear_gm107_elcg_slot(slot: &mut Gm107ElcgRecoverySlot) {
    slot.occupied = false;
    slot.pending = false;
    slot.in_recovery = false;
    slot.module_pinned = false;
    slot.has_saved = false;
    slot.ident.boot0 = 0;
    slot.ident.pci_device = 0;
    slot.ident.subsys = 0;
    slot.ident.dsn = 0;
    copy_uuid16(&mut slot.ident.silicon_uuid, &[0u8; 16]);
    slot.saved.mode = nv_rs_core::gpu::maxwell_elcg::ElcgMode::Off;
    slot.saved.valid_mask = 0;
    slot.saved.enabled_mask = 0;
    slot.saved.idle0 = None;
    slot.saved.idle1 = None;
    let mut i = 0;
    while i < nv_rs_core::gpu::maxwell_elcg::ELCG_SLOT_COUNT {
        // SAFETY: `slot.saved.orig[i]` is uniquely borrowed and aligned; volatile store prevents LLVM from emitting `memset`.
        unsafe { core::ptr::write_volatile(&mut slot.saved.orig[i], 0) };
        i += 1;
    }
}

#[cfg(not(nv_rs_edu_guest))]
fn gm107_elcg_release_reserved(slot_idx: usize) {
    let was_pinned = {
        let _lock = Gm107ElcgLockGuard::lock();
        // SAFETY: `GM107_ELCG_LOCK` serializes exclusive access; `slot_idx < 32` was reserved by this session.
        let slots = unsafe { &mut *GM107_ELCG_RECOVERY.0.get() };
        let pinned = slots[slot_idx].module_pinned;
        clear_gm107_elcg_slot(&mut slots[slot_idx]);
        pinned
    };
    if was_pinned {
        gm107_elcg_module_put();
    }
}

/// Keeps the pre-acquired `THIS_MODULE` pin and baseline snapshot until a later
/// bind/open of the same die successfully replays `restore_maxwell_elcg` and
/// releases the pin (`rmmod` returns `-EBUSY` until then; `pci_driver.remove`
/// returns `void` and logs the teardown error via `dev_err`). Matches
/// `RETAINED_GV100_RECOVERY`.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn gm107_elcg_mark_pending(slot_idx: usize) {
    use core::sync::atomic::Ordering;
    {
        let _lock = Gm107ElcgLockGuard::lock();
        // SAFETY: `GM107_ELCG_LOCK` serializes exclusive access; `slot_idx < 32` holds the pre-acquired pin and baseline.
        let slots = unsafe { &mut *GM107_ELCG_RECOVERY.0.get() };
        slots[slot_idx].pending = true;
    }
    GM107_ELCG_PENDING_COUNT.fetch_add(1, Ordering::AcqRel);
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn gm107_elcg_has_pending_candidate(
    pci: *mut core::ffi::c_void,
    lease: &GpuLease,
    pci_device: u16,
) -> bool {
    use core::sync::atomic::Ordering;
    if GM107_ELCG_PENDING_COUNT.load(Ordering::Acquire) == 0 {
        return false;
    }
    let Ok(boot) = lease.boot() else {
        return true;
    };
    // SAFETY: `pci` is the live PCI device token for this open GPU lease.
    let dsn = sanitize_pci_dsn(unsafe { nv_rs_pci_dsn(pci) });
    let _lock = Gm107ElcgLockGuard::lock();
    // SAFETY: `GM107_ELCG_LOCK` prevents concurrent mutation while inspecting `GM107_ELCG_RECOVERY`.
    let slots = unsafe { &*GM107_ELCG_RECOVERY.0.get() };
    slots.iter().any(|slot| {
        slot.occupied
            && slot.pending
            && slot.ident.boot0 == boot.boot0
            && slot.ident.pci_device == pci_device
            && (slot.ident.dsn == 0 || dsn == 0 || slot.ident.dsn == dsn)
    })
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn apply_gm107_elcg(
    pci: *mut core::ffi::c_void,
    lease: &GpuLease,
    pci_device: u16,
    mode: nv_rs_core::gpu::maxwell_elcg::ElcgMode,
) -> Result<Option<usize>, i32> {
    use core::sync::atomic::Ordering;
    let has_pending = gm107_elcg_has_pending_candidate(pci, lease, pci_device);
    // Fast-path: zero BAR0 reads when Off and no pending record can match this die.
    if !mode.writes_hardware() && !has_pending {
        return Ok(None);
    }
    // SAFETY: Caller holds the runtime park session for `lease`; BAR0 remains mapped until guard drop.
    let mut guard = match unsafe { lease.lock_register_io() } {
        Ok(g) => g,
        Err(err) => {
            return Err(if has_pending { -5 } else { err });
        }
    };
    let Ok(ident) = read_gm107_die_identity(pci, lease, &mut guard, pci_device) else {
        return if has_pending { Err(-5) } else { Ok(None) };
    };
    if has_pending {
        let mut retained_slot =
            core::mem::MaybeUninit::<nv_rs_core::gpu::maxwell_elcg::ElcgSaved>::uninit();
        let retained = init_elcg_saved_zero(&mut retained_slot);
        let pending_idx = {
            let _lock = Gm107ElcgLockGuard::lock();
            // SAFETY: `GM107_ELCG_LOCK` serializes exclusive mutable access to `GM107_ELCG_RECOVERY`.
            let slots = unsafe { &mut *GM107_ELCG_RECOVERY.0.get() };
            let mut found = None;
            let mut busy = false;
            let mut ambiguous = false;
            for (idx, slot) in slots.iter_mut().enumerate() {
                if !slot.occupied {
                    continue;
                }
                if gm107_die_matches(&slot.ident, &ident) {
                    if slot.pending && !slot.in_recovery && slot.has_saved {
                        slot.in_recovery = true;
                        copy_elcg_saved(retained, &slot.saved);
                        found = Some(idx);
                    } else {
                        busy = true;
                    }
                    break;
                } else if slot.pending && gm107_die_may_match_ambiguous(&slot.ident, &ident) {
                    ambiguous = true;
                }
            }
            if busy {
                Err(-16)
            } else if found.is_some() {
                Ok(found)
            } else if ambiguous {
                Err(-5)
            } else {
                Ok(None)
            }
        }?;
        if let Some(idx) = pending_idx {
            let (writes, failed) =
                nv_rs_core::gpu::maxwell_elcg::restore_maxwell_elcg(&mut guard, retained);
            drop(guard);
            let note = writes | (u32::from(failed) << 31);
            if failed {
                {
                    let _lock = Gm107ElcgLockGuard::lock();
                    // SAFETY: `GM107_ELCG_LOCK` serializes exclusive access; `idx` came from the table enumeration above.
                    let slots = unsafe { &mut *GM107_ELCG_RECOVERY.0.get() };
                    slots[idx].in_recovery = false;
                }
                // SAFETY: `pci` is the live PCI device token for this open GPU lease.
                unsafe { nv_rs_bringup_note(pci, NOTE_GM107_ELCG_RESTORE, note) };
                return Err(-5);
            }
            let was_pinned = {
                let _lock = Gm107ElcgLockGuard::lock();
                // SAFETY: `GM107_ELCG_LOCK` serializes exclusive access; `idx` came from the table enumeration above.
                let slots = unsafe { &mut *GM107_ELCG_RECOVERY.0.get() };
                let pinned = slots[idx].module_pinned;
                clear_gm107_elcg_slot(&mut slots[idx]);
                pinned
            };
            GM107_ELCG_PENDING_COUNT.fetch_sub(1, Ordering::AcqRel);
            if was_pinned {
                gm107_elcg_module_put();
            }
            // SAFETY: `pci` is the live PCI device token for this open GPU lease.
            unsafe { nv_rs_bringup_note(pci, NOTE_GM107_ELCG_RESTORE, note) };
            if !mode.writes_hardware() {
                return Ok(None);
            }
            // SAFETY: Caller holds the runtime park session for `lease`; BAR0 remains mapped until guard drop.
            guard = unsafe { lease.lock_register_io() }?;
        }
    }
    if !mode.writes_hardware() {
        return Ok(None);
    }
    // No pending recovery debt remains for this die; skip optional ELCG gracefully
    // if the card lacks a unique identifier or the module is not accepting pins.
    if !gm107_die_has_unique_id(&ident) {
        return Ok(None);
    }
    // Pre-reserve a recovery slot and one THIS_MODULE pin BEFORE any ELCG register write,
    // matching `RETAINED_GV100_RECOVERY` and `pci_adapter.c`'s `p->dma_module_pin`.
    if !gm107_elcg_module_get() {
        return Ok(None);
    }
    let slot_idx = {
        let _lock = Gm107ElcgLockGuard::lock();
        // SAFETY: `GM107_ELCG_LOCK` serializes exclusive mutable access to `GM107_ELCG_RECOVERY`.
        let slots = unsafe { &mut *GM107_ELCG_RECOVERY.0.get() };
        let mut free_idx = None;
        let mut duplicate = false;
        let mut ambiguous = false;
        for (idx, slot) in slots.iter().enumerate() {
            if slot.occupied {
                if gm107_die_matches(&slot.ident, &ident) {
                    duplicate = true;
                    break;
                } else if gm107_die_may_match_ambiguous(&slot.ident, &ident) {
                    ambiguous = true;
                }
            } else if free_idx.is_none() {
                free_idx = Some(idx);
            }
        }
        if duplicate {
            Err(-16)
        } else if ambiguous {
            Err(-5)
        } else if let Some(idx) = free_idx {
            let slot = &mut slots[idx];
            slot.occupied = true;
            slot.pending = false;
            slot.in_recovery = false;
            slot.module_pinned = true;
            slot.has_saved = false;
            slot.ident.boot0 = ident.boot0;
            slot.ident.pci_device = ident.pci_device;
            slot.ident.subsys = ident.subsys;
            slot.ident.dsn = ident.dsn;
            copy_uuid16(&mut slot.ident.silicon_uuid, &ident.silicon_uuid);
            Ok(idx)
        } else {
            Err(-28)
        }
    };
    let slot_idx = match slot_idx {
        Ok(idx) => idx,
        Err(_) => {
            gm107_elcg_module_put();
            return Ok(None);
        }
    };
    let saved = nv_rs_core::gpu::maxwell_elcg::apply_maxwell_elcg(&mut guard, mode);
    drop(guard);
    // SAFETY: `pci` is the live PCI device token for this open GPU lease.
    unsafe {
        nv_rs_bringup_note(pci, NOTE_GM107_ELCG_VALID, saved.valid_mask);
        nv_rs_bringup_note(pci, NOTE_GM107_ELCG_ENABLED, saved.enabled_mask);
    }
    if saved.valid_mask == 0 && saved.idle0.is_none() && saved.idle1.is_none() {
        gm107_elcg_release_reserved(slot_idx);
        return Ok(None);
    }
    {
        let _lock = Gm107ElcgLockGuard::lock();
        // SAFETY: `GM107_ELCG_LOCK` serializes exclusive access; `slot_idx < 32` is exclusively owned by this session.
        let slots = unsafe { &mut *GM107_ELCG_RECOVERY.0.get() };
        copy_elcg_saved(&mut slots[slot_idx].saved, &saved);
        slots[slot_idx].has_saved = true;
    }
    Ok(Some(slot_idx))
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn restore_gm107_elcg(
    pci: *mut core::ffi::c_void,
    lease: &GpuLease,
    slot_idx: usize,
) -> Result<(), i32> {
    // SAFETY: Caller holds the runtime park session for `lease`; BAR0 remains mapped until guard drop.
    let mut guard = match unsafe { lease.lock_register_io() } {
        Ok(g) => g,
        Err(err) => {
            gm107_elcg_mark_pending(slot_idx);
            // SAFETY: `pci` is the live PCI device token for this open GPU lease.
            unsafe { nv_rs_bringup_note(pci, NOTE_GM107_ELCG_RESTORE, 0x8000_0000) };
            return Err(err);
        }
    };
    let mut retained_slot =
        core::mem::MaybeUninit::<nv_rs_core::gpu::maxwell_elcg::ElcgSaved>::uninit();
    let retained = init_elcg_saved_zero(&mut retained_slot);
    {
        let _lock = Gm107ElcgLockGuard::lock();
        // SAFETY: `GM107_ELCG_LOCK` serializes exclusive access; `slot_idx < 32` belongs to this session.
        let slots = unsafe { &*GM107_ELCG_RECOVERY.0.get() };
        copy_elcg_saved(retained, &slots[slot_idx].saved);
    }
    let (writes, failed) =
        nv_rs_core::gpu::maxwell_elcg::restore_maxwell_elcg(&mut guard, retained);
    drop(guard);
    if failed {
        gm107_elcg_mark_pending(slot_idx);
    } else {
        gm107_elcg_release_reserved(slot_idx);
    }
    let note = writes | (u32::from(failed) << 31);
    // SAFETY: `pci` is the live PCI device token for this open GPU lease.
    unsafe { nv_rs_bringup_note(pci, NOTE_GM107_ELCG_RESTORE, note) };
    if failed {
        Err(-5)
    } else {
        Ok(())
    }
}

#[cfg(not(nv_rs_edu_guest))]
struct Gm107CgRecoverySlot {
    occupied: bool,
    pending: bool,
    in_recovery: bool,
    module_pinned: bool,
    ident: Gm107DieIdentity,
    saved: crate::kernel_vec::KernelVec<(u32, u32)>,
    saved_len: usize,
}

#[cfg(not(nv_rs_edu_guest))]
const EMPTY_GM107_CG_SLOT: Gm107CgRecoverySlot = Gm107CgRecoverySlot {
    occupied: false,
    pending: false,
    in_recovery: false,
    module_pinned: false,
    ident: EMPTY_GM107_DIE_IDENTITY,
    saved: crate::kernel_vec::KernelVec::new(),
    saved_len: 0,
};

#[cfg(not(nv_rs_edu_guest))]
struct Gm107CgRecoveryTable(core::cell::UnsafeCell<[Gm107CgRecoverySlot; 32]>);
#[cfg(not(nv_rs_edu_guest))]
// SAFETY: All access to the inner array is serialized by `GM107_CG_LOCK`.
unsafe impl Sync for Gm107CgRecoveryTable {}

#[cfg(not(nv_rs_edu_guest))]
static GM107_CG_LOCK: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
#[cfg(not(nv_rs_edu_guest))]
static GM107_CG_PENDING_COUNT: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);
#[cfg(not(nv_rs_edu_guest))]
static GM107_CG_RECOVERY: Gm107CgRecoveryTable =
    Gm107CgRecoveryTable(core::cell::UnsafeCell::new([EMPTY_GM107_CG_SLOT; 32]));

#[cfg(not(nv_rs_edu_guest))]
struct Gm107CgLockGuard;
#[cfg(not(nv_rs_edu_guest))]
impl Gm107CgLockGuard {
    fn lock() -> Self {
        while GM107_CG_LOCK
            .compare_exchange_weak(
                false,
                true,
                core::sync::atomic::Ordering::Acquire,
                core::sync::atomic::Ordering::Relaxed,
            )
            .is_err()
        {
            core::hint::spin_loop();
        }
        Self
    }
}
#[cfg(not(nv_rs_edu_guest))]
impl Drop for Gm107CgLockGuard {
    fn drop(&mut self) {
        GM107_CG_LOCK.store(false, core::sync::atomic::Ordering::Release);
    }
}

#[cfg(not(nv_rs_edu_guest))]
#[inline]
fn gm107_cg_module_get() -> bool {
    // SAFETY: Calls into the module-lifetime FFI helpers; `nv_rs_gpu_module_get` only runs after `init_committed`.
    unsafe { nv_rs_gpu_module_init_committed() && nv_rs_gpu_module_get() }
}

#[cfg(not(nv_rs_edu_guest))]
#[inline]
fn gm107_cg_module_put() {
    // SAFETY: Balances one prior successful `gm107_cg_module_get` pin held by the caller's slot.
    unsafe { nv_rs_gpu_module_put() }
}

#[cfg(not(nv_rs_edu_guest))]
fn gm107_cg_release_reserved(slot_idx: usize) {
    let mut old_vec = crate::kernel_vec::AutoKernelVec(crate::kernel_vec::KernelVec::new());
    let was_pinned = {
        let _lock = Gm107CgLockGuard::lock();
        // SAFETY: `GM107_CG_LOCK` serializes exclusive access; `slot_idx < 32` was reserved by this session.
        let slots = unsafe { &mut *GM107_CG_RECOVERY.0.get() };
        old_vec.0 =
            core::mem::replace(&mut slots[slot_idx].saved, crate::kernel_vec::KernelVec::new());
        let pinned = slots[slot_idx].module_pinned;
        slots[slot_idx].occupied = false;
        slots[slot_idx].pending = false;
        slots[slot_idx].in_recovery = false;
        slots[slot_idx].module_pinned = false;
        slots[slot_idx].ident = EMPTY_GM107_DIE_IDENTITY;
        slots[slot_idx].saved_len = 0;
        pinned
    };
    drop(old_vec);
    if was_pinned {
        gm107_cg_module_put();
    }
}

#[cfg(not(nv_rs_edu_guest))]
fn gm107_cg_retain_pending(
    slot_idx: usize,
    mut saved: crate::kernel_vec::AutoKernelVec<(u32, u32)>,
    keep: usize,
) {
    use core::sync::atomic::Ordering;
    {
        let _lock = Gm107CgLockGuard::lock();
        // SAFETY: `GM107_CG_LOCK` serializes exclusive access; `slot_idx < 32` was reserved by this session.
        let slots = unsafe { &mut *GM107_CG_RECOVERY.0.get() };
        slots[slot_idx].saved =
            core::mem::replace(&mut saved.0, crate::kernel_vec::KernelVec::new());
        slots[slot_idx].saved_len = keep;
        slots[slot_idx].pending = true;
    }
    GM107_CG_PENDING_COUNT.fetch_add(1, Ordering::AcqRel);
}

#[cfg(not(nv_rs_edu_guest))]
fn gm107_cg_has_pending_candidate(
    pci: *mut core::ffi::c_void,
    lease: &GpuLease,
    pci_device: u16,
) -> bool {
    use core::sync::atomic::Ordering;
    if GM107_CG_PENDING_COUNT.load(Ordering::Acquire) == 0 {
        return false;
    }
    let Ok(boot) = lease.boot() else {
        return true;
    };
    // SAFETY: `pci` is the live PCI device token for this open GPU lease.
    let dsn = sanitize_pci_dsn(unsafe { nv_rs_pci_dsn(pci) });
    let _lock = Gm107CgLockGuard::lock();
    // SAFETY: `GM107_CG_LOCK` prevents concurrent mutation while inspecting `GM107_CG_RECOVERY`.
    let slots = unsafe { &*GM107_CG_RECOVERY.0.get() };
    slots.iter().any(|slot| {
        slot.occupied
            && slot.pending
            && slot.ident.boot0 == boot.boot0
            && slot.ident.pci_device == pci_device
            && (slot.ident.dsn == 0 || dsn == 0 || slot.ident.dsn == dsn)
    })
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn apply_gm107_cg(
    pci: *mut core::ffi::c_void,
    lease: &GpuLease,
    pci_device: u16,
    mode: nv_rs_core::gpu::gm107_clock_gating::Gm107CgMode,
) -> Result<Option<(crate::kernel_vec::AutoKernelVec<(u32, u32)>, usize, usize)>, i32> {
    use core::sync::atomic::Ordering;
    use nv_rs_core::gpu::gm107_clock_gating::{apply_gm107_cg, MAX_GM107_CG_REGS};

    let has_pending = gm107_cg_has_pending_candidate(pci, lease, pci_device);
    // Fast-path: zero BAR0 reads when Off and no pending record can match this die.
    if !mode.writes_hardware() && !has_pending {
        return Ok(None);
    }
    // SAFETY: Caller holds the runtime park session for `lease`; BAR0 remains mapped until guard drop.
    let mut guard = match unsafe { lease.lock_register_io() } {
        Ok(g) => g,
        Err(err) => {
            return Err(if has_pending { -5 } else { err });
        }
    };
    let Ok(ident) = read_gm107_die_identity(pci, lease, &mut guard, pci_device) else {
        return if has_pending { Err(-5) } else { Ok(None) };
    };
    if has_pending {
        let pending_entry = {
            let _lock = Gm107CgLockGuard::lock();
            // SAFETY: `GM107_CG_LOCK` serializes exclusive mutable access to `GM107_CG_RECOVERY`.
            let slots = unsafe { &mut *GM107_CG_RECOVERY.0.get() };
            let mut found = None;
            let mut busy = false;
            let mut ambiguous = false;
            for (idx, slot) in slots.iter_mut().enumerate() {
                if !slot.occupied {
                    continue;
                }
                if gm107_die_matches(&slot.ident, &ident) {
                    if slot.pending && !slot.in_recovery {
                        slot.in_recovery = true;
                        let vec = core::mem::replace(
                            &mut slot.saved,
                            crate::kernel_vec::KernelVec::new(),
                        );
                        let len = slot.saved_len;
                        found = Some((idx, crate::kernel_vec::AutoKernelVec(vec), len));
                    } else {
                        busy = true;
                    }
                    break;
                } else if slot.pending && gm107_die_may_match_ambiguous(&slot.ident, &ident) {
                    ambiguous = true;
                }
            }
            if busy {
                Err(-16)
            } else if found.is_some() {
                Ok(found)
            } else if ambiguous {
                Err(-5)
            } else {
                Ok(None)
            }
        }?;
        if let Some((idx, mut saved_vec, saved_len)) = pending_entry {
            let keep = saved_len.min(saved_vec.0.len());
            let (restored, failed) = nv_rs_core::gpu::gm107_clock_gating::restore_gm107_cg(
                &mut guard,
                &saved_vec.0.as_slice()[..keep],
            );
            drop(guard);
            if failed {
                {
                    let _lock = Gm107CgLockGuard::lock();
                    // SAFETY: `GM107_CG_LOCK` serializes exclusive access; `idx` came from the table enumeration above.
                    let slots = unsafe { &mut *GM107_CG_RECOVERY.0.get() };
                    slots[idx].saved = core::mem::replace(
                        &mut saved_vec.0,
                        crate::kernel_vec::KernelVec::new(),
                    );
                    slots[idx].saved_len = saved_len;
                    slots[idx].in_recovery = false;
                }
                // SAFETY: `pci` is the live PCI device token for this open GPU lease.
                unsafe {
                    nv_rs_bringup_note(pci, NOTE_GM107_CG_RESTORE, restored | 0x8000_0000);
                }
                return Err(-5);
            }
            let was_pinned = {
                let _lock = Gm107CgLockGuard::lock();
                // SAFETY: `GM107_CG_LOCK` serializes exclusive access; `idx` came from the table enumeration above.
                let slots = unsafe { &mut *GM107_CG_RECOVERY.0.get() };
                let pinned = slots[idx].module_pinned;
                slots[idx].occupied = false;
                slots[idx].pending = false;
                slots[idx].in_recovery = false;
                slots[idx].module_pinned = false;
                slots[idx].ident = EMPTY_GM107_DIE_IDENTITY;
                slots[idx].saved_len = 0;
                pinned
            };
            drop(saved_vec);
            GM107_CG_PENDING_COUNT.fetch_sub(1, Ordering::AcqRel);
            if was_pinned {
                gm107_cg_module_put();
            }
            // SAFETY: `pci` is the live PCI device token for this open GPU lease.
            unsafe { nv_rs_bringup_note(pci, NOTE_GM107_CG_RESTORE, restored) };
            if !mode.writes_hardware() {
                return Ok(None);
            }
            // SAFETY: Caller holds the runtime park session for `lease`; BAR0 remains mapped until guard drop.
            guard = unsafe { lease.lock_register_io() }?;
        }
    }
    if !mode.writes_hardware() {
        return Ok(None);
    }
    // No pending recovery debt remains for this die; skip optional clock gating gracefully
    // if the card lacks a unique identifier or the module is not accepting pins.
    if !gm107_die_has_unique_id(&ident) {
        return Ok(None);
    }
    drop(guard);
    // Allocate the save buffer BEFORE reserving a recovery slot.
    let mut saved = crate::kernel_vec::AutoKernelVec(crate::kernel_vec::KernelVec::new());
    if !saved.0.reserve(MAX_GM107_CG_REGS) {
        return Err(-12);
    }
    for _ in 0..MAX_GM107_CG_REGS {
        if saved.0.push((0u32, 0u32)).is_none() {
            return Err(-12);
        }
    }
    // Pre-reserve a recovery slot and one THIS_MODULE pin BEFORE any CG register write,
    // matching `RETAINED_GV100_RECOVERY`. On every opened DMA-owning GPU `pci_adapter.c`
    // (`p->dma_module_pin`) already pins `THIS_MODULE` until explicit PCI unbind, and pre-pinning
    // guarantees rollback ownership survives teardown even if unload races with a restore error.
    if !gm107_cg_module_get() {
        return Ok(None);
    }
    let slot_idx = {
        let _lock = Gm107CgLockGuard::lock();
        // SAFETY: `GM107_CG_LOCK` serializes exclusive mutable access to `GM107_CG_RECOVERY`.
        let slots = unsafe { &mut *GM107_CG_RECOVERY.0.get() };
        let mut free_idx = None;
        let mut duplicate = false;
        let mut ambiguous = false;
        for (idx, slot) in slots.iter().enumerate() {
            if slot.occupied {
                if gm107_die_matches(&slot.ident, &ident) {
                    duplicate = true;
                    break;
                } else if gm107_die_may_match_ambiguous(&slot.ident, &ident) {
                    ambiguous = true;
                }
            } else if free_idx.is_none() {
                free_idx = Some(idx);
            }
        }
        if duplicate {
            Err(-16)
        } else if ambiguous {
            Err(-5)
        } else if let Some(idx) = free_idx {
            let mut stored_ident = ident;
            copy_uuid16(&mut stored_ident.silicon_uuid, &ident.silicon_uuid);
            slots[idx].occupied = true;
            slots[idx].pending = false;
            slots[idx].in_recovery = false;
            slots[idx].module_pinned = true;
            slots[idx].ident = stored_ident;
            slots[idx].saved_len = 0;
            Ok(idx)
        } else {
            Err(-28)
        }
    };
    let slot_idx = match slot_idx {
        Ok(idx) => idx,
        Err(-28) => {
            // Table full with no recovery debt for this die: skip optional clock gating gracefully
            // (matching `reserve_gp100_hbm_slot`) instead of failing GPU bringup.
            gm107_cg_module_put();
            return Ok(None);
        }
        Err(err) => {
            gm107_cg_module_put();
            return Err(err);
        }
    };
    // SAFETY: Caller holds the runtime park session for `lease`; BAR0 remains mapped until guard drop.
    let mut guard = match unsafe { lease.lock_register_io() } {
        Ok(g) => g,
        Err(err) => {
            gm107_cg_release_reserved(slot_idx);
            return Err(err);
        }
    };
    let summary = apply_gm107_cg(&mut guard, mode, saved.0.as_mut_slice());
    drop(guard);
    // SAFETY: `pci` is the live PCI device token for this open GPU lease.
    unsafe {
        nv_rs_bringup_note(
            pci,
            NOTE_GM107_CG_APPLIED,
            (u32::from(summary.blcg_applied) << 16) | u32::from(summary.slcg_applied),
        );
        nv_rs_bringup_note(pci, NOTE_GM107_CG_SKIPPED, u32::from(summary.skipped));
    }
    if summary.saved_len == 0 {
        gm107_cg_release_reserved(slot_idx);
        return Ok(None);
    }
    Ok(Some((saved, summary.saved_len, slot_idx)))
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn restore_gm107_cg(
    pci: *mut core::ffi::c_void,
    lease: &GpuLease,
    saved: crate::kernel_vec::AutoKernelVec<(u32, u32)>,
    saved_len: usize,
    slot_idx: usize,
) -> Result<(), i32> {
    let keep = saved_len.min(saved.0.len());
    // SAFETY: Caller holds the runtime park session for `lease`; BAR0 remains mapped until guard drop.
    let mut guard = match unsafe { lease.lock_register_io() } {
        Ok(g) => g,
        Err(err) => {
            gm107_cg_retain_pending(slot_idx, saved, keep);
            // SAFETY: `pci` is the live PCI device token for this open GPU lease.
            unsafe { nv_rs_bringup_note(pci, NOTE_GM107_CG_RESTORE, 0x8000_0000) };
            return Err(err);
        }
    };
    let (restored, failed) = nv_rs_core::gpu::gm107_clock_gating::restore_gm107_cg(
        &mut guard,
        &saved.0.as_slice()[..keep],
    );
    drop(guard);
    if failed {
        gm107_cg_retain_pending(slot_idx, saved, keep);
    } else {
        drop(saved);
        gm107_cg_release_reserved(slot_idx);
    }
    // SAFETY: `pci` is the live PCI device token for this open GPU lease.
    unsafe {
        nv_rs_bringup_note(
            pci,
            NOTE_GM107_CG_RESTORE,
            restored | (u32::from(failed) << 31),
        );
    }
    if failed {
        Err(-5)
    } else {
        Ok(())
    }
}

#[cfg(not(nv_rs_edu_guest))]
#[derive(Clone, Copy)]
struct Gm107Gddr5RecoverySlot {
    occupied: bool,
    pending: bool,
    in_recovery: bool,
    module_pinned: bool,
    ident: Gm107DieIdentity,
    saved: Option<nv_rs_core::gpu::gm107_gddr5_timings::Gm107Gddr5Snapshot>,
}

#[cfg(not(nv_rs_edu_guest))]
const EMPTY_GM107_GDDR5_SLOT: Gm107Gddr5RecoverySlot = Gm107Gddr5RecoverySlot {
    occupied: false,
    pending: false,
    in_recovery: false,
    module_pinned: false,
    ident: EMPTY_GM107_DIE_IDENTITY,
    saved: None,
};

#[cfg(not(nv_rs_edu_guest))]
struct Gm107Gddr5RecoveryTable(core::cell::UnsafeCell<[Gm107Gddr5RecoverySlot; 32]>);
#[cfg(not(nv_rs_edu_guest))]
// SAFETY: All access to the inner array is serialized by `GM107_GDDR5_LOCK`.
unsafe impl Sync for Gm107Gddr5RecoveryTable {}

#[cfg(not(nv_rs_edu_guest))]
static GM107_GDDR5_LOCK: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
#[cfg(not(nv_rs_edu_guest))]
static GM107_GDDR5_PENDING_COUNT: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);
#[cfg(not(nv_rs_edu_guest))]
static GM107_GDDR5_RECOVERY: Gm107Gddr5RecoveryTable =
    Gm107Gddr5RecoveryTable(core::cell::UnsafeCell::new([EMPTY_GM107_GDDR5_SLOT; 32]));

#[cfg(not(nv_rs_edu_guest))]
struct Gm107Gddr5LockGuard;
#[cfg(not(nv_rs_edu_guest))]
impl Gm107Gddr5LockGuard {
    fn lock() -> Self {
        while GM107_GDDR5_LOCK
            .compare_exchange_weak(
                false,
                true,
                core::sync::atomic::Ordering::Acquire,
                core::sync::atomic::Ordering::Relaxed,
            )
            .is_err()
        {
            core::hint::spin_loop();
        }
        Self
    }
}
#[cfg(not(nv_rs_edu_guest))]
impl Drop for Gm107Gddr5LockGuard {
    fn drop(&mut self) {
        GM107_GDDR5_LOCK.store(false, core::sync::atomic::Ordering::Release);
    }
}

#[cfg(not(nv_rs_edu_guest))]
#[inline]
fn gm107_gddr5_module_get() -> bool {
    // SAFETY: Calls into the module-lifetime FFI helpers; `nv_rs_gpu_module_get` only runs after `init_committed`.
    unsafe { nv_rs_gpu_module_init_committed() && nv_rs_gpu_module_get() }
}

#[cfg(not(nv_rs_edu_guest))]
#[inline]
fn gm107_gddr5_module_put() {
    // SAFETY: Balances one prior successful `gm107_gddr5_module_get` pin held by the caller's slot.
    unsafe { nv_rs_gpu_module_put() }
}

#[cfg(not(nv_rs_edu_guest))]
fn gm107_gddr5_release_reserved(slot_idx: usize) {
    let was_pinned = {
        let _lock = Gm107Gddr5LockGuard::lock();
        // SAFETY: `GM107_GDDR5_LOCK` serializes exclusive access; `slot_idx < 32` was reserved by this session.
        let slots = unsafe { &mut *GM107_GDDR5_RECOVERY.0.get() };
        let pinned = slots[slot_idx].module_pinned;
        slots[slot_idx] = EMPTY_GM107_GDDR5_SLOT;
        pinned
    };
    if was_pinned {
        gm107_gddr5_module_put();
    }
}

/// Keeps the pre-acquired `THIS_MODULE` pin and baseline snapshot until a later
/// bind/open of the same die successfully replays `restore_gm107_gddr5` and
/// releases the pin (`rmmod` returns `-EBUSY` until then; `pci_driver.remove`
/// returns `void` and logs the teardown error via `dev_err`). Matches
/// `RETAINED_GV100_RECOVERY` / `RETAINED_GP100_HBM_RECOVERY`.
#[cfg(not(nv_rs_edu_guest))]
fn gm107_gddr5_retain_pending(
    slot_idx: usize,
    snap: &nv_rs_core::gpu::gm107_gddr5_timings::Gm107Gddr5Snapshot,
) {
    use core::sync::atomic::Ordering;
    {
        let _lock = Gm107Gddr5LockGuard::lock();
        // SAFETY: `GM107_GDDR5_LOCK` serializes exclusive access; `slot_idx < 32` was reserved by this session.
        let slots = unsafe { &mut *GM107_GDDR5_RECOVERY.0.get() };
        slots[slot_idx].pending = true;
        slots[slot_idx].saved = Some(*snap);
    }
    GM107_GDDR5_PENDING_COUNT.fetch_add(1, Ordering::AcqRel);
}

#[cfg(not(nv_rs_edu_guest))]
fn gm107_gddr5_has_pending_candidate(
    pci: *mut core::ffi::c_void,
    lease: &GpuLease,
    pci_device: u16,
) -> bool {
    use core::sync::atomic::Ordering;
    if GM107_GDDR5_PENDING_COUNT.load(Ordering::Acquire) == 0 {
        return false;
    }
    let Ok(boot) = lease.boot() else {
        return true;
    };
    // SAFETY: `pci` is the live PCI device token for this open GPU lease.
    let dsn = sanitize_pci_dsn(unsafe { nv_rs_pci_dsn(pci) });
    let _lock = Gm107Gddr5LockGuard::lock();
    // SAFETY: `GM107_GDDR5_LOCK` prevents concurrent mutation while inspecting `GM107_GDDR5_RECOVERY`.
    let slots = unsafe { &*GM107_GDDR5_RECOVERY.0.get() };
    slots.iter().any(|slot| {
        slot.occupied
            && slot.pending
            && slot.ident.boot0 == boot.boot0
            && slot.ident.pci_device == pci_device
            && (slot.ident.dsn == 0 || dsn == 0 || slot.ident.dsn == dsn)
    })
}

/// `gp104_mclk_p0=1` on a Tesla P4: reads the memory clock, FBPA training and rank words,
/// parses the VBIOS Memory Clock Table and notes the P0-switch verdict
/// (`gp104_mclk_check::preflight`). Writes no register. Returns the snapshot for the
/// teardown comparison, or `None` when the check is off or could not read the card.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn gp104_mclk_check_start(
    pci: *mut core::ffi::c_void,
    lease: &GpuLease,
) -> Option<nv_rs_core::gpu::gp104_mclk_check::Snapshot> {
    use nv_rs_core::gpu::gp104_mclk_check::{self as check, Mode};
    // SAFETY: reads a module parameter; no preconditions.
    match Mode::from_param(unsafe { nv_rs_gp104_mclk_p0() }) {
        Ok(Mode::Off) => return None,
        Ok(Mode::Check) => {}
        Err(value) => {
            // SAFETY: `pci` is the live PCI device token for this open GPU lease.
            unsafe { nv_rs_bringup_note(pci, NOTE_GP104_MCLK_PARAM, value) };
            return None;
        }
    }
    // SAFETY: called from the runtime worker with a valid `GpuLease` and no register lock held.
    let mut guard = match unsafe { lease.lock_register_io() } {
        Ok(guard) => guard,
        Err(_) => {
            // SAFETY: `pci` is the live PCI device token for this open GPU lease.
            unsafe { nv_rs_bringup_note(pci, NOTE_GP104_MCLK_VERDICT, u32::MAX) };
            return None;
        }
    };
    // Other GP104 boards get one identity read and nothing else.
    let pci_id = match guard.read(check::PCI_ID_MIRROR) {
        Ok(pci_id) => pci_id,
        Err(_) => {
            drop(guard);
            // SAFETY: `pci` is the live PCI device token for this open GPU lease.
            unsafe { nv_rs_bringup_note(pci, NOTE_GP104_MCLK_VERDICT, u32::MAX) };
            return None;
        }
    };
    if pci_id != nv_rs_core::gpu::gp104_mclk::PCI_ID_TESLA_P4 {
        return None;
    }
    let snap = match check::Snapshot::read(&mut guard) {
        Ok(snap) => snap,
        Err(_) => {
            drop(guard);
            // SAFETY: `pci` is the live PCI device token for this open GPU lease.
            unsafe { nv_rs_bringup_note(pci, NOTE_GP104_MCLK_VERDICT, u32::MAX) };
            return None;
        }
    };
    if snap.pci_id != nv_rs_core::gpu::gp104_mclk::PCI_ID_TESLA_P4 {
        return None;
    }
    let (verdict, range) = gp104_mclk_preflight(&mut guard, &snap);
    drop(guard);
    let words = [snap.pci_id]
        .into_iter()
        .chain(snap.clock)
        .chain(snap.training)
        .chain(snap.fbpa_050)
        .chain([snap.substate_ctrl]);
    for (i, word) in words.enumerate() {
        // SAFETY: `pci` is the live PCI device token for this open GPU lease.
        unsafe { nv_rs_bringup_note(pci, NOTE_GP104_MCLK_RAW + i as u32, word) };
    }
    // SAFETY: `pci` is the live PCI device token for this open GPU lease.
    unsafe {
        nv_rs_bringup_note(pci, NOTE_GP104_MCLK_RANGE, range);
        nv_rs_bringup_note(pci, NOTE_GP104_MCLK_VERDICT, verdict);
    }
    Some(snap)
}

/// Parses the PROM VBIOS Memory Clock Table and runs the preflight. Kept out of line so
/// the table (and the parser's own frame) stay off the caller's stack frame.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn gp104_mclk_preflight(
    guard: &mut LockedGpuRegisters,
    snap: &nv_rs_core::gpu::gp104_mclk_check::Snapshot,
) -> (u32, u32) {
    use nv_rs_core::gpu::{gp104_mclk::Gp104ClockTable, gp104_mclk_check as check};
    // The table lives on the heap, zeroed without `memset` (`HeapBuf::alloc`); a
    // `Gp104ClockTable::EMPTY` local lowers to `memset` in the kernel object.
    let size = core::mem::size_of::<Gp104ClockTable>();
    let Some(mut buf) = crate::devinit_bringup::HeapBuf::alloc(size) else {
        return (
            check::preflight(snap, Err(NvStatus::INSUFFICIENT_RESOURCES)).note_word(),
            NOTE_GP104_MCLK_RANGE_NO_TABLE,
        );
    };
    let bytes = buf.as_mut_slice();
    if bytes.as_ptr().align_offset(core::mem::align_of::<Gp104ClockTable>()) != 0 {
        return (
            check::preflight(snap, Err(NvStatus::INSUFFICIENT_RESOURCES)).note_word(),
            NOTE_GP104_MCLK_RANGE_NO_TABLE,
        );
    }
    // SAFETY: `bytes` is a live, exclusively borrowed, zeroed allocation of
    // `size_of::<Gp104ClockTable>()` bytes, aligned as checked above. All-zero bytes are a valid
    // bit pattern for every field type (integers, `false`, `Option<u8>`), so the reference is
    // valid, and `init_empty` then writes every field before any read.
    let table = unsafe { &mut *(bytes.as_mut_ptr() as *mut Gp104ClockTable) };
    table.init_empty();
    let parsed = gp104_mclk_parse_table(guard, table);
    let verdict = check::preflight(snap, parsed.map(|()| &*table));
    let range = match (parsed, verdict.p0_range) {
        (Err(status), _) => 0x8000_0000 | (status.0 & 0x3fff_ffff),
        (Ok(()), Some((min, max))) => u32::from(min) | u32::from(max) << 16,
        (Ok(()), None) => 0,
    };
    (verdict.note_word(), range)
}

/// Opens the PROM VBIOS through BAR0 and decodes its Memory Clock Table into `table`
/// (`gp104_mclk::parse_gp104_clock_table`, which leaves `table` as it was on failure).
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn gp104_mclk_parse_table(
    guard: &mut LockedGpuRegisters,
    table: &mut nv_rs_core::gpu::gp104_mclk::Gp104ClockTable,
) -> Result<(), NvStatus> {
    use nv_rs_core::gpu::{gp104_mclk, rom::PROM_BASE, vbios_image::VbiosImage};
    let mut image = VbiosImage::open(|off| guard.read(PROM_BASE + off).ok(), true)
        .map_err(|_| NvStatus(0xffff))?;
    gp104_mclk::parse_gp104_clock_table(&mut image, table)
}

/// `gp104_mclk_p0=1` teardown: reads the words again and notes the first that changed.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn gp104_mclk_check_end(
    pci: *mut core::ffi::c_void,
    lease: &GpuLease,
    start: &nv_rs_core::gpu::gp104_mclk_check::Snapshot,
) {
    use nv_rs_core::gpu::gp104_mclk_check as check;
    // SAFETY: called from the runtime worker with a valid `GpuLease` and no register lock held.
    let end = match unsafe { lease.lock_register_io() } {
        Ok(mut guard) => check::Snapshot::read(&mut guard),
        Err(_) => Err(NvStatus(0xffff)),
    };
    // SAFETY: `pci` is the live PCI device token for this open GPU lease.
    unsafe {
        nv_rs_bringup_note(pci, NOTE_GP104_MCLK_TEARDOWN, check::teardown_note(start, end))
    };
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn apply_gm107_gddr5_timings(
    pci: *mut core::ffi::c_void,
    lease: &GpuLease,
    pci_device: u16,
    profile: nv_rs_core::gpu::gm107_gddr5_timings::Gm107Gddr5Profile,
) -> Result<Option<(nv_rs_core::gpu::gm107_gddr5_timings::Gm107Gddr5Snapshot, usize)>, i32> {
    use core::sync::atomic::Ordering;
    use nv_rs_core::gpu::gm107_gddr5_timings as g5;

    if pci_device != g5::K2200_DEVICE_ID {
        return Ok(None);
    }
    let has_pending = gm107_gddr5_has_pending_candidate(pci, lease, pci_device);
    // Fast-path: zero BAR0 reads when Stock and no pending record can match this die.
    if !profile.writes_hardware() && !has_pending {
        return Ok(None);
    }
    // SAFETY: Caller holds the runtime park session for `lease`; BAR0 remains mapped until guard drop.
    let mut guard = match unsafe { lease.lock_register_io() } {
        Ok(g) => g,
        Err(err) => {
            return Err(if has_pending { -5 } else { err });
        }
    };
    let Ok(ident) = read_gm107_die_identity(pci, lease, &mut guard, pci_device) else {
        return if has_pending { Err(-5) } else { Ok(None) };
    };
    // Skip genuinely unsupported boards only after subsystem ID read succeeded without PRI fault.
    if ident.subsys != g5::K2200_SUBSYSTEM_ID {
        return Ok(None);
    }
    if has_pending {
        let pending_entry = {
            let _lock = Gm107Gddr5LockGuard::lock();
            // SAFETY: `GM107_GDDR5_LOCK` serializes exclusive mutable access to `GM107_GDDR5_RECOVERY`.
            let slots = unsafe { &mut *GM107_GDDR5_RECOVERY.0.get() };
            let mut found = None;
            let mut busy = false;
            let mut ambiguous = false;
            for (idx, slot) in slots.iter_mut().enumerate() {
                if !slot.occupied {
                    continue;
                }
                if gm107_die_matches(&slot.ident, &ident) {
                    if slot.pending && !slot.in_recovery {
                        if let Some(snap) = slot.saved {
                            slot.in_recovery = true;
                            found = Some((idx, snap));
                        } else {
                            busy = true;
                        }
                    } else {
                        busy = true;
                    }
                    break;
                } else if slot.pending && gm107_die_may_match_ambiguous(&slot.ident, &ident) {
                    ambiguous = true;
                }
            }
            if busy {
                Err(-16)
            } else if found.is_some() {
                Ok(found)
            } else if ambiguous {
                Err(-5)
            } else {
                Ok(None)
            }
        }?;
        if let Some((idx, retained)) = pending_entry {
            let ok = g5::restore_gm107_gddr5(&mut guard, &retained).is_ok();
            drop(guard);
            if !ok {
                {
                    let _lock = Gm107Gddr5LockGuard::lock();
                    // SAFETY: `GM107_GDDR5_LOCK` serializes exclusive access; `idx` came from the table enumeration above.
                    let slots = unsafe { &mut *GM107_GDDR5_RECOVERY.0.get() };
                    slots[idx].in_recovery = false;
                }
                // SAFETY: `pci` is the live PCI device token for this open GPU lease.
                unsafe {
                    nv_rs_bringup_note(pci, NOTE_GM107_GDDR5_RESTORE, 0x8000_0001);
                }
                return Err(-5);
            }
            let was_pinned = {
                let _lock = Gm107Gddr5LockGuard::lock();
                // SAFETY: `GM107_GDDR5_LOCK` serializes exclusive access; `idx` came from the table enumeration above.
                let slots = unsafe { &mut *GM107_GDDR5_RECOVERY.0.get() };
                let pinned = slots[idx].module_pinned;
                slots[idx] = EMPTY_GM107_GDDR5_SLOT;
                pinned
            };
            GM107_GDDR5_PENDING_COUNT.fetch_sub(1, Ordering::AcqRel);
            if was_pinned {
                gm107_gddr5_module_put();
            }
            // SAFETY: `pci` is the live PCI device token for this open GPU lease.
            unsafe {
                nv_rs_bringup_note(pci, NOTE_GM107_GDDR5_RESTORE, 0);
            }
            if !profile.writes_hardware() {
                return Ok(None);
            }
            // SAFETY: Caller holds the runtime park session for `lease`; BAR0 remains mapped until guard drop.
            guard = match unsafe { lease.lock_register_io() } {
                Ok(g) => g,
                Err(_) => return Ok(None),
            };
        }
    }
    if !profile.writes_hardware() {
        return Ok(None);
    }
    // No pending recovery debt remains for this die; skip optional timing tuning gracefully
    // if the card lacks a unique identifier or the module is not accepting pins.
    if !gm107_die_has_unique_id(&ident) {
        return Ok(None);
    }
    // Pre-reserve a recovery slot and one THIS_MODULE pin BEFORE any FBPA timing write,
    // matching `RETAINED_GV100_RECOVERY`. On every opened DMA-owning GPU `pci_adapter.c`
    // (`p->dma_module_pin`) already pins `THIS_MODULE` until explicit PCI unbind, and pre-pinning
    // guarantees rollback ownership survives teardown even if unload races with a restore error.
    if !gm107_gddr5_module_get() {
        return Ok(None);
    }
    let slot_idx = {
        let _lock = Gm107Gddr5LockGuard::lock();
        // SAFETY: `GM107_GDDR5_LOCK` serializes exclusive mutable access to `GM107_GDDR5_RECOVERY`.
        let slots = unsafe { &mut *GM107_GDDR5_RECOVERY.0.get() };
        let mut free_idx = None;
        let mut duplicate = false;
        let mut ambiguous = false;
        for (idx, slot) in slots.iter().enumerate() {
            if slot.occupied {
                if gm107_die_matches(&slot.ident, &ident) {
                    duplicate = true;
                    break;
                } else if gm107_die_may_match_ambiguous(&slot.ident, &ident) {
                    ambiguous = true;
                }
            } else if free_idx.is_none() {
                free_idx = Some(idx);
            }
        }
        if duplicate {
            Err(-16)
        } else if ambiguous {
            Err(-5)
        } else if let Some(idx) = free_idx {
            let mut stored_ident = ident;
            copy_uuid16(&mut stored_ident.silicon_uuid, &ident.silicon_uuid);
            slots[idx] = Gm107Gddr5RecoverySlot {
                occupied: true,
                pending: false,
                in_recovery: false,
                module_pinned: true,
                ident: stored_ident,
                saved: None,
            };
            Ok(idx)
        } else {
            Err(-28)
        }
    };
    let slot_idx = match slot_idx {
        Ok(idx) => idx,
        Err(_) => {
            // No pending recovery debt for this die (checked above): skip optional timing tuning
            // gracefully when the table is full or an active non-pending slot conflicts.
            gm107_gddr5_module_put();
            return Ok(None);
        }
    };
    let res = g5::apply_gm107_gddr5(&mut guard, pci_device, ident.subsys, profile);
    drop(guard);
    match res {
        Ok(Some(applied)) => {
            let note = (profile.as_u32() << 24)
                | (u32::from(g5::config3_t0(applied.target_config3)) << 16)
                | (u32::from(g5::config4_t1(applied.target_config4)) << 8)
                | u32::from(g5::config0_trp(applied.target_config0));
            // SAFETY: `pci` is the live PCI device token for this open GPU lease.
            unsafe {
                nv_rs_bringup_note(pci, NOTE_GM107_GDDR5_APPLIED, note);
                nv_rs_bringup_note(pci, NOTE_GM107_GDDR5_CONFIG0, applied.target_config0);
            }
            Ok(Some((applied.snapshot, slot_idx)))
        }
        Ok(None) => {
            gm107_gddr5_release_reserved(slot_idx);
            Ok(None)
        }
        Err(g5::Gm107Gddr5Error::RollbackFailed(snap)) => {
            gm107_gddr5_retain_pending(slot_idx, &snap);
            // SAFETY: `pci` is the live PCI device token for this open GPU lease.
            unsafe {
                nv_rs_bringup_note(pci, NOTE_GM107_GDDR5_RESTORE, 0x8000_0001);
            }
            Err(-5)
        }
        Err(_) => {
            gm107_gddr5_release_reserved(slot_idx);
            Ok(None)
        }
    }
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn restore_gm107_gddr5_timings(
    pci: *mut core::ffi::c_void,
    lease: &GpuLease,
    snap: &nv_rs_core::gpu::gm107_gddr5_timings::Gm107Gddr5Snapshot,
    slot_idx: usize,
) -> Result<(), i32> {
    // SAFETY: Caller holds the runtime park session for `lease`; BAR0 remains mapped until guard drop.
    let mut guard = match unsafe { lease.lock_register_io() } {
        Ok(g) => g,
        Err(err) => {
            gm107_gddr5_retain_pending(slot_idx, snap);
            // SAFETY: `pci` is the live PCI device token for this open GPU lease.
            unsafe {
                nv_rs_bringup_note(pci, NOTE_GM107_GDDR5_RESTORE, 0x8000_0001);
            }
            return Err(err);
        }
    };
    let ok = nv_rs_core::gpu::gm107_gddr5_timings::restore_gm107_gddr5(&mut guard, snap).is_ok();
    drop(guard);
    if ok {
        gm107_gddr5_release_reserved(slot_idx);
    } else {
        gm107_gddr5_retain_pending(slot_idx, snap);
    }
    // SAFETY: `pci` is the live PCI device token for this open GPU lease.
    unsafe {
        nv_rs_bringup_note(
            pci,
            NOTE_GM107_GDDR5_RESTORE,
            if ok { 0 } else { 0x8000_0001 },
        );
    }
    if ok {
        Ok(())
    } else {
        Err(-5)
    }
}

/// Applies opt-in GP100 (Tesla P100 / CMP 100-100) HBM2 clock override (#1, #170).
/// Kept `#[inline(never)]` so the 256-byte BDF map buffer stays out of the caller's frame.
#[inline(never)]
fn apply_opt_in_gp100_hbm(
    pci: *mut core::ffi::c_void,
    guard: &mut LockedGpuRegisters,
) -> Gp100HbmTuneOutcome {
    use nv_rs_core::gpu::hbm_clock::{
        effective_hbm_ndiv_for_bdf, set_hbm_ndiv_for_profile, HbmArch, HbmUnlockStatus,
        PROFILE_GP100,
    };
    let global_ndiv = unsafe { nv_rs_p100_hbm_ndiv() };
    let mut map_buf = core::mem::MaybeUninit::<[u8; 256]>::uninit();
    let map_len =
        unsafe { nv_rs_p100_hbm_ndiv_map_copy(map_buf.as_mut_ptr().cast::<u8>(), 256) }.min(256);
    let mut dom = 0u16;
    let mut bus = 0u8;
    let mut dev = 0u8;
    let mut func = 0u8;
    let target = if map_len > 0
        && unsafe { nv_rs_pci_bdf(pci, &mut dom, &mut bus, &mut dev, &mut func) }
    {
        let slice = unsafe { core::slice::from_raw_parts(map_buf.as_ptr().cast::<u8>(), map_len) };
        effective_hbm_ndiv_for_bdf(global_ndiv, slice, dom, bus, dev, func)
    } else if global_ndiv > u32::from(u8::MAX) {
        u8::MAX
    } else {
        global_ndiv as u8
    };
    if target == 0 {
        return Gp100HbmTuneOutcome::Unchanged;
    }
    match set_hbm_ndiv_for_profile(guard, &PROFILE_GP100, target, |us| unsafe {
        nv_rs_os_busy_us(us);
    }) {
        HbmUnlockStatus::Unlocked { from, to, lock_us } => {
            unsafe {
                nv_rs_hbm_clock_arch_log(
                    HbmArch::Gp100.log_id(),
                    PROFILE_GP100.coeff_khz(from),
                    PROFILE_GP100.coeff_khz(to),
                    u32::from(from.ndiv()),
                    u32::from(to.ndiv()),
                    lock_us,
                );
            }
            Gp100HbmTuneOutcome::Tuned { baseline: from }
        }
        HbmUnlockStatus::FailedUnverified { from } => {
            unsafe { nv_rs_bringup_note(pci, NOTE_LEGACY_HBM_RESTORE_FAIL, from.0) };
            Gp100HbmTuneOutcome::FailedUnverified { baseline: from }
        }
        _ => Gp100HbmTuneOutcome::Unchanged,
    }
}

#[derive(Clone, Copy)]
struct RetainedGddr5xBaseline {
    occupied: bool,
    bdf_key: u64,
    owner_gen: u64,
    identity: crate::gpu::LegacyPcieIdentity,
    boot0: u32,
    config3: u32,
    config4: u32,
}

const EMPTY_RETAINED_GDDR5X: RetainedGddr5xBaseline = RetainedGddr5xBaseline {
    occupied: false,
    bdf_key: 0,
    owner_gen: 0,
    identity: crate::gpu::LegacyPcieIdentity {
        dsn: 0,
        silicon_uuid: [0u8; 16],
        boot0: 0,
    },
    boot0: 0,
    config3: 0,
    config4: 0,
};

struct RetainedGddr5xTable(core::cell::UnsafeCell<[RetainedGddr5xBaseline; 16]>);

// SAFETY: All accesses to `RETAINED_GDDR5X_BASELINES` are serialized by `RetainedGddr5xLockGuard`.
unsafe impl Sync for RetainedGddr5xTable {}

static RETAINED_GDDR5X_LOCK: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

struct RetainedGddr5xLockGuard;

impl RetainedGddr5xLockGuard {
    fn lock() -> Self {
        use core::sync::atomic::Ordering;
        while RETAINED_GDDR5X_LOCK
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        Self
    }
}

impl Drop for RetainedGddr5xLockGuard {
    fn drop(&mut self) {
        RETAINED_GDDR5X_LOCK.store(false, core::sync::atomic::Ordering::Release);
    }
}

static RETAINED_GDDR5X_BASELINES: RetainedGddr5xTable =
    RetainedGddr5xTable(core::cell::UnsafeCell::new([EMPTY_RETAINED_GDDR5X; 16]));

fn gddr5x_pci_key(pci: *mut core::ffi::c_void) -> u64 {
    let mut dom = 0u16;
    let mut bus = 0u8;
    let mut dev = 0u8;
    let mut func = 0u8;
    // SAFETY: `pci` is a live PCI handle and out-pointers are valid stack slots.
    if unsafe { nv_rs_pci_bdf(pci, &mut dom, &mut bus, &mut dev, &mut func) } {
        (1u64 << 63)
            | (u64::from(dom) << 16)
            | (u64::from(bus) << 8)
            | (u64::from(dev) << 3)
            | u64::from(func)
    } else {
        (1u64 << 62) | (pci as usize as u64)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RetainedGddr5xLookup {
    None,
    Verified(nv_rs_core::gpu::gddr5x_timings::Gddr5xTimingSnapshot),
    UnresolvedIdentity,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Gddr5xReserve {
    Reserved,
    TableFull,
    UnresolvedIdentity,
}

fn gddr5x_slot_matches_identity(
    slot: &RetainedGddr5xBaseline,
    ident: crate::gpu::LegacyPcieIdentity,
) -> bool {
    slot.occupied
        && slot.identity.is_verifiable()
        && crate::gpu::match_endpoint_identity(slot.identity, ident)
            == crate::gpu::RetainedLegacyPcieMatch::SameVerified
}

fn gddr5x_slot_matches_verified(
    slot: &RetainedGddr5xBaseline,
    ident: crate::gpu::LegacyPcieIdentity,
) -> bool {
    slot.boot0 != 0 && gddr5x_slot_matches_identity(slot, ident)
}

fn gddr5x_slot_is_unresolved(
    slot: &RetainedGddr5xBaseline,
    bdf_key: u64,
    ident: crate::gpu::LegacyPcieIdentity,
) -> bool {
    if !slot.occupied {
        return false;
    }
    if slot.identity.is_verifiable() {
        crate::gpu::match_endpoint_identity(slot.identity, ident)
            == crate::gpu::RetainedLegacyPcieMatch::Unverified
    } else {
        slot.bdf_key == bdf_key
    }
}

fn update_gddr5x_slot_identity(
    slot: &mut RetainedGddr5xBaseline,
    bdf_key: u64,
    owner_gen: u64,
    ident: crate::gpu::LegacyPcieIdentity,
) {
    slot.bdf_key = bdf_key;
    slot.owner_gen = owner_gen;
    if slot.identity.dsn == 0 && ident.dsn != 0 {
        slot.identity.dsn = ident.dsn;
    }
    if nv_rs_core::le::idx::eq(&slot.identity.silicon_uuid, &[0u8; 16])
        && !nv_rs_core::le::idx::eq(&ident.silicon_uuid, &[0u8; 16])
    {
        nv_rs_core::le::idx::copy(&mut slot.identity.silicon_uuid, &ident.silicon_uuid);
    }
    if slot.identity.boot0 == 0 && ident.boot0 != 0 {
        slot.identity.boot0 = ident.boot0;
    }
}

fn clear_gddr5x_slot(slot: &mut RetainedGddr5xBaseline) {
    slot.occupied = false;
    slot.bdf_key = 0;
    slot.owner_gen = 0;
    slot.identity.dsn = 0;
    nv_rs_core::le::idx::zero(&mut slot.identity.silicon_uuid);
    slot.identity.boot0 = 0;
    slot.boot0 = 0;
    slot.config3 = 0;
    slot.config4 = 0;
}

fn reserve_gddr5x_baseline_slot(
    bdf_key: u64,
    owner_gen: u64,
    ident: crate::gpu::LegacyPcieIdentity,
) -> Gddr5xReserve {
    if !ident.is_verifiable() {
        return Gddr5xReserve::UnresolvedIdentity;
    }
    let _lock = RetainedGddr5xLockGuard::lock();
    // SAFETY: `RetainedGddr5xLockGuard` serializes access to `RETAINED_GDDR5X_BASELINES`.
    let slots = unsafe { &mut *RETAINED_GDDR5X_BASELINES.0.get() };
    if slots
        .iter()
        .any(|slot| gddr5x_slot_is_unresolved(slot, bdf_key, ident))
    {
        return Gddr5xReserve::UnresolvedIdentity;
    }
    for slot in slots.iter_mut() {
        if gddr5x_slot_matches_identity(slot, ident) {
            update_gddr5x_slot_identity(slot, bdf_key, owner_gen, ident);
            return Gddr5xReserve::Reserved;
        }
    }
    for slot in slots.iter_mut() {
        if !slot.occupied {
            slot.occupied = true;
            slot.bdf_key = bdf_key;
            slot.owner_gen = owner_gen;
            slot.identity.dsn = ident.dsn;
            nv_rs_core::le::idx::copy(&mut slot.identity.silicon_uuid, &ident.silicon_uuid);
            slot.identity.boot0 = ident.boot0;
            slot.boot0 = 0;
            slot.config3 = 0;
            slot.config4 = 0;
            return Gddr5xReserve::Reserved;
        }
    }
    Gddr5xReserve::TableFull
}

fn release_gddr5x_reservation(ident: crate::gpu::LegacyPcieIdentity, owner_gen: u64) {
    let _lock = RetainedGddr5xLockGuard::lock();
    // SAFETY: `RetainedGddr5xLockGuard` serializes access to `RETAINED_GDDR5X_BASELINES`.
    let slots = unsafe { &mut *RETAINED_GDDR5X_BASELINES.0.get() };
    for slot in slots.iter_mut() {
        if slot.boot0 == 0
            && slot.owner_gen == owner_gen
            && gddr5x_slot_matches_identity(slot, ident)
        {
            clear_gddr5x_slot(slot);
            return;
        }
    }
}

fn retain_gddr5x_baseline_with_identity(
    bdf_key: u64,
    owner_gen: u64,
    ident: crate::gpu::LegacyPcieIdentity,
    snap: nv_rs_core::gpu::gddr5x_timings::Gddr5xTimingSnapshot,
) -> bool {
    if !ident.is_verifiable() || snap.boot0 == 0 {
        return false;
    }
    let _lock = RetainedGddr5xLockGuard::lock();
    // SAFETY: `RetainedGddr5xLockGuard` serializes access to `RETAINED_GDDR5X_BASELINES`.
    let slots = unsafe { &mut *RETAINED_GDDR5X_BASELINES.0.get() };
    for slot in slots.iter_mut() {
        if gddr5x_slot_matches_identity(slot, ident) {
            // Preserve the original factory snapshot if already retained; populate if reserved.
            update_gddr5x_slot_identity(slot, bdf_key, owner_gen, ident);
            if slot.boot0 == 0 {
                slot.boot0 = snap.boot0;
                slot.config3 = snap.config3;
                slot.config4 = snap.config4;
            }
            return true;
        }
    }
    // Never overwrite or shadow an unresolved factory baseline record.
    if slots
        .iter()
        .any(|slot| gddr5x_slot_is_unresolved(slot, bdf_key, ident))
    {
        return false;
    }
    for slot in slots.iter_mut() {
        if !slot.occupied {
            slot.occupied = true;
            slot.bdf_key = bdf_key;
            slot.owner_gen = owner_gen;
            slot.identity.dsn = ident.dsn;
            nv_rs_core::le::idx::copy(&mut slot.identity.silicon_uuid, &ident.silicon_uuid);
            slot.identity.boot0 = ident.boot0;
            slot.boot0 = snap.boot0;
            slot.config3 = snap.config3;
            slot.config4 = snap.config4;
            return true;
        }
    }
    false
}

#[cfg(test)]
fn retain_gddr5x_baseline(
    lease: &GpuLease,
    pci: *mut core::ffi::c_void,
    snap: nv_rs_core::gpu::gddr5x_timings::Gddr5xTimingSnapshot,
) {
    let _ = retain_gddr5x_baseline_with_identity(
        gddr5x_pci_key(pci),
        lease.legacy_pcie_owner_gen(),
        lease.legacy_pcie_endpoint_identity(),
        snap,
    );
}

fn lookup_retained_gddr5x_baseline(
    lease: &GpuLease,
    pci: *mut core::ffi::c_void,
) -> RetainedGddr5xLookup {
    let key = gddr5x_pci_key(pci);
    let ident = lease.legacy_pcie_endpoint_identity();
    let _lock = RetainedGddr5xLockGuard::lock();
    // SAFETY: `RetainedGddr5xLockGuard` serializes access to `RETAINED_GDDR5X_BASELINES`.
    let slots = unsafe { &*RETAINED_GDDR5X_BASELINES.0.get() };
    for slot in slots.iter() {
        if gddr5x_slot_matches_verified(slot, ident) {
            return RetainedGddr5xLookup::Verified(
                nv_rs_core::gpu::gddr5x_timings::Gddr5xTimingSnapshot {
                    boot0: slot.boot0,
                    fbio_broadcast: 0,
                    timing1_refresh: 0,
                    config0: 0,
                    config1: 0,
                    config2: 0,
                    config3: slot.config3,
                    config4: slot.config4,
                },
            );
        }
    }
    if slots
        .iter()
        .any(|slot| gddr5x_slot_is_unresolved(slot, key, ident))
    {
        return RetainedGddr5xLookup::UnresolvedIdentity;
    }
    RetainedGddr5xLookup::None
}

fn clear_retained_gddr5x_baseline(lease: &GpuLease, pci: *mut core::ffi::c_void) {
    let _ = pci;
    let ident = lease.legacy_pcie_endpoint_identity();
    let _lock = RetainedGddr5xLockGuard::lock();
    // SAFETY: `RetainedGddr5xLockGuard` serializes access to `RETAINED_GDDR5X_BASELINES`.
    let slots = unsafe { &mut *RETAINED_GDDR5X_BASELINES.0.get() };
    for slot in slots.iter_mut() {
        if gddr5x_slot_matches_verified(slot, ident) {
            clear_gddr5x_slot(slot);
            return;
        }
    }
}

#[inline(never)]
fn run_pascal_gddr5x_startup_stage(
    lease: &GpuLease,
    pci: *mut core::ffi::c_void,
    guard: &mut LockedGpuRegisters,
) -> Result<(), i32> {
    match lookup_retained_gddr5x_baseline(lease, pci) {
        RetainedGddr5xLookup::Verified(pending) => {
            if nv_rs_core::gpu::gddr5x_timings::restore_baseline(guard, &pending).is_ok() {
                clear_retained_gddr5x_baseline(lease, pci);
            } else {
                return Err(-5);
            }
        }
        RetainedGddr5xLookup::UnresolvedIdentity => {
            // Fail closed when a retained factory baseline cannot be verified for this
            // endpoint: never tune over still-tuned registers and keep the factory record intact.
            return Err(-5);
        }
        RetainedGddr5xLookup::None => {}
    }
    let target = resolve_opt_in_gddr5x_profile(pci);
    if target == nv_rs_core::gpu::gddr5x_timings::Gddr5xTimingProfile::Stock {
        return Ok(());
    }
    let ident = lease.legacy_pcie_endpoint_identity();
    if !ident.is_verifiable() {
        return Ok(());
    }
    let bdf_key = gddr5x_pci_key(pci);
    let owner_gen = lease.legacy_pcie_owner_gen();
    match reserve_gddr5x_baseline_slot(bdf_key, owner_gen, ident) {
        Gddr5xReserve::Reserved => {}
        Gddr5xReserve::TableFull => return Ok(()),
        Gddr5xReserve::UnresolvedIdentity => return Err(-5),
    }
    match apply_opt_in_gddr5x_timings(target, guard) {
        Gddr5xApplyOutcome::Unchanged => {
            release_gddr5x_reservation(ident, owner_gen);
            Ok(())
        }
        Gddr5xApplyOutcome::Applied(snap) => {
            if retain_gddr5x_baseline_with_identity(bdf_key, owner_gen, ident, snap) {
                Ok(())
            } else {
                let _ = nv_rs_core::gpu::gddr5x_timings::restore_baseline(guard, &snap);
                release_gddr5x_reservation(ident, owner_gen);
                Err(-5)
            }
        }
        Gddr5xApplyOutcome::RollbackFailed(snap) => {
            let stored = retain_gddr5x_baseline_with_identity(bdf_key, owner_gen, ident, snap);
            if nv_rs_core::gpu::gddr5x_timings::restore_baseline(guard, &snap).is_ok() {
                clear_retained_gddr5x_baseline(lease, pci);
                release_gddr5x_reservation(ident, owner_gen);
            } else if !stored {
                release_gddr5x_reservation(ident, owner_gen);
            }
            Err(-5)
        }
    }
}

enum Gddr5xApplyOutcome {
    Unchanged,
    Applied(nv_rs_core::gpu::gddr5x_timings::Gddr5xTimingSnapshot),
    RollbackFailed(nv_rs_core::gpu::gddr5x_timings::Gddr5xTimingSnapshot),
}

/// Resolves the effective opt-in GDDR5X timing profile for `pci`.
/// Kept `#[inline(never)]` so the 256-byte BDF map buffer stays out of the caller's frame.
#[inline(never)]
fn resolve_opt_in_gddr5x_profile(
    pci: *mut core::ffi::c_void,
) -> nv_rs_core::gpu::gddr5x_timings::Gddr5xTimingProfile {
    use nv_rs_core::gpu::gddr5x_timings::{Gddr5xTimingProfile, effective_profile_for_bdf};
    // SAFETY: reads read-only module parameter and copies bounded BDF map into local buffer.
    let global_raw = unsafe { nv_rs_gddr5x_timing_profile() };
    let mut map_buf = core::mem::MaybeUninit::<[u8; 256]>::uninit();
    // SAFETY: `map_buf` has capacity 256 bytes and `nv_rs_gddr5x_timing_map_copy` writes at most `cap` bytes.
    let map_len = unsafe { nv_rs_gddr5x_timing_map_copy(map_buf.as_mut_ptr().cast::<u8>(), 256) }
        .min(256);
    let mut dom = 0u16;
    let mut bus = 0u8;
    let mut dev = 0u8;
    let mut func = 0u8;
    // SAFETY: `pci` is a live PCI handle and out-pointers are valid stack slots.
    if map_len > 0 && unsafe { nv_rs_pci_bdf(pci, &mut dom, &mut bus, &mut dev, &mut func) } {
        // SAFETY: `nv_rs_gddr5x_timing_map_copy` initialized the first `map_len` bytes.
        let map_slice =
            unsafe { core::slice::from_raw_parts(map_buf.as_ptr().cast::<u8>(), map_len) };
        effective_profile_for_bdf(global_raw, map_slice, dom, bus, dev, func)
    } else {
        Gddr5xTimingProfile::from_raw(global_raw).unwrap_or(Gddr5xTimingProfile::Stock)
    }
}

/// Applies opt-in Pascal GP102/GP104 GDDR5X runtime memory timings (#171).
#[inline(never)]
fn apply_opt_in_gddr5x_timings(
    target: nv_rs_core::gpu::gddr5x_timings::Gddr5xTimingProfile,
    guard: &mut LockedGpuRegisters,
) -> Gddr5xApplyOutcome {
    use nv_rs_core::gpu::gddr5x_timings::{Gddr5xTimingError, Gddr5xTimingProfile, apply_profile};
    if target == Gddr5xTimingProfile::Stock {
        return Gddr5xApplyOutcome::Unchanged;
    }
    match apply_profile(guard, target) {
        Ok(outcome) => {
            // SAFETY: logging helper takes only scalar values.
            unsafe {
                nv_rs_gddr5x_timing_log(
                    outcome.profile.as_u32(),
                    u32::from(outcome.from_t0),
                    u32::from(outcome.to_t0),
                    u32::from(outcome.from_t1),
                    u32::from(outcome.to_t1),
                );
            }
            Gddr5xApplyOutcome::Applied(outcome.snapshot)
        }
        Err(Gddr5xTimingError::RollbackFailed { baseline }) => {
            Gddr5xApplyOutcome::RollbackFailed(baseline)
        }
        Err(_) => Gddr5xApplyOutcome::Unchanged,
    }
}

/// Resolves `(runtime_engines, bringup_level)` uniformly across GSP-RM, Maxwell/Pascal,
/// and GV100 bring-up: an explicit `bringup=N` (`N > 0`) diagnostic staging request always
/// takes precedence over the default `runtime_engines=1` runtime mode.
#[inline]
unsafe fn resolve_bringup_mode() -> (bool, u32) {
    let bringup_req = unsafe { nv_rs_bringup_level() };
    let runtime = if bringup_req > 0 {
        false
    } else {
        unsafe { nv_rs_runtime_engines() }
    };
    let level = if runtime { 9 } else { bringup_req };
    (runtime, level)
}

/// Emit an open-path trace step (note `0x4c4700f0`) when the `open_trace`
/// module parameter is enabled. Used to time the sequence between the
/// device-node open and the first legacy bring-up note.
fn open_trace_note(pci: *mut core::ffi::c_void, step: u32) {
    if unsafe { nv_rs_open_trace_enabled() } != 0 {
        unsafe { nv_rs_bringup_note(pci, 0x4c47_00f0, step) };
    }
}

/// # Safety
/// A published owner serializes device-node access against destruction of
/// the key storage. This entry runs in sleepable VFS context.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_first_open(key: *const gpu_registry::Key) -> i32 {
    // SAFETY: Caller upholds the `# Safety` contract of `nv_rs_gpu_first_open`;
    // `key` null/alignment checks guard `key.read()` below.
    unsafe {
        if key.is_null()
            || !(key as usize).is_multiple_of(core::mem::align_of::<gpu_registry::Key>())
        {
            return -22;
        }
        let result: Result<(), i32> = (|| {
            let lease = gpu_registry::acquire(key.read())?;
            open_trace_note(lease.pci_token(), 0x02);
            lease.with_open_power(|| {
                open_trace_note(lease.pci_token(), 0x03);
                // Detect architecture from (PMC_BOOT_0, PMC_BOOT_42):
                // - Turing / Ampere / Ada / Hopper / Blackwell -> GSP-RM firmware loader & live RPC session.
                // - Maxwell (GM107-GM206) / Pascal (GP100-GP108) -> pre-GSP legacy_hal bring-up & runtime.
                // - Volta (GV100) -> existing pre-GSP faithful first-open path (100% unchanged).
                let boot = lease.boot()?;
                open_trace_note(lease.pci_token(), 0x04);
                let boot_id =
                    nv_rs_core::gpu::chip_arch::BootId::from_pmc_boot(boot.boot0, boot.boot42);
                if crate::gsp_bringup::is_gsp_rm_arch(&boot_id) {
                    // A GSP-RM card has no pre-GSP stage path, and that path's entry
                    // is the only cold-open caller of the inventory, so record the
                    // read-only registers here. The inventory describes the card,
                    // not the level: `boot_gsp_rm` returns at its level-0 gate
                    // before any other read. When `level > 0`, restore any pending
                    // PCIe baseline first so inventory sees the pre-override view
                    // and an inventory failure cannot bypass restoration.
                    let (_runtime, level) = resolve_bringup_mode();
                    restore_pending_legacy_pcie_if_open_active(&lease, level)?;
                    if nv_rs_hardware_inventory() {
                        log_register_inventory(&lease)?;
                    }
                    return crate::gsp_bringup::boot_gsp_rm(&lease, boot_id, level);
                }
                if let Some(legacy_profile) =
                    nv_rs_core::gpu::legacy_hal::chip::profile_for_pmc_boot(boot.boot0, boot.boot42)
                {
                    open_trace_note(lease.pci_token(), 0x05);
                    let (runtime, level) = resolve_bringup_mode();
                    if !legacy_profile.id.is_kepler() {
                        restore_pending_legacy_pcie_if_open_active(&lease, level)?;
                    }
                    #[cfg(not(nv_rs_edu_guest))]
                    if legacy_profile.id == nv_rs_core::gpu::legacy_hal::chip::ChipId::Gm107
                        && nv_rs_core::gpu::gm107_clock_gating::Gm107CgMode::from_param(
                            nv_rs_gm107_cg(),
                        )
                        .is_none()
                    {
                        return Err(-22);
                    }
                    #[cfg(not(nv_rs_edu_guest))]
                    if legacy_profile.id == nv_rs_core::gpu::legacy_hal::chip::ChipId::Gm107
                        && nv_rs_core::gpu::gm107_gddr5_timings::Gm107Gddr5Profile::from_param(
                            nv_rs_gm107_gddr5_profile(),
                        )
                        .is_none()
                    {
                        return Err(-22);
                    }
                    // The legacy pre-GSP path never reaches `run_first_open_stages`,
                    // so this is its only cold-open caller of the inventory. Without it
                    // `hardware_inventory=1` logs nothing on Maxwell or Pascal and
                    // `tools/run_hardware_first_open.py` can never satisfy its
                    // `inventory > 0` pass criterion. No write is made when `level == 0`
                    // or no PCIe baseline is pending; the GV100 firmware container probe
                    // stays in `log_inventory`, where that container is the one consumed.
                    if nv_rs_hardware_inventory() {
                        if legacy_profile.id.is_kepler() {
                            log_kepler_inventory(&lease)?;
                        } else {
                            log_register_inventory(&lease)?;
                        }
                    }
                    #[cfg(not(nv_rs_edu_guest))]
                    if legacy_profile.id.is_pascal() {
                        crate::irq::retry_deferred_cold_irq_closes_for_pci(lease.pci_token())?;
                    }
                    return boot_maxwell_pascal_pre_gsp(&lease, legacy_profile, level, runtime);
                }
                // Opt-in GV100 clock gating (#1803): validated before the cold-IRQ
                // admit and the PMC route writes below, so an invalid value fails
                // with -EINVAL before any hardware is mutated.
                #[cfg(not(nv_rs_edu_guest))]
                let gv100_cg = validated_gv100_cg()?;
                #[cfg(nv_rs_edu_guest)]
                let gv100_cg = 0u32;
                #[cfg(not(nv_rs_edu_guest))]
                crate::irq::retry_deferred_cold_irq_closes_for_pci(lease.pci_token())?;
                #[cfg(not(nv_rs_edu_guest))]
                let reserved_slot = crate::irq::reserve_deferred_close_slot(lease.pci_token())?;
                let (pci_token, _irq) = {
                    let mut guard = lease.lock_register_io()?;
                    let pci_token = guard.pci_token();
                    device_software::admit_cold_irq(&lease, &mut guard)?;
                    #[cfg(not(nv_rs_edu_guest))]
                    let irq = ColdRegistration::register_with_slot(&mut guard, reserved_slot)?;
                    #[cfg(nv_rs_edu_guest)]
                    let irq = ColdRegistration::register(&mut guard)?;
                    #[cfg(nv_rs_edu_guest)]
                    if vm_verify_open_irq(guard.pci_token(), irq.mode()) != 0 {
                        return Err(-5);
                    }
                    (pci_token, irq)
                };
                #[cfg(nv_rs_edu_guest)]
                let _ = pci_token;
                #[cfg(not(nv_rs_edu_guest))]
                let _irq_pub = PublishedColdIrq::new(pci_token, _irq);
                runtime_threads::with(|registry| {
                    let mut services = ThreadServices::new(UnavailableDiagnostics);
                    let mut current = registry
                        .enter(
                            nv_rs_core::gpu::thread_timeout::NODE_DEVICE_INIT,
                            nv_rs_gpu_first_open as *const () as u64,
                            &mut services,
                        )
                        .map_err(status_errno)?
                        .ok_or(-95)?;
                    let _api = ApiGuard::acquire();
                    let mut guard = lease.lock_register_io()?;
                    #[cfg(nv_rs_edu_guest)]
                    let prepared = device_software::prepare_edu(&lease, &mut guard);
                    #[cfg(not(nv_rs_edu_guest))]
                    let prepared = device_software::prepare(&lease, &mut guard);
                    prepared.map_err(|error| error.kernel)?;
                    configure_timeout_with(&lease, &mut guard, |owner, view| {
                        if !core::ptr::eq(owner, current.registry()) {
                            return Err(-19);
                        }
                        initialize_timeout(view, &mut current, &mut services)
                    })?;
                    drop(guard);
                    let inventory = nv_rs_hardware_inventory();
                    let (runtime, level) = resolve_bringup_mode();
                    run_first_open_stages(&lease, inventory, runtime, level, gv100_cg)
                })?
            })?
        })();
        result.map_or_else(|error| error, |()| 0)
    }
}

/// The PMU readiness wrappers below are the native-codegen audit's targets (`codegen_audit.rs`,
/// `tools/check_native_codegen.py`): the module itself does not call them.
#[cfg(feature = "codegen_audit")]
#[derive(Debug)]
#[allow(
    dead_code,
    reason = "the payloads are the cause, kept for `Debug`; the audit only compiles the wrappers"
)]
pub(crate) enum PmuWaitError {
    Device(device_software::Error),
    TimeoutAssociation(timeout_runtime::Error),
    Service(NvStatus),
}

/// Drive PMU readiness with the actual timeout record for this locked GPU.
/// # Safety
/// The caller owns the startup phase, same-GPU PMU lifecycle, IRQ dispatcher
/// and any firmware storage. Providers must not reacquire the operation lock.
#[cfg(feature = "codegen_audit")]
pub(crate) unsafe fn wait_pmu_ready(
    lease: &GpuLease,
    guard: &mut LockedGpuRegisters,
    services: &mut dyn pmu_wait::Services,
    io: &mut dyn timeout::Io,
    mode: pmu_wait::Mode,
) -> Result<ExecutedStatus, PmuWaitError> {
    unsafe {
        let data = pmu_timeout_data(lease, guard)?;
        pmu_wait::wait(services, io, &data, mode).map_err(PmuWaitError::Service)
    }
}

#[cfg(feature = "codegen_audit")]
unsafe fn pmu_timeout_data(
    lease: &GpuLease,
    guard: &mut LockedGpuRegisters,
) -> Result<timeout::Data, PmuWaitError> {
    unsafe {
        device_software::with(lease, guard, |mut view| {
            view.with_timeout_data(|data| timeout::Data {
                default_us: data.default_us,
                default_flags: data.default_flags,
                gpu: data.gpu,
            })
        })
        .map_err(PmuWaitError::Device)?
        .map_err(PmuWaitError::TimeoutAssociation)
    }
}

/// # Safety
/// The supplied startup owns the serialized services for this GPU for the
/// duration of the wait. Its callbacks must not reacquire the GPU operation lock.
#[cfg(feature = "codegen_audit")]
pub(crate) unsafe fn wait_pmu_startup<O: PmuStartupOwner + ?Sized>(
    lease: &GpuLease,
    guard: &mut LockedGpuRegisters,
    startup: &mut PmuStartup<'_, '_, '_, O>,
    io: &mut dyn timeout::Io,
    mode: pmu_wait::Mode,
) -> Result<ExecutedStatus, PmuWaitError> {
    unsafe {
        if !lease.matches_pci(startup.pci_token()) {
            return Err(PmuWaitError::Service(NvStatus(0x40)));
        }
        wait_pmu_ready(lease, guard, startup, io, mode)
    }
}

/// # Safety
/// Same GPU and serialization contract as the startup wait. The completion
/// receiver must remain valid if the command remains in flight after an error.
#[cfg(feature = "codegen_audit")]
pub(crate) unsafe fn submit_pmu_sync<O: PmuStartupOwner + ?Sized>(
    lease: &GpuLease,
    guard: &mut LockedGpuRegisters,
    startup: &mut PmuStartup<'_, '_, '_, O>,
    io: &mut dyn timeout::Io,
    request: pmu_sequence::Request<'_>,
    timeout_us: u32,
    flags: u32,
) -> Result<Result<pmu_sequence::Submitted, pmu_sequence::Error>, PmuWaitError> {
    unsafe {
        if !lease.matches_pci(startup.pci_token()) {
            return Err(PmuWaitError::Service(NvStatus(0x40)));
        }
        let data = pmu_timeout_data(lease, guard)?;
        let mut deadline =
            timeout::Token::start(io, &data, timeout_us, flags).map_err(PmuWaitError::Service)?;
        Ok(startup.submit_sync(io, &data, &mut deadline, request))
    }
}

/// Note codes for PM suspend/resume hardware health checks.
const NOTE_PM_ALIVE: u32 = 0x504d_0001;
const NOTE_PM_LOST: u32 = 0x504d_00ee;

/// Validate `PMC_BOOT_0` readback against the probed GPU identity.
/// Mirrors 580.178.04 `nv_check_gpu_state` (`nv.c:4336-4341`): `0xffff_ffff`
/// or a mismatched `PMC_BOOT_0` reports `-ENODEV` (`NV_ERR_GPU_IS_LOST`).
pub const fn verify_boot0_alive(expected_boot0: u32, observed_boot0: u32) -> Result<(), i32> {
    if observed_boot0 == u32::MAX || observed_boot0 == 0 || observed_boot0 != expected_boot0 {
        Err(-19)
    } else {
        Ok(())
    }
}

/// Verify BAR0 `PMC_BOOT_0` is reachable and matches the probed chip across
/// S3/S4 suspend/resume and RTD3 runtime resume.
/// # Safety
/// `storage` is a live `KernelGpu` owned by the PCI driver.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_pm_verify_alive(storage: *mut crate::gpu::KernelGpu) -> i32 {
    unsafe {
        let lease = match GpuLease::acquire_pinned(storage) {
            Ok(lease) => lease,
            Err(err) => return err,
        };
        let expected = match lease.boot() {
            Ok(boot) => boot.boot0,
            Err(err) => return err,
        };
        let mut guard = match lease.lock_register_io() {
            Ok(guard) => guard,
            Err(err) => return err,
        };
        let observed = match guard.read(0x0000_0000) {
            Ok(val) => val,
            Err(err) => return err,
        };
        match verify_boot0_alive(expected, observed) {
            Ok(()) => {
                // Check NV_PBUS_VBIOS_SCRATCH(4) (0x1410) bit 6 (devinit completed) on resume
                // so cold-POSTed GPUs after D3cold/S3 are flagged for full re-init.
                let vbios_scratch = guard.read(0x0000_1410).unwrap_or(0);
                let devinit_done = (vbios_scratch & (1 << 6)) != 0;
                nv_rs_bringup_note(
                    guard.pci_token(),
                    NOTE_PM_ALIVE,
                    if devinit_done { observed } else { observed | 1 },
                );
                // Checked at every resume and before a runtime suspend, which may cut the power.
                if let Ok(identity) = lease.pci_identity() {
                    nv_rs_core::gpu::gp100_cold_post::DeviceLatch::new(identity.domain_bus_device())
                        .retire_if_started(|register| guard.read(register));
                }
                0
            }
            Err(err) => {
                nv_rs_bringup_note(guard.pci_token(), NOTE_PM_LOST, observed);
                err
            }
        }
    }
}

#[cfg(test)]
mod pm_verify_tests {
    use super::{
        fixture_live_dma, fixture_mmio_disable, fixture_mmio_enable, fixture_mmio_get,
        fixture_mmio_set,
        fixture_mmio_fail_read_nth, fixture_mmio_writes, fixture_mmio_after_reads_seen_count,
        fixture_module_pins,
        fixture_pci_close, fixture_pci_create, fixture_pci_remove, fixture_pci_set_dsn,
        fixture_register_accesses,
        fixture_gpu_owner_destroy, fixture_gpu_owner_lock, fixture_gpu_owner_retry,
        fixture_gpu_owner_unlock,
        run_first_open_stages, verify_boot0_alive, StageOwner, FIRST_OPEN_INIT_LOAD,
        PRE_INIT_CONTINUED, PRE_INIT_DEVINIT_ENTERED,
        fixture_gp100_cold_post_set, fixture_mmio_halt_on_write,
        run_legacy_acr_hs_falcon,
    };
    use crate::gpu::{self, DevinitProgress, ProbeInfo};
    use nv_rs_core::gpu::legacy_hal::chip::ChipId;
    use core::{ffi::c_void, mem::MaybeUninit};
    use nv_rs_abi::NvStatus;
    use std::sync::atomic::Ordering;

    struct MmioFixture;
    impl Drop for MmioFixture {
        fn drop(&mut self) {
            // SAFETY: the fixture exclusively owns this test register map.
            unsafe { fixture_mmio_disable() };
        }
    }
    struct GpuFixture {
        mmio: MmioFixture,
        pci: *mut c_void,
        raw: *mut gpu::KernelGpu,
    }
    impl GpuFixture {
        fn new(progress: DevinitProgress, posted: u32) -> Self {
            Self::new_with_boot(progress, posted, 0x1370_0000)
        }
        fn new_with_boot(progress: DevinitProgress, posted: u32, boot_family: u32) -> Self {
            Self::new_board(progress, posted, boot_family, 0x1c81)
        }
        fn new_board(progress: DevinitProgress, posted: u32, boot_family: u32, device: u16) -> Self {
            // SAFETY: this fixture owns fresh PCI and pinned GPU test storage.
            unsafe {
                fixture_mmio_enable();
                let boot0 = boot_family | 0xa1;
                fixture_mmio_set(0, boot0);
                fixture_mmio_set(0x2240c, posted);
                fixture_mmio_set(0x100ce0, 0x209);
                fixture_mmio_set(0x1140, 0x8c00_01fe);
                fixture_mmio_set(0x122310, 0x800);
                fixture_mmio_set(0x12232c, 0x800);
                fixture_mmio_set(0x1100, 0);
                fixture_mmio_set(0x9084, 0);
                let pci = fixture_pci_create();
                assert!(!pci.is_null());
                let storage = Box::into_raw(Box::new(MaybeUninit::<gpu::KernelGpu>::uninit()));
                let info = ProbeInfo {
                    vendor: 0x10de,
                    device,
                    subvendor: 0x10de,
                    subdevice: 0,
                    boot0,
                    boot1: 0,
                    boot42: boot_family,
                };
                assert_eq!(
                    gpu::nv_rs_gpu_prepare_owned(
                        pci,
                        &info,
                        storage.cast(),
                        storage.cast(),
                        Some(fixture_gpu_owner_destroy),
                        Some(fixture_gpu_owner_retry),
                        Some(fixture_gpu_owner_lock),
                        Some(fixture_gpu_owner_unlock),
                    ),
                    0
                );
                let raw = storage.cast::<gpu::KernelGpu>();
                let lease = gpu::GpuLease::acquire_pinned(raw).unwrap();
                let guard = lease.lock_register_io().unwrap();
                guard.devinit_progress().set(progress);
                drop(guard);
                drop(lease);
                Self { mmio: MmioFixture, pci, raw }
            }
        }

        fn lease(&self) -> gpu::GpuLease {
            // SAFETY: the fixture retains the GPU's base reference for its lifetime.
            unsafe { gpu::GpuLease::acquire_pinned(self.raw).unwrap() }
        }

        fn writes(&self) -> u32 {
            // SAFETY: the fixture reads its isolated MMIO write counter.
            unsafe { fixture_mmio_writes() }
        }

        fn live_dma(&self) -> u32 {
            // SAFETY: the fixture reads its isolated DMA mock counter.
            unsafe { fixture_live_dma() }
        }
    }
    impl Drop for GpuFixture {
        fn drop(&mut self) {
            // SAFETY: no leases remain; this retires and releases the test GPU once.
            unsafe {
                gpu::nv_rs_gpu_mark_removed(self.raw);
                fixture_pci_remove(self.pci);
                gpu::nv_rs_gpu_release_driver(self.raw);
                assert_eq!(fixture_pci_close(self.pci), 0);
                drop(Box::from_raw(self.raw.cast::<MaybeUninit<gpu::KernelGpu>>()));
                let _ = &self.mmio;
            }
        }
    }

    /// A Maxwell start that finds an earlier session's engines unconfirmed must end before it
    /// writes a register: the GM107 netlist boot further down resets PGRAPH.
    #[test]
    fn legacy_start_with_retained_engines_ends_before_any_register_write() {
        use nv_rs_core::gpu::legacy_hal::chip::{profile_for_chip, ChipId};
        unsafe extern "C" {
            safe fn nv_rs_test_pci_gpu_id_set(gpu_id: u32);
        }
        const GPU: u32 = 0x4200;

        let _pool = crate::rmapi_node::lock_test_engine_pool();
        let engines = crate::rmapi_node::test_engine_pool();
        let gpu = GpuFixture::new_with_boot(DevinitProgress::Fresh, 0, 0x1170_0000);
        let lease = gpu.lease();
        let start = || {
            let before = gpu.writes();
            let result = super::boot_maxwell_pascal_pre_gsp_inner(
                &lease,
                profile_for_chip(ChipId::Gm107),
                1,
                true,
                None,
            );
            (result, gpu.writes() - before)
        };

        nv_rs_test_pci_gpu_id_set(GPU);
        // SAFETY: the pool lock makes this test the only user of the engines.
        unsafe { (&mut *engines).set_test_unmap_recovery(GPU) };
        let refused = start();
        // SAFETY: as above.
        unsafe { (&mut *engines).clear_test_engine() };
        // Control: with nothing retained the same start writes registers and gets as far as the
        // activation, which this fixture has no RM node for.
        let (control, control_writes) = start();
        nv_rs_test_pci_gpu_id_set(u32::MAX);

        assert_eq!(refused, (Err(-16), 0));
        assert_eq!(control, Err(-19));
        assert_ne!(control_writes, 0);
    }

    /// A Pascal start enables the replayable fault interrupt early. When it fails after that, no
    /// runtime stop follows, so it has to mask the interrupt again itself.
    #[test]
    fn failed_pascal_start_masks_the_replayable_fault_interrupt_again() {
        use nv_rs_core::gpu::legacy_hal::{
            chip::{profile_for_chip, ChipId},
            mmu_v2_pascal::{
                NV_PMC_INTR_EN_CLEAR_0, NV_PMC_INTR_EN_SET_0, NV_PMC_INTR_REPLAYABLE_FAULT_BIT,
            },
            pre_gsp_boot::NV_PGRAPH_PRI_FECS_CTXSW_MAILBOX_0,
        };

        let _pool = crate::rmapi_node::lock_test_engine_pool();
        // The context-size read of the start fails, or the start gets as far as the activation,
        // which this fixture has no RM node for. A diagnostic start keeps the interrupt on.
        for (runtime, fail_ctx_size, error) in
            [(true, true, -5), (true, false, -19), (false, true, -5)]
        {
            let gpu = GpuFixture::new_with_boot(DevinitProgress::Fresh, 0, 0x1370_0000);
            // SAFETY: the fixture exclusively owns this test register map. The
            // synthetic PCIe fixture has no real link, so seed a settled Gen3
            // link before the override runs; this test exercises interrupt
            // cleanup, not PCIe training.
            unsafe {
                fixture_mmio_set(
                    u64::from(nv_rs_core::gpu::pcie_bif::NV_XVE_LINK_CONTROL_STATUS),
                    (16 << 20) | (3 << 16),
                );
                fixture_mmio_set(
                    u64::from(nv_rs_core::gpu::pcie_bif::NV_XVE_LINK_CONTROL_STATUS_2),
                    3,
                );
                fixture_mmio_set(
                    u64::from(nv_rs_core::gpu::pcie_bif::NV_XVE_LINK_SPEED_CONTROL),
                    0x0064_0003,
                );
            }
            if fail_ctx_size {
                // SAFETY: the fixture exclusively owns this test register map.
                unsafe {
                    fixture_mmio_fail_read_nth(u64::from(NV_PGRAPH_PRI_FECS_CTXSW_MAILBOX_0), 1)
                };
            }
            let result = super::boot_maxwell_pascal_pre_gsp_inner(
                &gpu.lease(),
                profile_for_chip(ChipId::Gp107),
                1,
                runtime,
                None,
            );
            // SAFETY: as above; these read back what the start stored last.
            let (set, clear) = unsafe {
                (
                    fixture_mmio_get(u64::from(NV_PMC_INTR_EN_SET_0)),
                    fixture_mmio_get(u64::from(NV_PMC_INTR_EN_CLEAR_0)),
                )
            };

            assert_eq!(result, Err(error));
            assert_eq!(set, NV_PMC_INTR_REPLAYABLE_FAULT_BIT);
            assert_eq!(
                clear == NV_PMC_INTR_REPLAYABLE_FAULT_BIT,
                runtime,
                "runtime {runtime}, error {error}"
            );
        }
    }

    /// A P100 that reads a memory size, but not as initialized, is refused before the start writes a
    /// register.
    #[test]
    fn a_gp100_with_a_memory_size_but_without_devinit_does_not_start() {
        use nv_rs_core::gpu::legacy_hal::chip::profile_for_chip;

        let _pool = crate::rmapi_node::lock_test_engine_pool();
        let start = |posted| {
            let gpu = GpuFixture::new_with_boot(DevinitProgress::Fresh, posted, 0x1300_0000);
            let before = gpu.writes();
            let result = super::boot_maxwell_pascal_pre_gsp_inner(
                &gpu.lease(),
                profile_for_chip(ChipId::Gp100),
                1,
                true,
                None,
            );
            (result, gpu.writes() - before)
        };

        for posted in [0, u32::MAX, 0xbadf_5040] {
            assert_eq!(start(posted), (Err(-5), 0), "{posted:#x}");
        }
        // Control: an initialized card gets as far as the activation, which this fixture has no RM
        // node for.
        let (control, writes) = start(2);
        assert_eq!(control, Err(-19));
        assert_ne!(writes, 0);
    }

    /// A fixture GPU at bus 0x7a and `slot` that `gp100_cold_post` started, with its latch.
    fn started_p100(slot: u32) -> (GpuFixture, nv_rs_core::gpu::gp100_cold_post::DeviceLatch) {
        use nv_rs_core::gpu::gp100_cold_post::{DeviceLatch, Latch};
        let gpu = GpuFixture::new_with_boot(DevinitProgress::Fresh, 2, 0x1300_0000);
        // SAFETY: nothing else refers to this fixture's GPU yet.
        unsafe { assert_eq!(gpu::nv_rs_gpu_set_probe_identity(gpu.raw, 0, 0x7a, slot, 0, 0), 0) };
        let mut latch = DeviceLatch::new(gpu.lease().pci_identity().unwrap().domain_bus_device());
        assert!(latch.claim());
        latch.finish(true);
        (gpu, latch)
    }

    /// Only the PM core's resume from a system sleep lets a P100 that `gp100_cold_post` started
    /// be started again: not runtime suspend, a sleep that was rolled back, or the way back after
    /// a suspend that failed.
    #[test]
    fn only_a_system_resume_releases_the_cold_start_latch() {
        use nv_rs_core::gpu::gp100_cold_post::Latch;
        const STANDBY: u32 = 1;
        let (gpu, mut latch) = started_p100(3);
        let parked = std::sync::atomic::AtomicBool::new(false);
        let none = core::ptr::null_mut();
        // SAFETY: the fixture's GPU and `parked` outlive the calls.
        unsafe {
            assert_eq!(gpu::nv_rs_gpu_pm_runtime_suspend(gpu.raw, false, &parked), 1);
            assert_eq!(gpu::nv_rs_gpu_pm_runtime_resume(gpu.raw, none), 1);
            assert_eq!(latch.attempted(), Some(true));

            assert_eq!(gpu::nv_rs_gpu_pm_suspend_begin(gpu.raw, STANDBY, true, none), 1);
            gpu::nv_rs_gpu_pm_suspend_rollback(gpu.raw);
            assert_eq!(gpu::nv_rs_gpu_pm_resume_begin(gpu.raw, none, none), 0);
            assert_eq!(latch.attempted(), Some(true));

            // `nv_rs_pm_do_suspend` after an error on the way down.
            assert_eq!(gpu::nv_rs_gpu_pm_suspend_begin(gpu.raw, STANDBY, true, none), 1);
            assert_eq!(gpu::nv_rs_gpu_pm_resume_begin(gpu.raw, none, none), 1);
            gpu::nv_rs_gpu_pm_resume_finish(gpu.raw);
            assert_eq!(latch.attempted(), Some(true));

            gpu::nv_rs_gpu_pm_system_slept(gpu.raw);
        }
        assert_eq!(latch.attempted(), None);
        assert!(latch.claim());
    }

    /// What a sleep allowed ends when the card still reads as started, so that it does not serve
    /// a card that loses its power in a later runtime suspend. A card that does not read as
    /// started keeps it: nobody may have opened it before the runtime suspend.
    #[test]
    fn a_p100_that_kept_its_power_in_a_system_sleep_is_not_started_after_a_later_power_loss() {
        use nv_rs_core::gpu::gp100_cold_post::Latch;
        let (gpu, latch) = started_p100(4);
        for (post, cstatus, left) in [
            (0, 0, None),
            (2, 0, None),
            (0, 0x209, None),
            (u32::MAX, 0x209, None),
            (2, 0xbad0_0200, None),
            (2, 0x209, Some(true)),
        ] {
            // SAFETY: the fixture owns this register map and its GPU.
            unsafe {
                fixture_mmio_set(0x2240c, post);
                fixture_mmio_set(0x100ce0, cstatus);
                gpu::nv_rs_gpu_pm_system_slept(gpu.raw);
                assert_eq!(super::nv_rs_gpu_pm_verify_alive(gpu.raw), 0);
            }
            assert_eq!(latch.attempted(), left, "{post:#x} {cstatus:#x}");
        }
    }

    /// Stands for the function of `pci_adapter.c`, which also waits for the transactions.
    #[unsafe(no_mangle)]
    unsafe extern "C" fn nv_rs_pci_quiesce_dma(pci: *mut c_void) -> i32 {
        unsafe extern "C" {
            fn nv_rs_pci_bus_master(pci: *mut c_void, enabled: bool) -> i32;
        }
        // SAFETY: the caller passes the PCI token of its fixture.
        unsafe { nv_rs_pci_bus_master(pci, false) }
    }

    /// What `start` returns on a GP100 with this PCI device id, and the register writes it made.
    fn with_gp100(
        device: u16,
        start: impl FnOnce(&GpuFixture) -> Result<(), i32>,
    ) -> (Result<(), i32>, u32) {
        let _pool = crate::rmapi_node::lock_test_engine_pool();
        let gpu = GpuFixture::new_board(DevinitProgress::Fresh, 2, 0x1300_0000, device);
        let before = gpu.writes();
        let result = start(&gpu);
        (result, gpu.writes() - before)
    }

    /// The runtime start without the flush page.
    fn start_inner(gpu: &GpuFixture) -> Result<(), i32> {
        use nv_rs_core::gpu::legacy_hal::chip::profile_for_chip;
        let gp100 = profile_for_chip(ChipId::Gp100);
        super::boot_maxwell_pascal_pre_gsp_inner(&gpu.lease(), gp100, 1, true, None)
    }

    fn start_gp100(device: u16) -> (Result<(), i32>, u32) {
        with_gp100(device, start_inner)
    }

    const PCIE_16GB: u16 = 0x15f8;

    /// With `gp100_signed_gr=1` a missing file ends the start before its first register write; only
    /// `boot_maxwell_pascal_pre_gsp` has written the flush page by then, and it takes that back. On
    /// another board, and with every file there, the start is the one of the parameter's value 0.
    #[test]
    fn a_missing_file_of_the_signed_start_ends_it_before_the_card_is_set_up() {
        use crate::gp100_signed_gr::tests::Files;
        const SXM2: u16 = 0x15f9;
        let without = start_gp100(PCIE_16GB);
        assert_ne!(without.1, 0);

        let missing = Files::without_unload_image();
        assert_eq!(missing.installed(|| start_gp100(PCIE_16GB)), (Err(-2), 0));
        assert_ne!(missing.installed(|| start_gp100(SXM2)).1, 0);
        assert_eq!(Files::good().installed(|| start_gp100(PCIE_16GB)), without);
    }

    /// The two writes are the address of the flush page and the 0 that takes it back.
    #[test]
    fn a_missing_file_of_the_signed_start_leaves_no_flush_page() {
        use crate::{
            gp100_signed_gr::tests::{Files, Restore},
            gpu_registry,
        };
        use nv_rs_core::gpu::{
            acr_inputs::FLUSH_ADDRESS_REGISTER, legacy_hal::chip::profile_for_chip,
        };
        let start = |gpu: &GpuFixture| {
            let mut key = gpu_registry::Key::invalid();
            // SAFETY: the fixture's GPU and PCI token outlive the entry, which `_entry` ends.
            let published =
                unsafe { gpu_registry::nv_rs_gpu_registry_publish(gpu.raw, gpu.pci, &mut key) };
            assert_eq!(published, 0);
            let _entry = Restore(|| {
                // SAFETY: the start has given its lease back.
                let retired = unsafe { gpu_registry::nv_rs_gpu_registry_retire(gpu.raw, &key) };
                assert!(retired == 0 || std::thread::panicking());
            });
            let pages = gpu.live_dma();
            let gp100 = profile_for_chip(ChipId::Gp100);
            let result = super::boot_maxwell_pascal_pre_gsp(&gpu.lease(), gp100, 1, true);
            assert_eq!(gpu.live_dma(), pages);
            // SAFETY: the fixture exclusively owns this test register map.
            assert_eq!(unsafe { fixture_mmio_get(FLUSH_ADDRESS_REGISTER.into()) }, 0);
            result
        };
        let missing = Files::without_unload_image();
        assert_eq!(missing.installed(|| with_gp100(PCIE_16GB, start)), (Err(-2), 2));
    }

    /// A start that a missing file ends still puts back the memory clock that an earlier session
    /// left changed.
    #[test]
    fn a_missing_file_of_the_signed_start_does_not_keep_the_memory_clock_changed() {
        use crate::gp100_signed_gr::tests::Files;
        use nv_rs_core::gpu::hbm_clock::{HbmCoeff, CFG_PLL_LOCK, PROFILE_GP100, PTOP_SCAL_NUM_FBPAS};
        const STOCK: HbmCoeff = HbmCoeff(0x0001_3502);
        let start = |gpu: &GpuFixture| {
            // SAFETY: the fixture exclusively owns this test register map.
            unsafe { fixture_mmio_set(PTOP_SCAL_NUM_FBPAS.into(), 16) };
            for &site in PROFILE_GP100.sites {
                // SAFETY: the fixture exclusively owns this test register map.
                unsafe {
                    fixture_mmio_set(PROFILE_GP100.site_cfg(site).into(), CFG_PLL_LOCK);
                    // What the write to all sites leaves in each of them.
                    fixture_mmio_set(PROFILE_GP100.site_coeff(site).into(), STOCK.0);
                }
            }
            gpu.lease().record_gp100_hbm_baseline(STOCK);
            let result = start_inner(gpu);
            // SAFETY: as above.
            let written = unsafe { fixture_mmio_get(PROFILE_GP100.coeff_write_reg.into()) };
            assert_eq!(written, STOCK.0);
            assert_eq!(gpu.lease().gp100_hbm_baseline(), None);
            result
        };
        let missing = Files::without_unload_image();
        assert_eq!(missing.installed(|| with_gp100(PCIE_16GB, start)), (Err(-2), 1));
    }

    fn fail_cold_post() -> Result<(), i32> {
        Err(-5)
    }

    #[test]
    fn bar1_diagnostic_requires_bar2_setup_and_confirmed_runtime_retirement() {
        use super::{bar1_diagnostic_status, bar2_setup};
        use nv_rs_abi::NvStatus;

        assert_eq!(bar1_diagnostic_status(Ok(()), Err(-16)), Err(-16));
        assert_eq!(bar1_diagnostic_status(Ok(()), Ok(())), Ok(()));
        assert_eq!(
            bar1_diagnostic_status(Err(bar2_setup::Error::Register(NvStatus(1))), Ok(())),
            Err(-95)
        );
    }

    #[test]
    fn stage_finishes_teardown_before_returning_runtime_startup_or_retirement_error() {
        for (startup, teardown, expected) in [
            (Ok(()), Ok(()), Err(-16)),
            (Ok(()), Err(-5), Err(-16)),
            (Err(-19), Ok(()), Err(-19)),
            (Err(-19), Err(-5), Err(-19)),
        ] {
            let mut torn_down = false;
            let retirement = super::bar1_bringup::RuntimeRetirement {
                startup,
                error: -16,
                slot: 0,
                engine_retired: false,
            };
            let result = super::finish_stage_teardown(Some(retirement), || {
                torn_down = true;
                teardown
            });
            assert!(torn_down);
            assert_eq!(result, expected);
        }
    }

    /// #1803 review (the never-fatal contract): when one saved baseline cannot
    /// be restored — here a register whose read-back after the restore write
    /// does not answer — the teardown still succeeds and the failure is
    /// carried by the `NOTE_RESTORE` note (the verified count, with bit 31
    /// set). The opt-in provider's restore is a note, not an open error.
    #[cfg(not(nv_rs_edu_guest))]
    #[test]
    fn a_clock_gating_restore_that_does_not_read_back_is_noted_not_fatal() {
        let fixture = GpuFixture::new(DevinitProgress::Fresh, 0);
        let lease = fixture.lease();
        let mut stages = StageOwner::new(&lease, None, 3, false, false, false, 1);
        let mut saved = crate::gv100_objbus_load::SavedRegs::new().expect("kernel heap");
        {
            // SAFETY: the fixture holds a live GPU lease and serializes test access.
            let mut guard = unsafe { lease.lock_register_io().unwrap() };
            let status =
                crate::gv100_objbus_load::load_objbus(&mut guard, core::ptr::null_mut(), &mut saved);
            assert_eq!(status, Ok(NvStatus::OK));
        }
        assert_eq!(saved.len(), 11);
        stages.gv100_objbus_saved = Some(saved);
        // The read-back after the restore write of 0x1900 fails: the fault is
        // armed after the load, so that read-back is the first read of the
        // offset the fixture counts.
        // SAFETY: the fixture exclusively owns this test register map.
        unsafe { fixture_mmio_fail_read_nth(0x1900, 1) };
        crate::rmapi_engine::take_test_notes();
        let result = stages.teardown();
        let notes = crate::rmapi_engine::take_test_notes();
        // Never fatal: the teardown succeeds, and the note carries the ten
        // verified restores with bit 31 set for the one that failed.
        assert_eq!(result, Ok(()));
        assert!(notes.contains(&(crate::gv100_objbus_load::NOTE_RESTORE, 10 | 0x8000_0000)));
    }

    /// The access mask and the line register of I2C port 2.
    #[cfg(not(nv_rs_edu_guest))]
    const INA3221_PORT: (u64, u64) = (0xd7a8, 0xd054);

    /// A GPU with a power sensor on I2C port 2 that no transfer reaches: nothing pulls the lines
    /// low. The returned function polls once, and gives the power, the register accesses, the
    /// register writes, whether the polling goes on, and the notes.
    #[cfg(not(nv_rs_edu_guest))]
    fn silent_ina3221(
        gpu: &GpuFixture,
        chip: nv_rs_core::gpu::legacy_hal::chip::ChipId,
    ) -> impl FnMut(bool) -> (Option<u32>, u32, u32, bool, Vec<(u32, u32)>) {
        unsafe extern "C" {
            fn fixture_mmio_halt_on_write(offset: u64, mask: u32);
            fn fixture_register_accesses() -> u32;
        }
        let (mask, lines) = INA3221_PORT;
        // SAFETY: the fixture exclusively owns this test register map.
        unsafe {
            fixture_mmio_set(mask, 0xcf);
            fixture_mmio_set(lines, 0x33);
            fixture_mmio_halt_on_write(lines, 0x30);
        }
        let mut sensor = Some(nv_rs_core::rmapi::nvml_ctrl::VbiosIna3221 {
            device: 0,
            port: 2,
            addr_7bit: 0x40,
            shunts_fxp8_8: [0x0200; 3],
        });
        let lease = gpu.lease();
        move |first| {
            crate::rmapi_engine::take_test_notes();
            // SAFETY: these read the fixture's own counters.
            let counters = || unsafe { (fixture_register_accesses(), fixture_mmio_writes()) };
            let before = counters();
            let mw = super::poll_cpu_board_power(&lease, chip, &mut sensor, None, first)
                .map(|p| p.mw);
            let after = counters();
            let notes = crate::rmapi_engine::take_test_notes();
            (mw, after.0 - before.0, after.1 - before.1, sensor.is_some(), notes)
        }
    }

    #[cfg(not(nv_rs_edu_guest))]
    #[test]
    fn a_locked_pascal_port_ends_the_board_power_polling_before_any_transfer() {
        use nv_rs_core::gpu::legacy_hal::chip::ChipId;

        let gpu = GpuFixture::new(DevinitProgress::Fresh, 0);
        let mut poll = silent_ina3221(&gpu, ChipId::Gp100);
        // One read, which is the mask, and no write.
        let note = (super::NOTE_LEGACY_INA3221, 0x0240_09cf);
        assert_eq!(poll(true), (None, 1, 0, false, vec![note]));
        assert_eq!(poll(false), (None, 0, 0, false, vec![]));

        // Control: the mask is not looked at before Pascal, so there the same port is tried.
        let mut poll = silent_ina3221(&gpu, ChipId::Gm200);
        let (mw, _, writes, goes_on, notes) = poll(true);
        assert_eq!((mw, goes_on), (None, true));
        assert_ne!(writes, 0);
        assert_eq!(notes, [(super::NOTE_LEGACY_INA3221, 0x0240_0437)]);
    }

    /// The first poll cannot read the mask, tries the port and gets no answer, which may be
    /// temporary. The poll that does read the mask has to end the polling, with the note.
    #[cfg(not(nv_rs_edu_guest))]
    #[test]
    fn a_pascal_port_found_locked_later_ends_the_board_power_polling_with_one_note() {
        use nv_rs_core::gpu::legacy_hal::chip::ChipId;

        let gpu = GpuFixture::new(DevinitProgress::Fresh, 0);
        let mut poll = silent_ina3221(&gpu, ChipId::Gp100);
        // SAFETY: the fixture exclusively owns this test register map.
        unsafe { fixture_mmio_fail_read_nth(INA3221_PORT.0, 1) };
        let (mw, _, writes, goes_on, notes) = poll(true);
        assert_eq!((mw, goes_on), (None, true));
        assert_ne!(writes, 0);
        assert_eq!(notes, [(super::NOTE_LEGACY_INA3221, 0x0240_0437)]);

        let note = (super::NOTE_LEGACY_INA3221, 0x0240_09cf);
        assert_eq!(poll(false), (None, 1, 0, false, vec![note]));
        assert_eq!(poll(false), (None, 0, 0, false, vec![]));
    }

    /// Any other result of a later poll stays without a note, and the polling goes on.
    #[cfg(not(nv_rs_edu_guest))]
    #[test]
    fn an_open_pascal_port_without_an_answer_is_polled_again_without_a_note() {
        use nv_rs_core::gpu::legacy_hal::chip::ChipId;

        let gpu = GpuFixture::new(DevinitProgress::Fresh, 0);
        let mut poll = silent_ina3221(&gpu, ChipId::Gp100);
        // SAFETY: the fixture exclusively owns this test register map.
        unsafe { fixture_mmio_set(INA3221_PORT.0, 0xff) };
        assert_eq!(poll(true).4, [(super::NOTE_LEGACY_INA3221, 0x0240_0437)]);
        for _ in 0..2 {
            let (mw, _, writes, goes_on, notes) = poll(false);
            assert_eq!((mw, goes_on, notes), (None, true, vec![]));
            assert_ne!(writes, 0);
        }
    }

    #[test]
    fn boot0_alive_accepts_exact_match_and_rejects_lost_gpu() {
        const GV100_BOOT0: u32 = 0x1400_00a1;
        assert_eq!(verify_boot0_alive(GV100_BOOT0, GV100_BOOT0), Ok(()));
        assert_eq!(verify_boot0_alive(GV100_BOOT0, u32::MAX), Err(-19));
        assert_eq!(verify_boot0_alive(GV100_BOOT0, 0), Err(-19));
        assert_eq!(verify_boot0_alive(GV100_BOOT0, 0x1680_00a1), Err(-19));
    }

    #[test]
    fn pre_init_retention_error_stops_the_stage_before_init_or_load() {
        let fixture = GpuFixture::new(DevinitProgress::Fresh, 0);
        let lease = fixture.lease();
        let mut stages = StageOwner::new(&lease, None, 1, false, false, false, 0);
        // SAFETY: the fixture holds a live GPU lease and serializes test access.
        stages.guard = Some(unsafe { lease.lock_register_io().unwrap() });
        stages.cold_post_override = Some(fail_cold_post);
        PRE_INIT_CONTINUED.store(0, Ordering::SeqCst);
        let result = stages.run_pre_init();
        assert_eq!(result, Err(NvStatus(0x40)));
        assert_eq!(stages.stage_errno, Some(-5));
        assert_eq!(PRE_INIT_CONTINUED.load(Ordering::SeqCst), 0);
        let mut init_or_load_called = false;
        super::run_init_load_after_pre_init(1, result.map(|_| NvStatus::OK), || {
            init_or_load_called = true
        });
        assert!(!init_or_load_called);
    }

    #[test]
    fn pre_init_retained_progress_refuses_even_with_posted_marker() {
        let fixture = GpuFixture::new(DevinitProgress::DmaRetained, 2);
        let lease = fixture.lease();
        let mut stages = StageOwner::new(&lease, None, 1, false, false, false, 0);
        // SAFETY: the fixture holds a live GPU lease and serializes test access.
        stages.guard = Some(unsafe { lease.lock_register_io().unwrap() });
        let writes_before = fixture.writes();
        let dma_before = fixture.live_dma();
        PRE_INIT_CONTINUED.store(0, Ordering::SeqCst);
        PRE_INIT_DEVINIT_ENTERED.store(0, Ordering::SeqCst);
        assert_eq!(stages.run_pre_init(), Err(NvStatus(0x40)));
        assert_eq!(stages.stage_errno, Some(-5));
        assert_eq!(fixture.writes(), writes_before);
        assert_eq!(fixture.live_dma(), dma_before);
        assert_eq!(PRE_INIT_CONTINUED.load(Ordering::SeqCst), 0);
        assert_eq!(PRE_INIT_DEVINIT_ENTERED.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn pre_init_marker_changes_follow_admission_and_callee_recheck() {
        use super::{fixture_mmio_after_reads, fixture_mmio_fail_read_nth};
        let post = nv_rs_core::gpu::vbios_devinit::REG_DEVINIT_COMPLETED as u64;
        let scratch = nv_rs_core::gpu::acr_inputs::SCRATCH_BASE as u64;
        for (name, state, caller_scratch, caller_post, callee_post, expected, callee_entered) in [
            ("clear to set", DevinitProgress::Fresh, 0, 0, 2, -2, true),
            ("clear to invalid", DevinitProgress::Fresh, 0, 0, u32::MAX, -5, true),
            ("set scratch to clear", DevinitProgress::Fresh, 1, 0, 0, -2, false),
            ("unreadable scratch to clear", DevinitProgress::Fresh, 0, 0, 0, -2, false),
            ("unconfirmed scratch set", DevinitProgress::PostUnconfirmed, 1, 0, 0, -5, true),
        ] {
            let fixture = GpuFixture::new(state, caller_post);
            // SAFETY: configure only this fixture's isolated MMIO map; the value changes after
            // the caller's first marker read, before the callee's re-read.
            unsafe {
                fixture_mmio_set(scratch, caller_scratch);
                fixture_mmio_after_reads(post, 2, callee_post);
                if name == "unreadable scratch to clear" {
                    fixture_mmio_fail_read_nth(scratch, 1);
                }
            }
            let lease = fixture.lease();
            let mut stages = StageOwner::new(&lease, None, 1, false, false, false, 0);
            // SAFETY: the fixture holds a live GPU lease and serializes register access.
            stages.guard = Some(unsafe { lease.lock_register_io().unwrap() });
            let _ = stages.run_pre_init();
            assert_eq!(stages.stage_errno, Some(expected), "case={name}");
            // SAFETY: this reads the isolated MMIO fixture's scheduled-read counter.
            let marker_reads = unsafe { fixture_mmio_after_reads_seen_count() };
            assert_eq!(marker_reads == 2, callee_entered, "callee entry: {name}");
            assert_eq!(fixture.live_dma(), 0, "missing firmware must not allocate DMA: {name}");
        }
    }

    /// A firmware pack with one ACR image for `chip` (4 bytes of code, 4 of data) and its header,
    /// which says `[code size, data offset, data size]`.
    fn acr_pack(chip: ChipId, [code, data_at, data]: [u8; 3]) -> Vec<u8> {
        let bundle = chip.acr_firmware_bundles().unwrap().0;
        let image = [0x11u8, 0x11, 0x11, 0x11, 0x22, 0x22, 0x22, 0x22];
        let mut header = [0u8; 36];
        // Code at 0, no signed code.
        for (at, value) in [(4usize, code), (8, data_at), (12, data)] {
            header[at] = value;
        }
        let mut bytes = nv_rs_core::gpu::firmware_pack::MAGIC.to_vec();
        for word in [nv_rs_core::gpu::firmware_pack::VERSION, 2] {
            bytes.extend_from_slice(&word.to_le_bytes());
        }
        bytes.extend_from_slice(&[0; 32]);
        let mut at = 48 + 2 * 64;
        for (descriptor, tag, stored) in [(1u32, 0x23u32, &image[..]), (2, 0x18, &header[..])] {
            let len = stored.len() as u32;
            for word in [descriptor, bundle, tag, len, len, 0, at, 0] {
                bytes.extend_from_slice(&word.to_le_bytes());
            }
            bytes.extend_from_slice(&[0; 32]);
            at += len;
        }
        bytes.extend_from_slice(&image);
        bytes.extend_from_slice(&header);
        bytes
    }

    const PMU: u64 = 0x0010_a000;
    const PMC: u64 = 0x200;

    /// Runs the ACR image of `chip` on the PMU, which the fixture halts at its start.
    fn run_acr_on_pmu(chip: ChipId, cold_post: bool, pmc: u32) -> Result<u32, i32> {
        run_acr_pack_on_pmu(chip, cold_post, pmc, &acr_pack(chip, [4, 4, 4]))
    }

    fn run_acr_pack_on_pmu(
        chip: ChipId,
        cold_post: bool,
        pmc: u32,
        bytes: &[u8],
    ) -> Result<u32, i32> {
        let fixture = GpuFixture::new_with_boot(DevinitProgress::Fresh, 2, 0x1300_0000);
        // SAFETY: configure only this fixture's isolated MMIO map and module option.
        unsafe {
            fixture_mmio_set(PMC, pmc);
            fixture_mmio_halt_on_write(PMU + 0x100, 0x10);
            fixture_gp100_cold_post_set(cold_post);
        }
        let pack = nv_rs_core::gpu::firmware_pack::Pack::parse(bytes).unwrap();
        let lease = fixture.lease();
        // SAFETY: the fixture holds a live GPU lease and serializes register access.
        let mut guard = unsafe { lease.lock_register_io().unwrap() };
        let result = run_legacy_acr_hs_falcon(&mut guard, &pack, chip, PMU as u32);
        // SAFETY: back to the default of the module option.
        unsafe { fixture_gp100_cold_post_set(false) };
        result
    }

    /// PMU + 0x084 takes the chip id at the end of the PMU reset, and only there.
    #[test]
    fn a_cold_started_gp100_resets_the_pmu_before_the_acr_upload() {
        let reset_seen = || {
            // SAFETY: this reads the isolated MMIO map, which stays readable after the run.
            unsafe { fixture_mmio_get(PMU + 0x084) == 0x1300_00a1 }
        };
        assert_eq!(run_acr_on_pmu(ChipId::Gp100, true, 0x4000_2020), Ok(0));
        assert!(reset_seen());
        // SAFETY: as above. The PMU is enabled again, and the image was uploaded and started.
        unsafe {
            assert_eq!(fixture_mmio_get(PMC), 0x4000_2020);
            assert_eq!(fixture_mmio_get(PMU + 0x184), 0x1111_1111);
            assert_eq!(fixture_mmio_get(PMU + 0x100), 0x12);
        }
        // Without the option, and on a GM200, nothing changes.
        assert_eq!(run_acr_on_pmu(ChipId::Gp100, false, 0x4000_2020), Ok(0));
        assert!(!reset_seen());
        assert_eq!(run_acr_on_pmu(ChipId::Gm200, true, 0x4000_2020), Ok(0));
        assert!(!reset_seen());
    }

    /// The image has 8 bytes. A header that names more, or a last word that ends beyond it, leaves
    /// the PMU as `gp100_cold_post` left it.
    #[test]
    fn an_acr_header_beyond_its_image_leaves_the_pmu_alone() {
        for sizes in [[12, 4, 4], [4, 4, 8], [4, 12, 0], [4, 7, 1], [4, 5, 3]] {
            let pack = acr_pack(ChipId::Gp100, sizes);
            let result = run_acr_pack_on_pmu(ChipId::Gp100, true, 0x4000_2020, &pack);
            assert_eq!(result, Err(-22), "{sizes:?}");
            for register in [0x084, 0x180, 0x184, 0x1c0, 0x1c4, 0x100, 0x104] {
                // SAFETY: this reads the isolated MMIO map.
                assert_eq!(unsafe { fixture_mmio_get(PMU + register) }, 0, "{register:#x}");
            }
        }
    }

    #[test]
    fn a_failed_pmu_reset_keeps_the_acr_image_off_the_pmu() {
        assert_eq!(run_acr_on_pmu(ChipId::Gp100, true, 0xbadf_1100), Err(-5));
        for register in [0x180, 0x184, 0x1c0, 0x1c4, 0x100, 0x104] {
            // SAFETY: this reads the isolated MMIO map.
            assert_eq!(unsafe { fixture_mmio_get(PMU + register) }, 0, "{register:#x}");
        }
    }

    #[test]
    fn verified_cold_reset_retires_recovery_before_cold_post_result() {
        {
            let uuid = [0x71; 16];
            let fixture = GpuFixture::new_with_boot(DevinitProgress::Fresh, 0, 0x1400_0000);
            let lease = fixture.lease();
            // SAFETY: the fixture retains the GPU owner and this test runs serially.
            let generation = unsafe { gpu::fixture_seed_waiting_gv100_recovery(fixture.raw, uuid) };
            assert!(gpu::fixture_waiting_gv100_recovery(uuid));
            let mut stages = StageOwner::new(&lease, None, 1, false, false, false, 0);
            stages.cold_post_override = Some(fail_cold_post);
            // SAFETY: the fixture holds a live GPU lease and serializes test access.
            stages.guard = Some(unsafe { lease.lock_register_io().unwrap() });
            assert_eq!(stages.run_pre_init(), Err(NvStatus(0x40)));
            assert!(!gpu::fixture_waiting_gv100_recovery(uuid));
            assert!(generation != 0);
        }
        {
            let uuid = [0x72; 16];
            let fixture = GpuFixture::new_with_boot(DevinitProgress::Fresh, 0, 0x1400_0000);
            let lease = fixture.lease();
            // SAFETY: the fixture retains the GPU owner and this test runs serially.
            let generation = unsafe { gpu::fixture_seed_waiting_gv100_recovery(fixture.raw, uuid) };
            let mut stages = StageOwner::new(&lease, None, 1, false, false, false, 0);
            stages.cold_post_override = Some(|| Ok(()));
            // SAFETY: the fixture holds a live GPU lease and serializes test access.
            stages.guard = Some(unsafe { lease.lock_register_io().unwrap() });
            let _ = stages.run_pre_init();
            assert!(!gpu::fixture_waiting_gv100_recovery(uuid));
            assert!(generation != 0);
        }
    }

    #[test]
    fn unverified_reset_does_not_retire_waiting_gv100_recovery() {
        let uuid = [0x74; 16];
        let fixture = GpuFixture::new_with_boot(DevinitProgress::Fresh, 2, 0x1400_0000);
        let lease = fixture.lease();
        // SAFETY: the fixture retains the owner and this test is serial.
        let generation = unsafe { gpu::fixture_seed_waiting_gv100_recovery(fixture.raw, uuid) };
        let mut stages = StageOwner::new(&lease, None, 1, false, false, false, 0);
        stages.cold_post_override = Some(fail_cold_post);
        // SAFETY: the live fixture lease owns and serializes the GPU's register access.
        stages.guard = Some(unsafe { lease.lock_register_io().unwrap() });
        let _ = stages.run_pre_init();
        assert!(gpu::fixture_waiting_gv100_recovery(uuid));
        assert!(generation != 0);
        assert!(gpu::fixture_retire_gv100_recovery(uuid, generation));
    }

    #[test]
    fn production_late_uuid_paths_retire_before_pmu_retry_and_reservation_import() {
        fn set_test_uuid_fuses() -> [u8; 16] {
            let fields = [0x12345, 0x23456, 0x34567, 0x45678, 0x56789, 0x6789a, 0x789ab];
            for (offset, value) in [
                0x2125c, 0x21260, 0x21264, 0x21268, 0x2126c, 0x21270, 0x21274,
            ]
            .into_iter()
            .zip(fields)
            {
                // SAFETY: the fixture exclusively owns this test's mock PCI register map.
                unsafe { fixture_mmio_set(offset, value) };
            }
            // SAFETY: the fixture exclusively owns this test's mock PCI register map.
            unsafe { fixture_mmio_set(0xa00, 0x1400_0000) };
            nv_rs_core::rmapi::gpu::compute_gpu_uuid_from_fuses(
                fields[0],
                fields[1],
                fields[2],
                fields[3],
                fields[4],
                fields[5],
                fields[6],
                nv_rs_core::gpu::gv100_p0_boost::BOOT0_GV100,
                0x1400_0000,
            )
        }
        fn module_pins() -> u32 {
            // SAFETY: the host fixture exposes an atomic pin counter for assertions only.
            unsafe { fixture_module_pins() }
        }

        assert_eq!(module_pins(), 0);
        {
            let seed = GpuFixture::new_with_boot(DevinitProgress::Fresh, 2, 0x1400_0000);
            // SAFETY: the fixture owns its live GPU and the recovery table is test-serialized.
            let generation = unsafe {
                gpu::fixture_seed_waiting_gv100_recovery(seed.raw, set_test_uuid_fuses())
            };
            assert_ne!(generation, 0);
            assert_eq!(module_pins(), 1);
        }

        {
            let fixture = GpuFixture::new_with_boot(DevinitProgress::Fresh, 0, 0x1400_0000);
            let expected_uuid = set_test_uuid_fuses();
            // Fail the first fuse read during probe; this one-shot fixture fault clears itself.
            // SAFETY: the fixture owns the MMIO map and confines the injected fault to one read.
            unsafe { fixture_mmio_fail_read_nth(0x2125c, 1) };
            assert!(gpu::fixture_waiting_gv100_recovery(expected_uuid));
            // SAFETY: this test exclusively owns the unpublished, initialized GPU storage.
            assert_eq!(unsafe { gpu::nv_rs_gpu_set_probe_identity(fixture.raw, 0, 0, 1, 0, 0) }, 0);
            assert!(gpu::fixture_waiting_gv100_recovery(expected_uuid));
            assert_eq!(module_pins(), 1);

            let lease = fixture.lease();
            // SAFETY: the live lease serializes the production PMU retry path.
            let mut guard = unsafe { lease.lock_register_io().unwrap() };
            let pins_before_retry = module_pins();
            guard.try_claim_retained_gv100_recovery();
            assert!(!gpu::fixture_waiting_gv100_recovery(expected_uuid), "production PMU retry must retire the late-resolved superseded record");
            assert_eq!(module_pins() + 1, pins_before_retry, "production PMU retry must release exactly the retired record pin");
            assert_eq!(guard.retained_gv100_p0(), None, "production PMU retry must not import stale P0 state");
            assert_eq!(guard.retained_gv100_pmu_volt(), None, "production PMU retry must not import stale voltage state");
            assert_eq!(guard.retained_idle_pcie_gen(), None, "production PMU retry must not import stale PCIe state");
        }
        assert_eq!(module_pins(), 0);

        {
            let seed = GpuFixture::new_with_boot(DevinitProgress::Fresh, 2, 0x1400_0000);
            let reserve_uuid = set_test_uuid_fuses();
            // SAFETY: the fixture owns its live GPU and the recovery table is test-serialized.
            let _ = unsafe { gpu::fixture_seed_waiting_gv100_recovery(seed.raw, reserve_uuid) };
            assert_eq!(module_pins(), 1);
        }

        {
            let fixture = GpuFixture::new_with_boot(DevinitProgress::Fresh, 0, 0x1400_0000);
            let expected_uuid = set_test_uuid_fuses();
            // SAFETY: the fixture owns the MMIO map and confines the injected fault to one read.
            unsafe { fixture_mmio_fail_read_nth(0x2125c, 1) };
            let lease = fixture.lease();
            // SAFETY: the live lease serializes the production reservation path.
            let mut guard = unsafe { lease.lock_register_io().unwrap() };
            guard.mark_gv100_verified_cold_reset_seen();
            let pins_before_unreadable_reserve = module_pins();
            assert!(!guard.reserve_gv100_recovery_slot(), "reservation with unreadable UUID must leave the waiting record untouched");
            assert!(gpu::fixture_waiting_gv100_recovery(expected_uuid));
            assert_eq!(module_pins(), pins_before_unreadable_reserve);
            let pins_before_late_reserve = module_pins();
            assert!(guard.reserve_gv100_recovery_slot(), "later production reservation must retire first, then reserve a fresh slot");
            assert!(!gpu::fixture_waiting_gv100_recovery(expected_uuid), "production reservation must retire the late-resolved superseded record");
            assert_eq!(module_pins(), pins_before_late_reserve, "fresh reservation must balance the retired slot pin");
            assert_eq!(guard.retained_gv100_p0(), None, "production reservation must not import stale P0 state");
            assert_eq!(guard.retained_gv100_pmu_volt(), None, "production reservation must not import stale voltage state");
            assert_eq!(guard.retained_idle_pcie_gen(), None, "production reservation must not import stale PCIe state");
            guard.release_clean_gv100_recovery_slot();
            assert_eq!(module_pins() + 1, pins_before_late_reserve);
        }
    }

    #[test]
    fn first_open_passes_pre_init_failure_to_the_init_load_gate() {
        let fixture = GpuFixture::new(DevinitProgress::DmaRetained, 2);
        let _lease = fixture.lease();
        FIRST_OPEN_INIT_LOAD.store(0, Ordering::SeqCst);
        assert_eq!(
            run_first_open_stages(&_lease, false, false, 1, 0),
            Err(-5)
        );
        assert_eq!(FIRST_OPEN_INIT_LOAD.load(Ordering::SeqCst), 0);
    }

    /// #1803: `gv100_cg` values no provider serves fail the open with -EINVAL
    /// in the validation the first-open caller runs before its cold-IRQ admit
    /// and PMC route writes; the served values (0, 1, 2) pass through.
    #[cfg(not(nv_rs_edu_guest))]
    #[test]
    fn gv100_cg_rejects_unserved_values_before_the_open_touches_hardware() {
        use super::validated_gv100_cg;

        unsafe extern "C" {
            safe fn fixture_gv100_cg_set(value: u32);
        }
        for value in [3, 4, u32::MAX] {
            fixture_gv100_cg_set(value);
            assert_eq!(validated_gv100_cg(), Err(-22), "gv100_cg={value}");
        }
        for value in [0, 1, 2] {
            fixture_gv100_cg_set(value);
            assert_eq!(validated_gv100_cg(), Ok(value), "gv100_cg={value}");
        }
        fixture_gv100_cg_set(0);
    }

    #[test]
    fn pmu_i2c_session_admits_only_the_two_gp10x_chips_with_shared_bundles() {
        use super::pascal_pmu_i2c_chip;
        use nv_rs_core::gpu::legacy_hal::chip::ChipId;

        assert!(pascal_pmu_i2c_chip(ChipId::Gp104));
        assert!(pascal_pmu_i2c_chip(ChipId::Gp106));
        for chip in [
            ChipId::Gm107,
            ChipId::Gm108,
            ChipId::Gm200,
            ChipId::Gm204,
            ChipId::Gm206,
            ChipId::Gp100,
            ChipId::Gp102,
            ChipId::Gp107,
            ChipId::Gp108,
        ] {
            assert!(!pascal_pmu_i2c_chip(chip), "{chip:?}");
        }
    }

    #[test]
    fn pascal_cold_post_routing_includes_gp102_through_gp108() {
        use super::pascal_cold_post_chip;
        use nv_rs_core::gpu::legacy_hal::chip::ChipId;

        for chip in [
            ChipId::Gp102,
            ChipId::Gp104,
            ChipId::Gp106,
            ChipId::Gp107,
            ChipId::Gp108,
        ] {
            assert!(pascal_cold_post_chip(chip), "{chip:?}");
        }
        for chip in [
            ChipId::Gm107,
            ChipId::Gm108,
            ChipId::Gm200,
            ChipId::Gm204,
            ChipId::Gm206,
            ChipId::Gp100,
        ] {
            assert!(!pascal_cold_post_chip(chip), "{chip:?}");
        }
    }

    #[cfg(not(nv_rs_edu_guest))]
    #[test]
    fn parked_pmu_power_poll_skips_when_rm_api_busy_and_releases_before_return() {
        use super::poll_parked_pmu_power_with;
        use core::cell::Cell;

        struct MockGuard<'a>(&'a Cell<bool>);
        impl Drop for MockGuard<'_> {
            fn drop(&mut self) {
                self.0.set(false);
            }
        }

        // Busy lock: poll is never invoked and caller gets `None` (skip telemetry update).
        let polled = Cell::new(false);
        let busy = poll_parked_pmu_power_with::<MockGuard<'_>, u32>(
            || None,
            || {
                polled.set(true);
                Some(25_000)
            },
        );
        assert_eq!(busy, None);
        assert!(!polled.get());

        // Free lock: poll executes with lock held and guard is dropped before returning.
        let held = Cell::new(false);
        let observed_held = Cell::new(false);
        let ok = poll_parked_pmu_power_with(
            || {
                held.set(true);
                Some(MockGuard(&held))
            },
            || {
                observed_held.set(held.get());
                Some(27_500)
            },
        );
        assert_eq!(ok, Some(Some(27_500)));
        assert!(observed_held.get());
        assert!(!held.get());

        // Free lock with hardware poll failure: returns `Some(None)` so fail-safe clears power.
        let failed = poll_parked_pmu_power_with(
            || {
                held.set(true);
                Some(MockGuard(&held))
            },
            || None::<u32>,
        );
        assert_eq!(failed, Some(None));
        assert!(!held.get());
    }

    #[test]
    fn gp104_fb_startup_probe_propagates_errors_and_skips_ineligible_paths() {
        use super::probe_gp104_fb_for_startup;
        use crate::devinit_bringup::Gp104FramebufferFacts;
        use nv_rs_core::gpu::gp104_framebuffer::Gp104FramebufferGeometry;
        use nv_rs_core::gpu::legacy_hal::chip::ChipId;

        let sample = Gp104FramebufferFacts {
            ram_type: 8,
            geometry: Gp104FramebufferGeometry {
                bus_width_bits: 256,
                fbp_count: 4,
                fbp_mask: 0xf,
                l2_bytes: 2 * 1024 * 1024,
                ltc_count: 8,
                lts_count: 16,
            },
        };
        let mut called = false;
        assert_eq!(
            probe_gp104_fb_for_startup(false, ChipId::Gp104, true, || {
                called = true;
                Ok(sample)
            }),
            Ok(None)
        );
        assert_eq!(
            probe_gp104_fb_for_startup(true, ChipId::Gp106, true, || {
                called = true;
                Ok(sample)
            }),
            Ok(None)
        );
        assert_eq!(
            probe_gp104_fb_for_startup(true, ChipId::Gp104, false, || {
                called = true;
                Ok(sample)
            }),
            Ok(None)
        );
        assert!(!called);
        assert_eq!(
            probe_gp104_fb_for_startup(true, ChipId::Gp104, true, || Ok(sample)),
            Ok(Some(sample))
        );
        assert_eq!(
            probe_gp104_fb_for_startup(true, ChipId::Gp104, true, || Err(-5)),
            Err(-5)
        );
    }

    #[cfg(not(nv_rs_edu_guest))]
    #[test]
    fn gp100_runtime_flush_requires_verified_baseline_before_register_access() {
        use crate::gpu::{GpuLease, KernelGpu};
        use crate::gsp_quarantine::test_quarantine_lock;
        use nv_rs_core::gpu::hbm_clock::HbmCoeff;

        unsafe extern "C" fn lock(_: *mut c_void) -> i32 { 0 }
        unsafe extern "C" fn done(_: *mut c_void) {}

        let _guard = test_quarantine_lock();
        let info = ProbeInfo {
            vendor: 0x10de, device: 0x15f0, subvendor: 0x10de, subdevice: 0,
            boot0: 0x1300_00a1, boot1: 0, boot42: 0x1300_0000,
        };
        // SAFETY: `fixture_pci_create` returns a fresh test PCI handle owned by this test.
        let pci = unsafe { fixture_pci_create() };
        let (dsn, baseline) = (0x1234_5678_9abc_def0, HbmCoeff(0x0001_3502));
        let mut storage = std::boxed::Box::<KernelGpu>::new_uninit();
        let raw = MaybeUninit::as_mut_ptr(&mut storage);
        let prepare = || {
            // SAFETY: `pci` is live, `raw` is pinned boxed storage, and no other leases exist.
            unsafe {
                assert_eq!(
                    gpu::nv_rs_gpu_prepare_owned(pci, &info, raw, pci, Some(done), Some(done), Some(lock), Some(done)),
                    0
                );
                assert_eq!(gpu::nv_rs_gpu_set_probe_identity(raw, 5, 26, 3, 0, 0), 0);
                GpuLease::acquire_pinned(raw).unwrap()
            }
        };

        // SAFETY: `pci` is live and single-threaded test owns the lease and `raw`.
        unsafe {
            fixture_pci_set_dsn(pci, dsn);
            let lease = prepare();
            let guard = lease.lock_register_io().unwrap();
            assert!(guard.reserve_gp100_hbm_slot());
            lease.record_gp100_hbm_baseline(baseline);
            drop(guard);
            drop(lease);
            gpu::nv_rs_gpu_release_driver(raw);

            fixture_pci_set_dsn(pci, 0);
            let lease = prepare();
            let before = fixture_register_accesses();
            let gp100 = nv_rs_core::gpu::legacy_hal::chip::profile_for_chip(
                nv_rs_core::gpu::legacy_hal::chip::ChipId::Gp100,
            );
            assert_eq!(super::boot_maxwell_pascal_pre_gsp(&lease, gp100, 0, true), Err(-95));
            assert_eq!(super::boot_maxwell_pascal_pre_gsp(&lease, gp100, 1, false), Err(-11));
            assert_eq!(fixture_register_accesses(), before);
            let mut guard = lease.lock_register_io().unwrap();
            let before = fixture_register_accesses();
            assert_eq!(super::prepare_gp100_runtime_flush(0, &mut guard).err(), Some(-11));
            assert_eq!(fixture_live_dma(), 0);
            assert_eq!(fixture_register_accesses(), before);

            super::PascalFlushOwnerStore::prepare(0, &mut guard).unwrap();
            let page = super::PascalFlushPage::allocate(0, &mut guard).unwrap();
            assert!(super::PascalFlushOwnerStore::retain_reserved(page).is_ok());
            let (before, allocations) = (fixture_register_accesses(), fixture_live_dma());
            assert_eq!(allocations, 1);
            assert_eq!(super::prepare_gp100_runtime_flush(0, &mut guard).err(), Some(-11));
            assert_eq!(fixture_register_accesses(), before);
            assert_eq!(fixture_live_dma(), allocations);

            let flags = super::PascalFlushOwnerStore::lock();
            let retained = (&mut *super::PASCAL_FLUSH_OWNERS.0.get())[0].take();
            super::PascalFlushOwnerStore::unlock(flags);
            let Some(super::PascalFlushOwnerState::Retained(mut page)) = retained else {
                panic!("same-owner flush page must remain retained");
            };
            assert_eq!(page.pci, pci);
            page.dma.force_close().unwrap();
            fixture_pci_set_dsn(pci, dsn);
            assert_eq!(guard.refresh_gp100_hbm_baseline(), Ok(Some(baseline)));
            // Populated baseline must still fail closed if live DSN becomes 0 or mismatches.
            fixture_pci_set_dsn(pci, 0);
            assert_eq!(guard.refresh_gp100_hbm_baseline(), Err(-11));
            fixture_pci_set_dsn(pci, dsn ^ 1);
            assert_eq!(guard.refresh_gp100_hbm_baseline(), Err(-11));
            fixture_pci_set_dsn(pci, dsn);
            assert_eq!(guard.refresh_gp100_hbm_baseline(), Ok(Some(baseline)));
            lease.clear_gp100_hbm_baseline();
            drop(guard);
            drop(lease);
            gpu::nv_rs_gpu_release_driver(raw);

            // Cached nonzero probe DSN must not authorize reservation when live DSN drops to 0.
            fixture_pci_set_dsn(pci, dsn);
            assert_eq!(
                gpu::nv_rs_gpu_prepare_owned(pci, &info, raw, pci, Some(done), Some(done), Some(lock), Some(done)),
                0
            );
            assert_eq!(gpu::nv_rs_gpu_set_probe_identity(raw, 5, 26, 4, 0, 0), 0);
            let lease = GpuLease::acquire_pinned(raw).unwrap();
            let guard = lease.lock_register_io().unwrap();
            fixture_pci_set_dsn(pci, 0);
            assert_eq!(guard.refresh_gp100_hbm_baseline(), Ok(None));
            assert!(!guard.reserve_gp100_hbm_slot());
            fixture_pci_set_dsn(pci, dsn);
            assert!(guard.reserve_gp100_hbm_slot());
            lease.release_unused_gp100_hbm_slot();
            drop(guard);
            drop(lease);
            gpu::nv_rs_gpu_release_driver(raw);
            assert_eq!(fixture_pci_close(pci), 0);
        }
    }

    #[test]
    fn unrecovered_pcie_gen_cleanup_fails_closed_before_next_stage() {
        use nv_rs_core::gpu::legacy_hal::chip::ChipId;
        use nv_rs_core::gpu::pcie_bif::PendingLegacyPcieRestore;

        let _legacy_pcie = gpu::legacy_pcie_restore_table();
        // Exercise the production `run_legacy_pcie_gen_stage` control flow on a GP104 fixture:
        // with an unrecovered ASPM baseline persisted on the GPU and a failing BAR0 read,
        // `run_legacy_pcie_gen_stage` must fail closed (`Err(-5)`) before any later stage runs.
        let fixture = GpuFixture::new_with_boot(DevinitProgress::Fresh, 2, 0x1340_00a1);
        let lease = fixture.lease();
        let pending = PendingLegacyPcieRestore {
            xve_aspm: Some(0x3),
            ..PendingLegacyPcieRestore::default()
        };
        lease.record_pending_legacy_pcie_restore(&pending);
        // SAFETY: configure only this fixture's isolated MMIO map to fail the ASPM read once.
        unsafe {
            super::fixture_mmio_fail_read_nth(
                u64::from(nv_rs_core::gpu::pcie_bif::NV_XVE_LINK_CONTROL_STATUS),
                1,
            );
        }
        // SAFETY: the fixture holds a live GPU lease and serializes test access.
        let mut guard = unsafe { lease.lock_register_io().unwrap() };
        assert_eq!(
            super::run_legacy_pcie_gen_stage(&lease, lease.pci_token(), ChipId::Gp104, &mut guard),
            Err(super::LegacyPcieStageError {
                errno: -5,
                memory_restore_gate: super::MemoryRestoreGate::AllowSameBindingOrVerified,
            })
        );
        // Once the transient BAR0 fault clears, the next open recovers the ASPM baseline cleanly
        // and proceeds (`Ok(())`).
        // SAFETY: configure only this fixture's isolated MMIO map with a valid LCS word.
        unsafe {
            fixture_mmio_set(
                u64::from(nv_rs_core::gpu::pcie_bif::NV_XVE_LINK_CONTROL_STATUS),
                (16 << 20) | (1 << 16),
            );
        }
        assert_eq!(
            super::run_legacy_pcie_gen_stage(&lease, lease.pci_token(), ChipId::Gp104, &mut guard),
            Ok(())
        );
        assert!(lease.pending_legacy_pcie_restore().unwrap().is_empty());
    }

    #[test]
    fn legacy_pcie_gen_stage_runs_auto_bif_at_default_and_honors_opt_outs() {
        use nv_rs_core::gpu::legacy_hal::chip::ChipId;
        use nv_rs_core::gpu::pcie_bif::{
            NV_XVE_LINK_CONTROL_STATUS, NV_XVE_LINK_CONTROL_STATUS_2, NV_XVE_PRIV_MISC_2,
            NV_XVE_PRIV_XV_0, NV_XVE_PRIV_XV_BLKCG2_PCIE,
        };

        struct ResetForcePcieGen;
        impl Drop for ResetForcePcieGen {
            fn drop(&mut self) {
                // SAFETY: test-only FFI globals reset to default on exit.
                unsafe {
                    super::fixture_force_pcie_gen_set(0);
                    super::fixture_force_pcie_gen_map_set(core::ptr::null(), 0);
                    super::fixture_pci_bdf_set(0, 0, 0);
                    super::fixture_pci_bdf_fail_set(false);
                }
            }
        }
        let _reset = ResetForcePcieGen;
        // SAFETY: normalize BDF fixture state in case an earlier test mutated it.
        unsafe { super::fixture_pci_bdf_set(0, 0, 0) };

        // Seed a Gen3-capable GP104 with verifiable PCI identity (so `reserve_legacy_pcie_slot`
        // succeeds) already settled at Gen3 so automatic BIF setup applies stock `_nv017632rm`
        // prerequisites without needing hardware retrain emulation.
        let seed_gen3_gp104 = |fixture: &GpuFixture| {
            // SAFETY: fixture exclusively owns this isolated test MMIO map and GPU storage.
            unsafe {
                fixture_pci_set_dsn(fixture.pci, 0x1122_3344_5566_7788);
                assert_eq!(
                    gpu::nv_rs_gpu_set_probe_identity(fixture.raw, 0, 0, 0, 0, 0),
                    0
                );
                fixture_mmio_set(u64::from(NV_XVE_PRIV_XV_BLKCG2_PCIE), 0x1001);
                fixture_mmio_set(u64::from(NV_XVE_LINK_CONTROL_STATUS), (16 << 20) | (3 << 16));
                fixture_mmio_set(u64::from(NV_XVE_LINK_CONTROL_STATUS_2), 1);
                fixture_mmio_set(u64::from(NV_XVE_PRIV_MISC_2), 0);
                fixture_mmio_set(u64::from(NV_XVE_PRIV_XV_0), 0);
            }
        };

        // 1) Global `force_pcie_gen=1` opts out cleanly with zero BAR0 accesses.
        {
            let fixture = GpuFixture::new_with_boot(DevinitProgress::Fresh, 2, 0x1340_00a1);
            seed_gen3_gp104(&fixture);
            // SAFETY: test-only FFI global setter.
            unsafe { super::fixture_force_pcie_gen_set(1) };
            let lease = fixture.lease();
            // SAFETY: fixture holds a live GPU lease.
            let mut guard = unsafe { lease.lock_register_io().unwrap() };
            // SAFETY: read isolated fixture access counter.
            let accesses_before = unsafe { fixture_register_accesses() };
            assert_eq!(
                super::run_legacy_pcie_gen_stage(&lease, lease.pci_token(), ChipId::Gp104, &mut guard),
                Ok(())
            );
            // SAFETY: read isolated fixture access counter.
            assert_eq!(unsafe { fixture_register_accesses() }, accesses_before);
        }

        // 2) Per-BDF `=0`/`=1` opt-outs and BDF lookup failure with non-empty map all fail
        //    closed to `Untouched` with zero BAR0 accesses.
        for (map, fail_bdf) in [
            (b"0000:00:00.0=0".as_slice(), false),
            (b"0000:00:00.0=1".as_slice(), false),
            (b"0000:00:00.0=0".as_slice(), true),
        ] {
            let fixture = GpuFixture::new_with_boot(DevinitProgress::Fresh, 2, 0x1340_00a1);
            seed_gen3_gp104(&fixture);
            // SAFETY: test-only FFI global setters; `map` is valid for the copy call.
            unsafe {
                super::fixture_force_pcie_gen_set(0);
                super::fixture_force_pcie_gen_map_set(map.as_ptr(), map.len());
                super::fixture_pci_bdf_fail_set(fail_bdf);
            }
            let lease = fixture.lease();
            // SAFETY: fixture holds a live GPU lease.
            let mut guard = unsafe { lease.lock_register_io().unwrap() };
            // SAFETY: read isolated fixture access counter.
            let accesses_before = unsafe { fixture_register_accesses() };
            assert_eq!(
                super::run_legacy_pcie_gen_stage(&lease, lease.pci_token(), ChipId::Gp104, &mut guard),
                Ok(())
            );
            // SAFETY: read isolated fixture access counter.
            assert_eq!(unsafe { fixture_register_accesses() }, accesses_before);
        }

        // 3) Kepler (`ChipId::Gk104`) stays untouched at default `force_pcie_gen=0` with zero BAR0 accesses.
        {
            let fixture = GpuFixture::new_with_boot(DevinitProgress::Fresh, 2, 0x0e40_00a2);
            seed_gen3_gp104(&fixture);
            // SAFETY: test-only FFI global setters.
            unsafe {
                super::fixture_force_pcie_gen_set(0);
                super::fixture_force_pcie_gen_map_set(core::ptr::null(), 0);
                super::fixture_pci_bdf_fail_set(false);
            }
            let lease = fixture.lease();
            // SAFETY: fixture holds a live GPU lease.
            let mut guard = unsafe { lease.lock_register_io().unwrap() };
            // SAFETY: read isolated fixture access counter.
            let accesses_before = unsafe { fixture_register_accesses() };
            assert_eq!(
                super::run_legacy_pcie_gen_stage(&lease, lease.pci_token(), ChipId::Gk104, &mut guard),
                Ok(())
            );
            // SAFETY: read isolated fixture access counter.
            assert_eq!(unsafe { fixture_register_accesses() }, accesses_before);
        }

        // 4) Default `force_pcie_gen=0` with empty map runs automatic Maxwell/Pascal BIF setup
        //    and releases its temporary retention slot cleanly.
        {
            let fixture = GpuFixture::new_with_boot(DevinitProgress::Fresh, 2, 0x1340_00a1);
            seed_gen3_gp104(&fixture);
            // SAFETY: test-only FFI global setters.
            unsafe {
                super::fixture_force_pcie_gen_set(0);
                super::fixture_force_pcie_gen_map_set(core::ptr::null(), 0);
                super::fixture_pci_bdf_fail_set(false);
            }
            let lease = fixture.lease();
            // SAFETY: fixture holds a live GPU lease.
            let mut guard = unsafe { lease.lock_register_io().unwrap() };
            // SAFETY: read isolated fixture pin counter.
            let pins_before = unsafe { fixture_module_pins() };
            assert_eq!(
                super::run_legacy_pcie_gen_stage(&lease, lease.pci_token(), ChipId::Gp104, &mut guard),
                Ok(())
            );
            // SAFETY: read isolated fixture MMIO and pin counter.
            unsafe {
                assert_eq!(fixture_mmio_get(u64::from(NV_XVE_PRIV_MISC_2)), 0x11b);
                assert_eq!(fixture_mmio_get(u64::from(NV_XVE_PRIV_XV_0)), 0x180);
                assert_eq!(fixture_mmio_get(u64::from(NV_XVE_LINK_CONTROL_STATUS_2)) & 0xf, 3);
                assert_eq!(fixture_module_pins(), pins_before);
            }
            assert!(lease.pending_legacy_pcie_restore().unwrap().is_empty());
        }

        // 5) `allows_idle_pcie_gen_downshift` permits idle Gen1 downshift only for the unmatched
        //    global `0` default and excludes explicit `1` / per-BDF `=0`/`=1` opt-outs, overrides,
        //    and non-empty-map BDF lookup failures.
        {
            let fixture = GpuFixture::new_with_boot(DevinitProgress::Fresh, 2, 0x1340_00a1);
            let lease = fixture.lease();
            let cases: &[(u32, &[u8], bool, bool)] = &[
                (0, b"", false, true),
                (0, b"0000:01:00.0=1", false, true),
                (1, b"", false, false),
                (2, b"", false, false),
                (0, b"0000:00:00.0=0", false, false),
                (0, b"0000:00:00.0=1", false, false),
                (0, b"0000:00:00.0=3", false, false),
                (0, b"0000:01:00.0=1", true, false),
            ];
            for &(global, map, fail_bdf, expected) in cases {
                // SAFETY: test-only FFI global setters; `map` is valid for the copy call.
                unsafe {
                    super::fixture_force_pcie_gen_set(global);
                    super::fixture_force_pcie_gen_map_set(map.as_ptr(), map.len());
                    super::fixture_pci_bdf_fail_set(fail_bdf);
                }
                assert_eq!(
                    super::allows_idle_pcie_gen_downshift(lease.pci_token()),
                    expected,
                    "global={global} fail_bdf={fail_bdf}"
                );
            }
        }
    }

    #[test]
    fn legacy_pcie_gen_error_still_restores_retained_memory_baselines() {
        use nv_rs_core::gpu::hbm_clock::{HbmCoeff, CFG_PLL_LOCK, PROFILE_GP100, PTOP_SCAL_NUM_FBPAS};
        use nv_rs_core::gpu::legacy_hal::chip::ChipId;
        use nv_rs_core::gpu::pcie_bif::{PendingLegacyPcieRestore, NV_XVE_LINK_CONTROL_STATUS};

        const STOCK: HbmCoeff = HbmCoeff(0x0001_3502);
        let _legacy_pcie = gpu::legacy_pcie_restore_table();
        let fixture = GpuFixture::new_with_boot(DevinitProgress::Fresh, 2, 0x1300_00a1);
        let lease = fixture.lease();
        let pending = PendingLegacyPcieRestore {
            xve_aspm: Some(0x3),
            ..PendingLegacyPcieRestore::default()
        };
        lease.record_pending_legacy_pcie_restore(&pending);
        // SAFETY: the fixture exclusively owns this isolated test MMIO map.
        unsafe { fixture_mmio_set(PTOP_SCAL_NUM_FBPAS.into(), 16) };
        for &site in PROFILE_GP100.sites {
            // SAFETY: the fixture exclusively owns this isolated test MMIO map.
            unsafe {
                fixture_mmio_set(PROFILE_GP100.site_cfg(site).into(), CFG_PLL_LOCK);
                fixture_mmio_set(PROFILE_GP100.site_coeff(site).into(), STOCK.0);
            }
        }
        lease.record_gp100_hbm_baseline(STOCK);
        assert_eq!(lease.gp100_hbm_baseline(), Some(STOCK));
        // SAFETY: fail the ASPM read so `run_legacy_pcie_gen_stage` returns Err(-5).
        unsafe {
            super::fixture_mmio_fail_read_nth(u64::from(NV_XVE_LINK_CONTROL_STATUS), 1);
        }
        // SAFETY: the fixture holds a live GPU lease and serializes test access.
        let mut guard = unsafe { lease.lock_register_io().unwrap() };
        let res = super::run_legacy_pcie_gen_or_restore_memory_baselines(
            &lease,
            lease.pci_token(),
            ChipId::Gp100,
            &mut guard,
        );
        drop(guard);
        assert_eq!(res, Err(-5));
        // PCIe error is preserved and pending PCIe state stays retained while HBM recovery ran.
        assert_eq!(lease.pending_legacy_pcie_restore().unwrap(), pending);
        // SAFETY: read back only this fixture's isolated MMIO map.
        let written = unsafe { fixture_mmio_get(PROFILE_GP100.coeff_write_reg.into()) };
        assert_eq!(written, STOCK.0);
        assert_eq!(lease.gp100_hbm_baseline(), None);
        // Recover the test's synthetic pending PCIe baseline so fixture teardown sees zero pins.
        // SAFETY: configure only this fixture's isolated MMIO map with a valid LCS word.
        unsafe {
            fixture_mmio_set(u64::from(NV_XVE_LINK_CONTROL_STATUS), (16 << 20) | (1 << 16));
        }
        // SAFETY: the fixture holds a live GPU lease and serializes test access.
        let mut guard = unsafe { lease.lock_register_io().unwrap() };
        assert_eq!(
            super::run_legacy_pcie_gen_stage(&lease, lease.pci_token(), ChipId::Gp100, &mut guard),
            Ok(())
        );
        assert!(lease.pending_legacy_pcie_restore().unwrap().is_empty());
    }

    #[test]
    fn gp104_fb_probe_failure_restores_or_retains_pending_pcie_and_preserves_errno() {
        use nv_rs_core::gpu::legacy_hal::chip::ChipId;
        use nv_rs_core::gpu::pcie_bif::{
            PendingLegacyPcieRestore, LINK_CTRL_ASPM_MASK, NV_XVE_LINK_CONTROL_STATUS,
        };

        let _legacy_pcie = gpu::legacy_pcie_restore_table();
        let fixture = GpuFixture::new_with_boot(DevinitProgress::Fresh, 2, 0x1340_00a1);
        let lease = fixture.lease();
        let lcs_reg = u64::from(NV_XVE_LINK_CONTROL_STATUS);
        let initial_lcs = (16 << 20) | (1 << 16);
        let pending = PendingLegacyPcieRestore {
            xve_aspm: Some(0x3),
            ..PendingLegacyPcieRestore::default()
        };
        lease.record_pending_legacy_pcie_restore(&pending);
        // SAFETY: configure only this fixture's isolated MMIO map with a known LCS word
        // and fail the first ASPM read so phase 1 must retain pending state without writing.
        unsafe {
            fixture_mmio_set(lcs_reg, initial_lcs);
            super::fixture_mmio_fail_read_nth(lcs_reg, 1);
        }
        // SAFETY: the fixture holds a live GPU lease and serializes test access.
        let mut guard = unsafe { lease.lock_register_io().unwrap() };
        // When PCIe recovery fails during a GP104 framebuffer probe failure, preserve the
        // framebuffer errno and retain the unresolved PCIe baseline for a later retry.
        assert_eq!(
            super::probe_gp104_fb_or_restore_baselines(
                &lease,
                lease.pci_token(),
                true,
                ChipId::Gp104,
                true,
                &mut guard,
                |_| Err(-19),
            ),
            Err(-19)
        );
        assert_eq!(lease.pending_legacy_pcie_restore().unwrap(), pending);
        // SAFETY: read back only this fixture's isolated MMIO map.
        assert_eq!(unsafe { fixture_mmio_get(lcs_reg) }, initial_lcs);

        // Once BAR0 recovers, a subsequent GP104 framebuffer probe failure restores and clears
        // the pending PCIe baseline while still returning the framebuffer errno.
        assert_eq!(
            super::probe_gp104_fb_or_restore_baselines(
                &lease,
                lease.pci_token(),
                true,
                ChipId::Gp104,
                true,
                &mut guard,
                |_| Err(-19),
            ),
            Err(-19)
        );
        assert!(lease.pending_legacy_pcie_restore().unwrap().is_empty());
        // SAFETY: read back only this fixture's isolated MMIO map.
        assert_eq!(unsafe { fixture_mmio_get(lcs_reg) } & LINK_CTRL_ASPM_MASK, 0x3);
    }

    struct ClearRetainedGddr5xGuard;
    impl Drop for ClearRetainedGddr5xGuard {
        fn drop(&mut self) {
            let _lock = super::RetainedGddr5xLockGuard::lock();
            // SAFETY: `RetainedGddr5xLockGuard` serializes access to `RETAINED_GDDR5X_BASELINES`.
            let slots = unsafe { &mut *super::RETAINED_GDDR5X_BASELINES.0.get() };
            for slot in slots.iter_mut() {
                slot.occupied = false;
                slot.bdf_key = 0;
                slot.owner_gen = 0;
                slot.identity.dsn = 0;
                nv_rs_core::le::idx::zero(&mut slot.identity.silicon_uuid);
                slot.identity.boot0 = 0;
                slot.boot0 = 0;
                slot.config3 = 0;
                slot.config4 = 0;
            }
        }
    }

    #[test]
    fn early_open_and_devinit_refusals_restore_pending_pcie_baseline() {
        use nv_rs_core::gpu::pcie_bif::{
            PendingLegacyPcieRestore, LINK_CTRL_ASPM_MASK, NV_XVE_LINK_CONTROL_STATUS,
        };

        let _pool = crate::rmapi_node::lock_test_engine_pool();
        let _legacy_pcie = gpu::legacy_pcie_restore_table();
        let _clear_gddr5x = ClearRetainedGddr5xGuard;
        let fixture = GpuFixture::new_board(DevinitProgress::Fresh, 2, 0x1340_0000, 0x1b81);
        let lease = fixture.lease();
        let lcs_reg = u64::from(NV_XVE_LINK_CONTROL_STATUS);
        let initial_lcs = (16 << 20) | (1 << 16);
        let pending = PendingLegacyPcieRestore {
            xve_aspm: Some(0x3),
            ..PendingLegacyPcieRestore::default()
        };
        // SAFETY: configure only this fixture's isolated MMIO map.
        unsafe {
            fixture_mmio_set(lcs_reg, initial_lcs);
        }
        lease.record_pending_legacy_pcie_restore(&pending);
        let before = fixture.writes();
        // Level 0 leaves hardware untouched and preserves the retained PCIe baseline.
        assert_eq!(super::restore_pending_legacy_pcie_if_open_active(&lease, 0), Ok(()));
        assert_eq!(fixture.writes(), before);
        assert_eq!(lease.pending_legacy_pcie_restore().unwrap(), pending);
        // Level >= 1 restores before inventory logging or any subsequent refusal path.
        assert_eq!(super::restore_pending_legacy_pcie_if_open_active(&lease, 1), Ok(()));
        assert!(lease.pending_legacy_pcie_restore().unwrap().is_empty());
        // SAFETY: read back only this fixture's isolated MMIO map.
        assert_eq!(unsafe { fixture_mmio_get(lcs_reg) } & LINK_CTRL_ASPM_MASK, 0x3);

        // When early PCIe recovery fails, any retained GDDR5X baseline is still restored
        // and cleared while preserving the original PCIe error and pending PCIe slot.
        let gddr5x_snap = nv_rs_core::gpu::gddr5x_timings::Gddr5xTimingSnapshot {
            boot0: 0x1340_00a1,
            fbio_broadcast: 0x8,
            timing1_refresh: 0x0000_0400,
            config0: 0x1020_3040,
            config1: 0,
            config2: 0,
            config3: 0x0000_4400,
            config4: 0x0004_0000,
        };
        let cfg3 = u64::from(nv_rs_core::gpu::gddr5x_timings::FBPA_CONFIG3);
        let cfg4 = u64::from(nv_rs_core::gpu::gddr5x_timings::FBPA_CONFIG4);
        struct ClearDsnGuard(*mut core::ffi::c_void);
        impl Drop for ClearDsnGuard {
            fn drop(&mut self) {
                // SAFETY: fixture owns this PCI token for the test duration.
                unsafe { super::fixture_pci_set_dsn(self.0, 0) };
            }
        }
        // SAFETY: configure only this fixture's isolated MMIO map and DSN stub.
        unsafe {
            super::fixture_pci_set_dsn(lease.pci_token(), 0x1111_2222_3333_4444);
            fixture_mmio_set(lcs_reg, 0xffff_ffff);
            fixture_mmio_set(cfg3, 0x0000_2200);
            fixture_mmio_set(cfg4, 0x0002_0000);
        }
        let _clear_dsn = ClearDsnGuard(lease.pci_token());
        lease.record_pending_legacy_pcie_restore(&pending);
        super::retain_gddr5x_baseline(&lease, lease.pci_token(), gddr5x_snap);
        assert_eq!(super::restore_pending_legacy_pcie_if_open_active(&lease, 1), Err(-5));
        assert_eq!(lease.pending_legacy_pcie_restore().unwrap(), pending);
        assert_eq!(
            super::lookup_retained_gddr5x_baseline(&lease, lease.pci_token()),
            super::RetainedGddr5xLookup::None
        );
        // SAFETY: read back only this fixture's isolated MMIO map.
        unsafe {
            assert_eq!(fixture_mmio_get(cfg3), gddr5x_snap.config3);
            assert_eq!(fixture_mmio_get(cfg4), gddr5x_snap.config4);
        }
        lease.set_pending_legacy_pcie_restore(&PendingLegacyPcieRestore::default());
    }

    #[test]
    fn legacy_pcie_identity_failure_skips_memory_baseline_replay() {
        use nv_rs_core::gpu::gddr5x_timings::{Gddr5xTimingSnapshot, FBPA_CONFIG3, FBPA_CONFIG4};
        use nv_rs_core::gpu::hbm_clock::{HbmCoeff, PROFILE_GP100};
        use nv_rs_core::gpu::legacy_hal::chip::ChipId;

        const STOCK: HbmCoeff = HbmCoeff(0x0001_3502);
        let _pool = crate::rmapi_node::lock_test_engine_pool();
        let _legacy_pcie = gpu::legacy_pcie_restore_table();
        let _clear_gddr5x = ClearRetainedGddr5xGuard;
        let fixture = GpuFixture::new_board(DevinitProgress::Fresh, 2, 0x1340_0000, 0x1b81);
        let lease = fixture.lease();
        let gddr5x_snap = Gddr5xTimingSnapshot {
            boot0: 0x1340_00a1,
            fbio_broadcast: 0x8,
            timing1_refresh: 0x0000_0400,
            config0: 0x1020_3040,
            config1: 0,
            config2: 0,
            config3: 0x0000_4400,
            config4: 0x0004_0000,
        };
        let cfg3 = u64::from(FBPA_CONFIG3);
        let cfg4 = u64::from(FBPA_CONFIG4);
        let hbm_reg = u64::from(PROFILE_GP100.coeff_write_reg);
        // SAFETY: configure only this fixture's isolated MMIO map and DSN stub.
        unsafe {
            super::fixture_pci_set_dsn(lease.pci_token(), 0x5555_6666_7777_8888);
            fixture_mmio_set(cfg3, 0x0000_2200);
            fixture_mmio_set(cfg4, 0x0002_0000);
            fixture_mmio_set(hbm_reg, 0xdead_beef);
        }
        super::retain_gddr5x_baseline(&lease, lease.pci_token(), gddr5x_snap);
        lease.record_gp100_hbm_baseline(STOCK);
        struct RestoreGuard<'a> {
            lease: &'a gpu::GpuLease,
            saved: (Option<gpu::PciIdentity>, bool),
        }
        impl Drop for RestoreGuard<'_> {
            fn drop(&mut self) {
                // SAFETY: `fixture` owns the pinned `KernelGpu` exclusively for this test.
                unsafe {
                    self.lease.restore_legacy_pcie_identity_for_test(self.saved);
                    super::fixture_pci_set_dsn(self.lease.pci_token(), 0);
                }
                self.lease.clear_gp100_hbm_baseline();
            }
        }
        // SAFETY: `fixture` owns the pinned `KernelGpu` exclusively for this test.
        let saved_id = unsafe { lease.set_legacy_pcie_unverified_for_test() };
        let _restore = RestoreGuard {
            lease: &lease,
            saved: saved_id,
        };

        let assert_untouched = || {
            assert!(matches!(
                super::lookup_retained_gddr5x_baseline(&lease, lease.pci_token()),
                super::RetainedGddr5xLookup::Verified(_)
            ));
            assert_eq!(lease.gp100_hbm_baseline(), Some(STOCK));
            // SAFETY: read back only this fixture's isolated MMIO map.
            unsafe {
                assert_eq!(fixture_mmio_get(cfg3), 0x0000_2200);
                assert_eq!(fixture_mmio_get(cfg4), 0x0002_0000);
                assert_eq!(fixture_mmio_get(hbm_reg), 0xdead_beef);
            }
        };

        // SAFETY: the fixture holds a live GPU lease and serializes test access.
        let mut guard = unsafe { lease.lock_register_io().unwrap() };
        assert_eq!(
            super::run_legacy_pcie_gen_or_restore_memory_baselines(
                &lease,
                lease.pci_token(),
                ChipId::Gp104,
                &mut guard,
            ),
            Err(-5)
        );
        assert_untouched();
        super::restore_retained_refusal_baselines(&lease, lease.pci_token(), &mut guard);
        assert_untouched();
        drop(guard);

        assert_eq!(
            super::restore_pending_legacy_pcie_if_open_active(&lease, 1),
            Err(-5)
        );
        assert_untouched();
    }

    #[test]
    fn bridge_uncertainty_restores_only_matching_gddr5x_and_keeps_pcie_blocked() {
        use nv_rs_core::gpu::gddr5x_timings::{Gddr5xTimingSnapshot, FBPA_CONFIG3, FBPA_CONFIG4};
        use nv_rs_core::gpu::legacy_hal::chip::ChipId;
        use nv_rs_core::gpu::pcie_bif::{PendingLegacyPcieRestore, UpstreamPortId};

        let _pool = crate::rmapi_node::lock_test_engine_pool();
        let _legacy_pcie = gpu::legacy_pcie_restore_table();
        let _clear_gddr5x = ClearRetainedGddr5xGuard;
        struct ClearLegacyPcieGuard;
        impl Drop for ClearLegacyPcieGuard {
            fn drop(&mut self) {
                gpu::GpuLease::clear_all_retained_legacy_pcie_for_test();
            }
        }
        let _clear_pcie = ClearLegacyPcieGuard;

        let fixture = GpuFixture::new_board(DevinitProgress::Fresh, 2, 0x1340_0000, 0x1b81);
        let lease = fixture.lease();
        let pci_id = gpu::PciIdentity {
            domain: 0,
            bus: 1,
            slot: 0,
            function: 0,
            is_virtfn: false,
        };
        let dsn_a = 0xaaaa_1111_2222_3333u64;
        let dsn_b = 0xbbbb_4444_5555_6666u64;
        let ident_a = gpu::LegacyPcieIdentity {
            dsn: dsn_a,
            silicon_uuid: [0u8; 16],
            boot0: 0x1340_00a1,
        };
        let ident_b = gpu::LegacyPcieIdentity {
            dsn: dsn_b,
            silicon_uuid: [0u8; 16],
            boot0: 0x1340_00a1,
        };
        // Fixture upstream stub returns `(bdf_key=(1<<63)|0x10, vid_did=0x8086_1234, dsn=0)`.
        // Seeding a saved nonzero DSN on the same BDF+VID/DID reproduces reduced-cfg_size
        // bridge uncertainty while endpoint `ident_a` is verified.
        let pending = PendingLegacyPcieRestore {
            xve_aspm: Some(0x3),
            upstream_tls: Some(1),
            upstream_port: Some(UpstreamPortId {
                bdf_key: (1u64 << 63) | 0x0010,
                vid_did: 0x8086_1234,
                dsn: 0x9988_7766_5544_3322,
            }),
            ..PendingLegacyPcieRestore::default()
        };
        assert!(gpu::GpuLease::seed_unowned_legacy_pcie_slot_for_test(
            pci_id, ident_a, &pending
        ));

        let gddr5x_a = Gddr5xTimingSnapshot {
            boot0: 0x1340_00a1,
            fbio_broadcast: 0x8,
            timing1_refresh: 0x0000_0400,
            config0: 0x1020_3040,
            config1: 0,
            config2: 0,
            config3: 0x0000_4400,
            config4: 0x0004_0000,
        };
        let gddr5x_b = Gddr5xTimingSnapshot {
            config3: 0x0000_6600,
            config4: 0x0006_0000,
            ..gddr5x_a
        };
        let cfg3 = u64::from(FBPA_CONFIG3);
        let cfg4 = u64::from(FBPA_CONFIG4);
        let bdf_key = super::gddr5x_pci_key(lease.pci_token());
        // Seed a DIFFERENT GPU's GDDR5X record under the same BDF first; it must NOT be
        // applied to GPU A even when GPU A's endpoint is verified under bridge uncertainty.
        super::retain_gddr5x_baseline_with_identity(bdf_key, 999, ident_b, gddr5x_b);

        struct RebindGuard<'a> {
            lease: &'a gpu::GpuLease,
            saved: (Option<gpu::PciIdentity>, u64, bool),
        }
        impl Drop for RebindGuard<'_> {
            fn drop(&mut self) {
                // SAFETY: `fixture` owns the pinned `KernelGpu` exclusively for this test.
                unsafe {
                    let _ = self.lease.set_legacy_pcie_rebind_state_for_test(
                        self.saved.0,
                        self.saved.1,
                        self.saved.2,
                    );
                    super::fixture_pci_set_dsn(self.lease.pci_token(), 0);
                }
            }
        }
        // SAFETY: `fixture` owns the pinned `KernelGpu` exclusively for this test.
        unsafe {
            super::fixture_pci_set_dsn(lease.pci_token(), dsn_a);
            fixture_mmio_set(cfg3, 0x0000_2200);
            fixture_mmio_set(cfg4, 0x0002_0000);
        }
        // SAFETY: `fixture` owns the pinned `KernelGpu` exclusively for this test.
        let saved = unsafe { lease.set_legacy_pcie_rebind_state_for_test(Some(pci_id), dsn_a, true) };
        let _rebind = RebindGuard {
            lease: &lease,
            saved,
        };

        assert_eq!(
            lease.pending_legacy_pcie_restore(),
            Err(gpu::PendingLegacyPcieLoadError::UnverifiedBridge(-5))
        );
        // SAFETY: the fixture holds a live GPU lease and serializes test access.
        let mut guard = unsafe { lease.lock_register_io().unwrap() };
        assert_eq!(
            super::run_legacy_pcie_gen_or_restore_memory_baselines(
                &lease,
                lease.pci_token(),
                ChipId::Gp104,
                &mut guard,
            ),
            Err(-5)
        );
        // Different GPU's GDDR5X record at the same BDF was NOT applied.
        // SAFETY: read back only this fixture's isolated MMIO map.
        unsafe {
            assert_eq!(fixture_mmio_get(cfg3), 0x0000_2200);
            assert_eq!(fixture_mmio_get(cfg4), 0x0002_0000);
        }

        // Now retain GPU A's own GDDR5X record (even under a different BDF key to simulate
        // renumbering) and verify bridge uncertainty restores GPU A's baseline while keeping
        // PCIe initialization blocked (`Err(-5)`).
        super::retain_gddr5x_baseline_with_identity(bdf_key ^ 0x100, 998, ident_a, gddr5x_a);
        assert_eq!(
            super::run_legacy_pcie_gen_or_restore_memory_baselines(
                &lease,
                lease.pci_token(),
                ChipId::Gp104,
                &mut guard,
            ),
            Err(-5)
        );
        // SAFETY: read back only this fixture's isolated MMIO map.
        unsafe {
            assert_eq!(fixture_mmio_get(cfg3), gddr5x_a.config3);
            assert_eq!(fixture_mmio_get(cfg4), gddr5x_a.config4);
        }
        assert_eq!(
            super::lookup_retained_gddr5x_baseline(&lease, lease.pci_token()),
            super::RetainedGddr5xLookup::None
        );
        // PCIe slot remains blocked on bridge uncertainty.
        assert_eq!(
            lease.pending_legacy_pcie_restore(),
            Err(gpu::PendingLegacyPcieLoadError::UnverifiedBridge(-5))
        );
    }

    #[test]
    fn gddr5x_unresolved_identity_fails_closed_without_tuning_or_clearing() {
        use nv_rs_core::gpu::gddr5x_timings::{Gddr5xTimingSnapshot, FBPA_CONFIG3, FBPA_CONFIG4};

        let _pool = crate::rmapi_node::lock_test_engine_pool();
        let _clear_gddr5x = ClearRetainedGddr5xGuard;
        let fixture = GpuFixture::new_board(DevinitProgress::Fresh, 2, 0x1340_0000, 0x1b81);
        let lease = fixture.lease();
        let pci = lease.pci_token();
        let cfg3 = u64::from(FBPA_CONFIG3);
        let cfg4 = u64::from(FBPA_CONFIG4);
        let factory = Gddr5xTimingSnapshot {
            boot0: 0x1340_00a1,
            fbio_broadcast: 0x8,
            timing1_refresh: 0x0000_0400,
            config0: 0x1020_3040,
            config1: 0,
            config2: 0,
            config3: 0x0000_4400,
            config4: 0x0004_0000,
        };
        let dsn_a = 0xaaaa_bbbb_cccc_dddd;
        let ident_a = gpu::LegacyPcieIdentity {
            dsn: dsn_a,
            silicon_uuid: [0u8; 16],
            boot0: 0x1340_00a1,
        };
        let bdf_key = super::gddr5x_pci_key(pci);
        // Unverifiable identity (zero DSN + zero UUID) is never stored in the retained table.
        super::retain_gddr5x_baseline_with_identity(
            bdf_key,
            10,
            gpu::LegacyPcieIdentity {
                dsn: 0,
                silicon_uuid: [0u8; 16],
                boot0: 0x1340_00a1,
            },
            factory,
        );
        assert_eq!(
            super::lookup_retained_gddr5x_baseline(&lease, pci),
            super::RetainedGddr5xLookup::None
        );

        // Seed GPU A's verified factory baseline, then simulate a rebind whose DSN/UUID
        // cannot be read (fixture default DSN=0, UUID=0).
        super::retain_gddr5x_baseline_with_identity(bdf_key, 11, ident_a, factory);
        // SAFETY: configure only this fixture's isolated MMIO map.
        unsafe {
            fixture_mmio_set(cfg3, 0x0000_2200);
            fixture_mmio_set(cfg4, 0x0002_0000);
        }
        assert_eq!(
            super::lookup_retained_gddr5x_baseline(&lease, pci),
            super::RetainedGddr5xLookup::UnresolvedIdentity
        );
        // SAFETY: fixture holds a live GPU lease and serializes test access.
        let mut guard = unsafe { lease.lock_register_io().unwrap() };
        // Startup must fail closed without tuning or clearing the retained factory baseline.
        assert_eq!(
            super::run_pascal_gddr5x_startup_stage(&lease, pci, &mut guard),
            Err(-5)
        );
        // Refusal/cleanup paths must also leave the unverified record and registers untouched.
        super::restore_retained_memory_baselines(&lease, pci, &mut guard, false);
        assert_eq!(
            super::lookup_retained_gddr5x_baseline(&lease, pci),
            super::RetainedGddr5xLookup::UnresolvedIdentity
        );
        // SAFETY: read back only this fixture's isolated MMIO map.
        unsafe {
            assert_eq!(fixture_mmio_get(cfg3), 0x0000_2200);
            assert_eq!(fixture_mmio_get(cfg4), 0x0002_0000);
        }

        // Once GPU A's DSN is readable again, startup restores the factory baseline and clears it.
        struct ClearDsnGuard(*mut core::ffi::c_void);
        impl Drop for ClearDsnGuard {
            fn drop(&mut self) {
                // SAFETY: fixture owns this PCI token for the test duration.
                unsafe { super::fixture_pci_set_dsn(self.0, 0) };
            }
        }
        // SAFETY: configure only this fixture's isolated DSN stub.
        unsafe { super::fixture_pci_set_dsn(pci, dsn_a) };
        let _clear_dsn = ClearDsnGuard(pci);
        assert_eq!(
            super::run_pascal_gddr5x_startup_stage(&lease, pci, &mut guard),
            Ok(())
        );
        assert_eq!(
            super::lookup_retained_gddr5x_baseline(&lease, pci),
            super::RetainedGddr5xLookup::None
        );
        // SAFETY: read back only this fixture's isolated MMIO map.
        unsafe {
            assert_eq!(fixture_mmio_get(cfg3), factory.config3);
            assert_eq!(fixture_mmio_get(cfg4), factory.config4);
        }

        // An active reservation blocks a concurrent same-boot0 device with non-overlapping
        // identity (UUID-only vs DSN-only) before any timing writes, and releases cleanly.
        let ident_uuid_only = gpu::LegacyPcieIdentity {
            dsn: 0,
            silicon_uuid: [0x5au8; 16],
            boot0: 0x1340_00a1,
        };
        assert_eq!(
            super::reserve_gddr5x_baseline_slot(bdf_key, 20, ident_a),
            super::Gddr5xReserve::Reserved
        );
        assert_eq!(
            super::reserve_gddr5x_baseline_slot(bdf_key ^ 0x200, 21, ident_uuid_only),
            super::Gddr5xReserve::UnresolvedIdentity
        );
        super::release_gddr5x_reservation(ident_a, 20);
        assert_eq!(
            super::reserve_gddr5x_baseline_slot(bdf_key ^ 0x200, 21, ident_uuid_only),
            super::Gddr5xReserve::Reserved
        );
        super::release_gddr5x_reservation(ident_uuid_only, 21);

        // Full 16-slot table rejects new reservations with `TableFull` so startup skips tuning.
        for i in 0..16u64 {
            let id_i = gpu::LegacyPcieIdentity {
                dsn: 0x1000_0000 + i + 1,
                silicon_uuid: [0u8; 16],
                boot0: 0x1340_00a1,
            };
            assert!(super::retain_gddr5x_baseline_with_identity(
                bdf_key ^ ((i + 1) << 12),
                30 + i,
                id_i,
                factory
            ));
        }
        assert_eq!(
            super::reserve_gddr5x_baseline_slot(bdf_key, 50, ident_a),
            super::Gddr5xReserve::TableFull
        );
    }
}
#[cfg(test)]
mod pcie_gen_override_tests {
    use super::pcie_shortfall_note_value;
    use nv_rs_core::gpu::pcie_bif::PcieSpeed;

    #[test]
    fn shortfall_note_packs_requested_and_observed_generation() {
        assert_eq!(
            pcie_shortfall_note_value(PcieSpeed::Gen3, PcieSpeed::Gen2),
            0x0302
        );
    }
}
