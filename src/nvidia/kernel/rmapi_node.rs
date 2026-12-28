//! FFI of the RM API control node and the per-GPU device nodes
//! (`kernel-open/nvidia/rmapi_node.c`).
//!
//! The C side owns the character devices, copies user memory and serializes node access
//! with one mutex, which stands in for the original's RM API lock. No user pointer is
//! dereferenced here. The state is a single `ControlNode` in storage the C side allocates.
//! Memory objects reach the kernel's page allocator through `memory_os::KernelOs`; nothing
//! on these paths touches a device.
/// The operating-system side of memory objects (`rmapi::memory::OsMemory`).
#[path = "rmapi_memory.rs"]
pub(crate) mod memory_os;
/// Slot lifetime of the per-GPU InfoROM records and the Pascal `RI` mount.
#[cfg(not(nv_rs_edu_guest))]
#[path = "rmapi_inforom.rs"]
mod inforom;

#[cfg(not(nv_rs_edu_guest))]
use crate::rmapi_engine::LiveEnginePool;
use core::{mem, ptr, slice};
#[cfg(not(nv_rs_edu_guest))]
use inforom::{
    gp100_inforom_pci_function, gp100_inforom_release_slot, gp100_inforom_slot,
    read_legacy_inforom, seed_legacy_inforom,
};
use memory_os::KernelOs;
#[cfg(not(nv_rs_edu_guest))]
use nv_rs_abi::NvStatus;
use nv_rs_abi::{CardInfo, PciInfo};
use nv_rs_core::inventory::CardInventory;
use nv_rs_core::rmapi::client::UserWrites;
#[cfg(not(nv_rs_edu_guest))]
use nv_rs_core::rmapi::gpu;
use nv_rs_core::rmapi::gpu::{GpuFacts, PciBars};
use nv_rs_core::rmapi::memory::{os_desc_prepin_ioctl, OsDescPin};
use nv_rs_core::rmapi::node::{self, Call, ControlNode, FileRole, Step, ATTACH_REGISTERS};
use nv_rs_core::rmapi::server::Caller;
use nv_rs_core::rmapi::system::{Gpu, ESC_CHECK_VERSION_STR};
use nv_rs_core::uvm::interface_dispatch::{UvmPageDirectoryRoot, UvmSysmemBacking};
#[cfg(not(nv_rs_edu_guest))]
use nv_rs_core::uvm::managed::InvalidateMembar;

/// `0` means unbounded dynamic growth via the kernel `kvzalloc`/`kvfree` slab backend.
pub const MAX_CLIENTS: usize = 0;
pub const MAX_RESOURCES: usize = 0;
pub type Node = ControlNode<MAX_CLIENTS, MAX_RESOURCES, kernel_alloc::KernelAlloc>;
/// Largest escape block (the 32-entry `NV_ESC_CARD_INFO` reply is 2,304 bytes).
pub const TOP_MAX: usize = 16_384;
const EINVAL: i32 = -22;
const ENOSPC: i32 = -28;
#[cfg(not(nv_rs_edu_guest))]
const EBUSY: i32 = -16;
/// Sentinel `owner` passed to `nv_rs_rmapi_close` during `nv_rs_rmapi_node_exit` to drop
/// all dynamic RM slabs and release kernel-heap storage before `kvfree(nv_rs_rmapi_state)`.
const CLOSE_SHUTDOWN_OWNER: u64 = u64::MAX;
/// Internal owner token holding host memory allocations (such as USERD/error notifiers)
/// pinned across file close when GSP-RM did not confirm client teardown on live channels.
#[cfg(not(nv_rs_edu_guest))]
const RETAINED_GSP_CLOSE_OWNER: u64 = u64::MAX - 1;

/// Leaf mutex guard for kernel-side reads and writes of `GLOBAL_VERSION_STORE`,
/// `GSP_ABI`, and `VERSION_CONFIG_GEN`.
#[cfg(test)]
static TEST_VERSION_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
std::thread_local! {
    static TEST_VERSION_LOCK_HELD: core::cell::Cell<bool> =
        const { core::cell::Cell::new(false) };
}

/// Monotonic configuration generation incremented under `VersionLockGuard` on every
/// `driver_version` or `gsp_abi` mutation so unlocked firmware probes can never publish
/// a stale automatic version after a concurrent configuration change.
static VERSION_CONFIG_GEN: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

// SAFETY: These signatures match the kernel C adapters and host test fixtures. Each call must satisfy the adapter's contract.
unsafe extern "C" {
    #[cfg(not(test))]
    fn nv_rs_version_lock();
    #[cfg(not(test))]
    fn nv_rs_version_unlock();
    fn nv_rs_hwmon_update_sample(
        gpu_id: u32,
        sample: *const nv_rs_core::gpu::hwmon_telemetry::HwmonSample,
    );
    fn nv_rs_hwmon_set_limits(gpu_id: u32, power_cap_mw: u32, temp_max_c: u32, temp_crit_c: u32);
    #[cfg(not(test))]
    fn nv_rs_hwmon_mark_polled(gpu_id: u32);
    #[cfg(all(not(test), not(nv_rs_edu_guest)))]
    fn nv_rs_hwmon_invalidate_mem_clk(gpu_id: u32);
    #[cfg(all(not(test), not(nv_rs_edu_guest)))]
    fn nv_rs_hwmon_invalidate_volt(gpu_id: u32);
    fn nv_rs_rmapi_set_power_cap_mw(gpu_id: u32, power_cap_mw: u32);
    #[cfg(not(any(test, feature = "host")))]
    fn nv_rs_rmapi_set_laptop_tgp_status(
        gpu_id: u32,
        state: u8,
        applied_mw: u32,
        last_status: u32,
        gen_id: u32,
        target_mw: u32,
        failclosed_epoch: u32,
        rollback_owned: bool,
    );
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_rmapi_set_gcx_support(gpu_id: u32, gc6: bool, gcoff: bool);
    fn nv_rs_rmapi_node_lock();
    fn nv_rs_rmapi_node_unlock();
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_live_fan_lock_acquire();
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_live_fan_lock_release();
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_vbios_pool_lock();
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_vbios_pool_unlock();
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_live_ecc_lock_acquire();
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_live_ecc_lock_release();
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_rm_api_lock();
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_rm_api_unlock();
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_rmapi_node_trylock() -> i32;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_pci_gpu_id(pci: *mut core::ffi::c_void) -> u32;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_pci_is_removed(pci: *mut core::ffi::c_void) -> bool;
    /// The id that the mock of `nv_rs_pci_gpu_id` in `tests/kernel-unit/ffi.c` returns on this thread.
    #[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
    safe fn nv_rs_test_pci_gpu_id_set(gpu_id: u32);
    #[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
    fn fixture_clock_advance(ns: u64);
    #[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
    fn fixture_clock_stop_host_time(stop: bool);
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_pci_read32(pci: *mut core::ffi::c_void, offset: u64, value: *mut u32) -> i32;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_pci_retain_removed_dma(pci: *mut core::ffi::c_void);
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_rmapi_runtime_userd_ready(gpu_id: u32, verified_pm_resume: bool);
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_rmapi_dyn_bar1_ready(gpu_id: u32, static_end: u64);
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_rmapi_bar1_static_ready(gpu_id: u32, static_end: u64);
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_rmapi_bar1_static_clear(gpu_id: u32);
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_rmapi_note_kernel_status(escape: u32, id: u32, status: u32);
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_rmapi_dyn_bar1_is_live(gpu_id: u32) -> bool;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_rmapi_drop_revoked_dmabuf_pins(gpu_id: u32);
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_rmapi_revoke_runtime_userd(gpu_id: u32, pm_lost: bool);
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_rmapi_os_acquire_kms_pages(
        token: u64,
        expected_bytes: u64,
        out_pages: *mut *mut core::ffi::c_void,
        out_page_count: *mut u32,
        out_cache: *mut u32,
        out_pin_token: *mut u64,
    ) -> i32;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_acpi_nvpcf_present() -> bool;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_acpi_eval_nvpcf_dsm(
        subfunc: u32,
        in_buf: *const u8,
        in_len: u16,
        out_buf: *mut u8,
        inout_len: *mut u16,
    ) -> i32;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_rmapi_os_file_owner(filp: *mut core::ffi::c_void) -> u64;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_rmapi_os_ctl_fd_owner(descriptor: i32) -> u64;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_os_tgid() -> u32;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_current_tgid() -> u32;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_current_start_time() -> u64;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_current_nice() -> i32;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_current_uid() -> u32;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_current_comm(out: *mut u8, len: usize);
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_current_has_desktop_cap() -> bool;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_os_capable_admin() -> bool;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_os_capable_nice() -> bool;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_uvm_pma_window_enabled() -> bool;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_pci_drain_removed_dma(pci: *mut core::ffi::c_void) -> i32;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_rmapi_retire_pci_dma(pci: *mut core::ffi::c_void);
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_pci_put(pci: *mut core::ffi::c_void);
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_pci_pdev(pci: *mut core::ffi::c_void) -> *mut core::ffi::c_void;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_pci_bar0_info(
        pci: *mut core::ffi::c_void,
        mapped: *mut u64,
        physical: *mut u64,
        bytes: *mut u64,
    ) -> i32;
    fn nv_rs_disable_ecc() -> bool;
    #[cfg(all(not(nv_rs_edu_guest), not(feature = "host"), not(test)))]
    fn nv_rs_rmapi_purge_pgraph_rc_gpu(gpu_id: u32);
    #[cfg(nv_rs_edu_guest)]
    fn vm_small_video_heap() -> bool;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_rmapi_evict_mapped_enabled() -> bool;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_rmapi_gtt_evict_enabled() -> bool;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_uvm_trylock() -> bool;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_uvm_unlock();
    #[cfg(all(not(nv_rs_edu_guest), not(test)))]
    fn nv_rs_firmware_installed(name: *const u8) -> bool;
    #[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
    fn fixture_pci_create() -> *mut core::ffi::c_void;
    #[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
    fn fixture_pci_close(pci: *mut core::ffi::c_void) -> i32;
    #[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
    fn fixture_mmio_enable();
    #[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
    fn fixture_mmio_disable();
    #[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
    fn fixture_mmio_fail_read(offset: u64);
    #[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
    fn fixture_mmio_set(offset: u64, value: u32);
    #[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
    fn fixture_prom_set(bytes: *const u8, size: usize);
    #[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
    fn nv_rs_test_rmapi_alloc_fails(fails: bool);
    #[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
    fn nv_rs_rmapi_fast_post_nonstall(gpu_id: u32, mask: u32) -> u32;
    #[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
    fn nv_rs_test_fast_nonstall_reset();
    #[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
    fn nv_rs_test_fast_nonstall_clear_posts();
    #[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
    fn nv_rs_test_fast_nonstall_is_ready() -> bool;
    #[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
    fn nv_rs_test_fast_nonstall_posted_count(owner: u64) -> u32;
    #[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
    fn nv_rs_test_fast_nonstall_total_posts() -> u32;
    #[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
    fn nv_rs_test_set_current_task(
        active: bool,
        tgid: u32,
        start_time: u64,
        uid: u32,
        nice: i32,
        has_desktop_cap: bool,
    );
    #[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
    fn nv_rs_test_last_power_cap_mw() -> u32;
    #[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
    fn nv_rs_test_rom_acpi_image_set(img: *const u8);
    #[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
    fn nv_rs_test_rom_acpi_set_image(image: *const u8, image_len: usize);
    #[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
    fn nv_rs_test_rom_acpi_fail_once(offset: u32);
    #[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
    fn nv_rs_test_rom_acpi_fail_call(call: u32);
    #[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
    fn nv_rs_test_rom_acpi_stats(
        calls: *mut u32,
        offset: *mut u32,
        bytes: *mut u32,
        pci: *mut *mut core::ffi::c_void,
    );
    #[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
    fn nv_rs_test_rom_acpi_reset();
}

pub(crate) struct VersionLockGuard {
    #[cfg(test)]
    _guard: std::sync::MutexGuard<'static, ()>,
}

impl VersionLockGuard {
    #[inline(always)]
    pub(crate) fn acquire() -> Self {
        #[cfg(not(test))]
        {
            // SAFETY: `nv_rs_version_lock` is a leaf C mutex (`nv_rs_version_lock_mtx`)
            // that is paired with `nv_rs_version_unlock` in `Drop` and never acquired recursively.
            unsafe {
                nv_rs_version_lock();
            }
            Self {}
        }
        #[cfg(test)]
        {
            assert!(
                !TEST_VERSION_LOCK_HELD.with(|held| held.get()),
                "VersionLockGuard must not be acquired recursively on the same thread"
            );
            let _guard = TEST_VERSION_MUTEX
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            TEST_VERSION_LOCK_HELD.with(|held| held.set(true));
            Self { _guard }
        }
    }
}

impl Drop for VersionLockGuard {
    #[inline(always)]
    fn drop(&mut self) {
        #[cfg(not(test))]
        // SAFETY: Matches the `nv_rs_version_lock()` acquisition in `VersionLockGuard::acquire`.
        unsafe {
            nv_rs_version_unlock();
        }
        #[cfg(test)]
        {
            // Clear the thread-local ownership flag strictly before `_guard` drops and
            // releases `TEST_VERSION_MUTEX`, so the next acquirer never observes stale state.
            assert!(
                TEST_VERSION_LOCK_HELD.with(|held| held.replace(false)),
                "VersionLockGuard dropped without matching acquire on this thread"
            );
        }
    }
}

/// The command of an `NV_ESC_RM_CONTROL` (`0x2a`) whose header holds one.
#[inline(always)]
fn rm_control_cmd(escape: u32, top: &[u8]) -> Option<u32> {
    if escape != 0x2a || top.len() < 12 {
        return None;
    }
    Some(u32::from_le_bytes([top[8], top[9], top[10], top[11]]))
}

#[inline(always)]
fn is_build_version_escape(escape: u32, top: &[u8]) -> bool {
    matches!(
        rm_control_cmd(escape, top),
        Some(
            nv_rs_core::rmapi::client::CMD_BUILD_VERSION
                | nv_rs_core::rmapi::client::CMD_BUILD_VERSION_V2
        )
    )
}

/// A control that reads `GLOBAL_VERSION_STORE` with the issuing file's negotiated version, so it runs under the
/// version lock like every other reader of the store.
#[inline(always)]
fn serves_negotiated_version_escape(escape: u32, top: &[u8]) -> bool {
    rm_control_cmd(escape, top).is_some_and(nv_rs_core::rmapi::client::serves_negotiated_version)
}

pub(crate) mod kernel_alloc {
    use crate::kernel_vec::{AutoKernelVec, Heap};
    use core::ffi::c_void;
    use nv_rs_core::rmapi::slab::{RmAlloc, SlotStorage, VecStorage};

    unsafe extern "C" {
        fn nv_rs_rmapi_kvzalloc(size: usize) -> *mut c_void;
        fn nv_rs_rmapi_kvfree(ptr: *mut c_void);
    }

    /// `nv_rs_rmapi_kvzalloc`/`nv_rs_rmapi_kvfree`, which count the RM API
    /// node's live allocations.
    pub struct RmapiHeap;
    // SAFETY: `kvzalloc(GFP_KERNEL)` behind a live-allocation counter: exclusive
    // zeroed memory or NULL, aligned to at least 8 bytes; `kvfree` from any thread.
    unsafe impl Heap for RmapiHeap {
        const INITIAL_CAP: usize = 16;
        #[inline]
        fn alloc(bytes: usize) -> *mut c_void {
            unsafe { nv_rs_rmapi_kvzalloc(bytes) }
        }
        #[inline]
        unsafe fn free(pointer: *mut c_void) {
            unsafe { nv_rs_rmapi_kvfree(pointer) }
        }
    }

    /// Growable kernel-heap array that frees itself when dropped. `ControlNode`
    /// is serialized by `nv_rs_rmapi_lock`, and `EMPTY` is an immutable
    /// constant template with null pointers.
    pub type RmapiVec<T> = AutoKernelVec<T, RmapiHeap>;

    impl<T> SlotStorage<T> for RmapiVec<Option<T>> {
        const EMPTY: Self = Self::empty();
        #[inline]
        fn as_slice(&self) -> &[Option<T>] {
            self.0.as_slice()
        }
        #[inline]
        fn as_mut_slice(&mut self) -> &mut [Option<T>] {
            self.0.as_mut_slice()
        }
        #[inline]
        fn push_none(&mut self) -> Option<usize> {
            self.0.push(None)
        }
        #[inline]
        fn pop_slot(&mut self) {
            self.0.pop_owned();
        }
    }

    impl<T> VecStorage<T> for RmapiVec<T> {
        const EMPTY: Self = Self::empty();
        #[inline]
        fn as_slice(&self) -> &[T] {
            self.0.as_slice()
        }
        #[inline]
        fn as_mut_slice(&mut self) -> &mut [T] {
            self.0.as_mut_slice()
        }
        #[inline]
        fn clear(&mut self) {
            AutoKernelVec::clear(self);
        }
        #[inline]
        fn clear_and_free(&mut self) {
            AutoKernelVec::clear(self);
            self.0.clear_and_free();
        }
        #[inline]
        fn try_push(&mut self, value: T) -> bool {
            self.0.push(value).is_some()
        }
        #[inline]
        fn pop(&mut self) -> Option<T> {
            self.0.pop_owned()
        }
        #[inline]
        fn reserve_total(&mut self, min_cap: usize) -> bool {
            self.0.reserve_total(min_cap)
        }
    }

    pub struct KernelAlloc;

    impl RmAlloc for KernelAlloc {
        type Slots<T> = RmapiVec<Option<T>>;
        type Vec<T> = RmapiVec<T>;
    }
}

static EMPTY: Node = Node::new();
#[cfg(not(nv_rs_edu_guest))]
static mut LIVE_ENGINES: LiveEnginePool = LiveEnginePool::new();
/// Set under the RMAPI mutex whenever a post-switch CE register snapshot fails and marks a GPU
/// `CeState::Invalidated`, enabling zero-overhead on-demand recovery on subsequent RMAPI calls.
#[cfg(not(nv_rs_edu_guest))]
static mut ANY_CE_INVALIDATED: bool = false;

/// Attempts to refresh any GPU currently in `CeState::Invalidated` from live BAR0 CE registers
/// (called under the RMAPI mutex). Copy-class admission and CE topology controls stay blocked
/// until a verified `CeMapping` is read back; keeps `ANY_CE_INVALIDATED` true while any active
/// or parked GPU remains `Invalidated`.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
unsafe fn refresh_invalidated_ce_states(node: &mut Node) {
    let engines = unsafe { &mut *ptr::addr_of_mut!(LIVE_ENGINES) };
    engines.retry_pending_ce_topology(&node.classes.channels, |gid| {
        node.gpus.invalidate_ce_for_gpu(gid);
    });
    let still_invalidated = node
        .gpus
        .refresh_invalidated_ce(|gid| engines.ce_snapshot_for_gpu(gid));
    unsafe { ANY_CE_INVALIDATED = still_invalidated || engines.any_ce_topology_pending() };
}
#[cfg(all(test, not(nv_rs_edu_guest)))]
pub(crate) fn test_engine_pool() -> *mut LiveEnginePool {
    ptr::addr_of_mut!(LIVE_ENGINES)
}

/// Caller holds the RM API node lock and has no outstanding borrow of the live engines.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn with_live_engines_locked<T>(run: impl FnOnce(&mut LiveEnginePool) -> T) -> T {
    run(unsafe { &mut *ptr::addr_of_mut!(LIVE_ENGINES) })
}
#[cfg(not(nv_rs_edu_guest))]
static mut RMAPI_NODE_PTR: *mut Node = ptr::null_mut();

/// VBIOS-derived board facts read from a GSP-RM GPU's PROM before the RM node lock is taken
/// and published by [`ga10x_facts`] under the lock.
#[cfg(not(nv_rs_edu_guest))]
#[derive(Clone, Copy, Default)]
pub(crate) struct Ga10xVbiosFacts {
    pub(crate) bios: Option<(u32, u8)>,
    pub(crate) clocks: Option<nv_rs_core::rmapi::nvml_ctrl::VbiosP0Clocks>,
    pub(crate) perf_test_spec: Option<nv_rs_core::rmapi::nvml_ctrl::PerfTestSpec>,
    pub(crate) ecc_capable: Option<bool>,
    pub(crate) pwr_limits: Option<nv_rs_core::rmapi::nvml_ctrl::PwrLimits>,
    pub(crate) chip_sku: [u8; 4],
    /// GSP-RM was already running at this open, so the power cap in force is not the default.
    pub(crate) reopened: bool,
}

/// Reads the VBIOS-derived facts a GSP-RM GPU publishes (`BIOSDATA` version, P0 clocks, perf
/// test spec, ECC gate, `PWR_POLICY` power envelope and chip SKU) from the GPU PROM, with the
/// same ACPI `_ROM` fallback as the pre-GSP activation path. Reads only; no register writes.
///
/// The caller invokes this outside `nv_rs_rmapi_node_lock` and passes the result to
/// [`ga10x_facts`].
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) unsafe fn ga10x_read_vbios_facts(pci: *mut core::ffi::c_void) -> Ga10xVbiosFacts {
    let rd = |off: u64| -> u32 {
        let mut v = 0u32;
        // SAFETY: Caller guarantees `pci` is a live PCI adapter handle.
        let _ = unsafe { nv_rs_pci_read32(pci, off, &mut v) };
        v
    };
    read_ga10x_vbios_facts_from(pci, rd)
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn read_ga10x_vbios_facts_from(
    pci: *mut core::ffi::c_void,
    rd: impl Fn(u64) -> u32 + Copy,
) -> Ga10xVbiosFacts {
    use nv_rs_core::rmapi::nvml_ctrl as nc;
    let mut out = Ga10xVbiosFacts::default();
    // Keep the GSP runtime path's unconditional PERF TEST SPEC read: its BIT 'P' table does
    // not require the `B` version token.
    out.perf_test_spec = nc::read_prom_perf_test_spec(&rd);
    let mut bios = nc::read_prom_bios_version(&rd);
    let mut pwr_limits = None;
    if bios.is_some() {
        out.clocks = nc::read_prom_vbios_clocks(&rd);
        out.ecc_capable = nc::read_prom_vbios_ecc_capable(&rd);
        pwr_limits = nc::read_prom_vbios_pwr_limits(&rd);
    } else {
        // Fall back to ACPI `_ROM` when the BAR0 PROM has no readable BIOS version, keeping
        // the BAR0 values for any fact the ACPI page does not provide.
        if let Some(mut page) = crate::devinit_bringup::HeapBuf::alloc(4096) {
            let mut acpi_cache = nc::CachedPromPage::new(page.as_mut_slice());
            let acpi_fetch = |pg: u32, dst: &mut [u8]| {
                // SAFETY: `pci` is the live owned PCI token for this probe (or null in host tests); `dst` is valid.
                unsafe { crate::rom_acquire::read_acpi_rom_chunk(pci, pg, dst) }.is_ok()
            };
            let acpi_bver = nc::read_prom_bios_version(|addr| acpi_cache.read32(addr, acpi_fetch));
            if !acpi_cache.take_read_failure()
                && let Some(acpi) = acpi_bver
            {
                bios = Some(acpi);
                let acpi_clocks =
                    nc::read_prom_vbios_p0_clocks(|addr| acpi_cache.read32(addr, acpi_fetch));
                let acpi_clocks = if acpi_cache.take_read_failure() {
                    None
                } else {
                    acpi_clocks
                };
                let try_rd = |a| Some(rd(a));
                out.clocks = acpi_clocks.or_else(|| nc::try_read_prom_vbios_p0_clocks(try_rd));
                let acpi_ecc =
                    nc::read_prom_vbios_ecc_capable(|addr| acpi_cache.read32(addr, acpi_fetch));
                let acpi_ecc = if acpi_cache.take_read_failure() {
                    None
                } else {
                    acpi_ecc
                };
                out.ecc_capable = acpi_ecc.or_else(|| nc::read_prom_vbios_ecc_capable(&rd));
                out.clocks = nc::with_vpstate_v10_from_acpi_or_bar0(
                    out.clocks,
                    nc::VpstateV10Clock::Boost,
                    &mut acpi_cache,
                    acpi_fetch,
                    try_rd,
                );
                let acpi_pwr =
                    nc::read_prom_vbios_pwr_limits(|addr| acpi_cache.read32(addr, acpi_fetch));
                let acpi_pwr = if acpi_cache.take_read_failure() {
                    None
                } else {
                    acpi_pwr
                };
                pwr_limits = acpi_pwr.or_else(|| nc::read_prom_vbios_pwr_limits(&rd));
                let acpi_oc =
                    nc::read_prom_vbios_factory_oc(|addr| acpi_cache.read32(addr, acpi_fetch));
                let acpi_oc = if acpi_cache.take_read_failure() {
                    None
                } else {
                    acpi_oc
                };
                let factory_oc = acpi_oc.or_else(|| nc::try_read_prom_vbios_factory_oc(try_rd));
                out.clocks = nc::with_factory_oc(out.clocks, factory_oc);
                // Last on this page cache, so that a failed fetch here costs no other value; and
                // a page that failed for another reader is fetched again.
                acpi_cache.clear_failed_page();
                out.clocks = nc::with_vpstate_v10_from_acpi_or_bar0(
                    out.clocks,
                    nc::VpstateV10Clock::Rated,
                    &mut acpi_cache,
                    acpi_fetch,
                    try_rd,
                );
            }
        }
        if bios.is_none() {
            out.clocks = nc::read_prom_vbios_clocks(&rd);
            out.ecc_capable = nc::read_prom_vbios_ecc_capable(&rd);
            pwr_limits = nc::read_prom_vbios_pwr_limits(&rd);
        }
    }
    out.pwr_limits = pwr_limits;
    out.chip_sku = nc::read_prom_chip_sku(&rd).unwrap_or([0; 4]);
    out.bios = bios;
    out
}

/// Publishes the read VBIOS facts into `facts` and the per-GPU power-limit slot. The caller
/// holds `nv_rs_rmapi_node_lock`.
#[cfg(not(nv_rs_edu_guest))]
fn apply_ga10x_vbios_facts(facts: &mut GpuFacts, gpu_id: u32, vbios: &Ga10xVbiosFacts) {
    if let Some((version, oem)) = vbios.bios {
        facts.bios_version = version;
        facts.bios_oem_version = oem;
        // Only a version that was read: after a failed first read the fields still hold the
        // registration seed, which the procfs `Video BIOS:` line must not print.
        facts.bios_version_read = true;
    }
    facts.vbios_clocks = vbios.clocks;
    facts.perf_test_spec = vbios.perf_test_spec;
    facts.vbios_ecc_capable = vbios.ecc_capable;
    if vbios.reopened {
        // GSP-RM kept running with the cap in force, which may be an operator's: record the
        // envelope without publishing its default as the cap. A failed read keeps the last one.
        if let Some(limits) = vbios.pwr_limits.filter(|limits| limits.is_ordered()) {
            facts.vbios_pwr_limits = Some(limits);
            if let Some(slot) = power_limit_slot(gpu_id, true) {
                store_vbios_power_limits(slot, limits.min_mw, limits.default_mw, limits.max_mw);
            }
        }
    } else if let Some(limits) = vbios.pwr_limits {
        facts.set_vbios_pwr_limits(limits);
        set_gpu_vbios_power_limits(gpu_id, limits.min_mw, limits.default_mw, limits.max_mw);
    } else {
        facts.clear_vbios_pwr_limits();
        clear_gpu_vbios_power_limits(gpu_id, facts.arch(), facts.pci_device_id);
    }
    facts.vbios_chip_sku = vbios.chip_sku;
}

/// The facts of a GA10x GPU run by GSP-RM (`ga10x.rs`): the user video-memory range of its heap split and the UUID
/// GSP-RM reports (the UVM node finds GPUs by UUID), its GC6 / GC-OFF support for `/proc/.../power`, and the
/// VBIOS-derived board facts read before the boot. The caller holds the RM API node's lock.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn ga10x_facts(
    gpu_id: u32,
    base: u64,
    last: u64,
    uuid: Option<[u8; 16]>,
    mobile: bool,
    zero_fb_display: Option<bool>,
    gcx: nv_rs_core::gpu::ga10x_gsp::GcxSupport,
    vbios: &Ga10xVbiosFacts,
    bar1_mappable_end: u64,
) {
    unsafe {
        nv_rs_rmapi_set_gcx_support(gpu_id, gcx.gc6(), gcx.gcoff());
        let node_ptr = RMAPI_NODE_PTR;
        if node_ptr.is_null() {
            return;
        }
        if let Some(facts) = (*node_ptr).gpus.facts_mut(gpu_id) {
            facts.video = Some(nv_rs_core::rmapi::memory::VideoRegion { base, last });
            facts.mobile = mobile;
            if let Some(uuid) = uuid {
                facts.uuid = uuid;
            }
            apply_ga10x_vbios_facts(facts, gpu_id, vbios);
        }
        (*node_ptr)
            .classes
            .memory
            .set_bar1_mappable_end(gpu_id, bar1_mappable_end);
        (*node_ptr).gpus.set_mobile(gpu_id, mobile);
        (*node_ptr).gpus.set_zero_fb(gpu_id, zero_fb_display);
    }
}

/// ACPI NVPCF notify `0xc0` (`rm_acpi_nvpcf_notify`). The caller holds the RM API node's lock.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn ga10x_nvpcf_event() {
    let node_ptr = unsafe { RMAPI_NODE_PTR };
    if !node_ptr.is_null() {
        crate::gsp_route::post_nvpcf_events(unsafe { &*node_ptr });
    }
}

/// True when the RM API node exists. The caller holds the RM API node's lock.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn ga10x_memory_ready() -> bool {
    unsafe { !RMAPI_NODE_PTR.is_null() }
}

/// The caller holds the RM API node's lock.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn ga10x_scrub_armed(gpu_id: u32) -> bool {
    unsafe {
        let node_ptr = RMAPI_NODE_PTR;
        if node_ptr.is_null() {
            return false;
        }
        (*node_ptr).classes.memory.scrub_armed(gpu_id)
    }
}

/// The caller holds the RM API node's lock.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn ga10x_arm_scrub(gpu_id: u32) -> bool {
    unsafe {
        let node_ptr = RMAPI_NODE_PTR;
        if node_ptr.is_null() {
            return false;
        }
        (*node_ptr).classes.memory.arm_scrub(gpu_id)
    }
}

/// The caller holds the RM API node's lock.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn ga10x_scrub_closed(gpu_id: u32) -> bool {
    unsafe {
        let node_ptr = RMAPI_NODE_PTR;
        if node_ptr.is_null() {
            return false;
        }
        (*node_ptr).classes.memory.scrub_closed(gpu_id)
    }
}

/// The caller holds the RM API node's lock.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn ga10x_disarm_scrub(gpu_id: u32) {
    unsafe {
        let node_ptr = RMAPI_NODE_PTR;
        if node_ptr.is_null() {
            return;
        }
        (*node_ptr).classes.memory.disarm_scrub(gpu_id);
    }
}

/// The caller holds the RM API node's lock. The next arm queues the heap zero again.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn ga10x_forget_heap_zeroed(gpu_id: u32) {
    unsafe {
        let node_ptr = RMAPI_NODE_PTR;
        if node_ptr.is_null() {
            return;
        }
        (*node_ptr).classes.memory.forget_heap_zeroed(gpu_id);
    }
}

/// Gives back every chunk lent for `gpu_id`. The caller holds the RM API node's lock.
#[cfg(not(nv_rs_edu_guest))]
fn spill_return_all(node: &mut Node, gpu_id: u32) {
    for i in 0..8 * crate::ga10x_mem::SPILL_SLOTS {
        // SAFETY: the caller holds the RM API node's lock, which guards SPILL_LENT.
        let (gpu, handle) = unsafe { (*ptr::addr_of!(SPILL_LENT))[i] };
        if gpu == gpu_id && handle != 0 {
            spill_return(node, gpu_id, u64::from(handle));
        }
    }
}

/// The caller holds the RM API node's lock. Applies the destruct decision to the
/// span table. A null node has nothing to release.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn ga10x_apply_scrub_release(
    gpu_id: u32,
    waited: bool,
    client_stopped: bool,
    reached: Option<u32>,
    zero: &mut dyn FnMut(u64, u64) -> bool,
) {
    unsafe {
        let node_ptr = RMAPI_NODE_PTR;
        if node_ptr.is_null() {
            return;
        }
        nv_rs_core::rmapi::channel::apply_scrub_release_table(
            &mut (*node_ptr).classes.memory,
            gpu_id,
            waited,
            client_stopped,
            reached,
            zero,
        );
    }
}

/// The caller holds the RM API node's lock. Zeros spans parked after a drop.
/// A null node has nothing parked. False: the zero failed and the gpu is closed.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn ga10x_prepare_dropped_boot(
    gpu_id: u32,
    zero: &mut dyn FnMut(u64, u64) -> bool,
) -> bool {
    unsafe {
        let node_ptr = RMAPI_NODE_PTR;
        if node_ptr.is_null() {
            return true;
        }
        nv_rs_core::rmapi::channel::prepare_dropped_boot(
            &mut (*node_ptr).classes.memory,
            gpu_id,
            zero,
        )
    }
}

/// The caller holds the RM API node's lock. Queues this load's zero of the free
/// client heap `[base, last]` (`channel::zero_client_heap`). False: no node, or
/// the zero was not queued and the gpu is closed.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn ga10x_zero_client_heap(
    gpu_id: u32,
    base: u64,
    last: u64,
    submit: &mut dyn FnMut(u64, u64, &mut dyn FnMut(u64, u64, u32) -> bool) -> bool,
) -> bool {
    unsafe {
        let node_ptr = RMAPI_NODE_PTR;
        if node_ptr.is_null() {
            return false;
        }
        nv_rs_core::rmapi::channel::zero_client_heap(
            &mut (*node_ptr).classes.memory,
            gpu_id,
            nv_rs_core::rmapi::memory::VideoRegion { base, last },
            submit,
        )
    }
}

/// `memory::Table::used_video_backings`.
///
/// # Safety
/// The caller holds the RM API node's lock, and no exclusive reference to the node.
#[cfg(not(any(test, nv_rs_edu_guest)))]
pub(crate) unsafe fn ga10x_used_video_backings() -> usize {
    // SAFETY: the node stays while the lock is held, and the caller has no exclusive reference to it.
    unsafe { RMAPI_NODE_PTR.as_ref() }.map_or(0, |node| node.classes.memory.used_video_backings())
}

/// The used video memory of a GPU (`memory::Table::visit_used_video`): it allocates nothing. False: no node, or the
/// walk ended early.
///
/// # Safety
/// The caller holds the RM API node's lock, and no exclusive reference to the node.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn ga10x_visit_used_video(
    gpu_id: u32,
    seen: &mut nv_rs_core::rmapi::backing_set::BackingSet<'_>,
    visit: &mut dyn FnMut(nv_rs_core::rmapi::memory::Extent) -> bool,
) -> bool {
    // SAFETY: the node stays while the lock is held, and the caller has no exclusive reference to it.
    unsafe { RMAPI_NODE_PTR.as_ref() }.is_some_and(|node| node.classes.memory.visit_used_video(gpu_id, seen, visit))
}

/// The caller holds the RM API node's lock. False when the node is missing or the hold list is full.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn ga10x_hold_video(gpu_id: u32) -> bool {
    unsafe {
        let node_ptr = RMAPI_NODE_PTR;
        if node_ptr.is_null() {
            return false;
        }
        (*node_ptr).classes.memory.hold_video(gpu_id)
    }
}

/// The caller holds the RM API node's lock.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn ga10x_clear_video_hold(gpu_id: u32) {
    unsafe {
        let node_ptr = RMAPI_NODE_PTR;
        if node_ptr.is_null() {
            return;
        }
        (*node_ptr).classes.memory.clear_video_hold(gpu_id);
    }
}

/// The GPU's RUSD buffer, linked to the GSP-RM just booted (`gsp_route::rusd_link`). The caller holds the RM API
/// node's lock.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn ga10x_rusd_link(g: &mut crate::ga10x::Ga10xGpu) {
    unsafe {
        let node_ptr = RMAPI_NODE_PTR;
        if node_ptr.is_null() {
            return;
        }
        crate::gsp_route::rusd_link(&mut *node_ptr, &mut KernelOs, g);
    }
}

/// The hwmon sample of a GMCAPI-release GPU from its RUSD buffer (`gsp_route::rusd_hwmon_sample`); empty without
/// the RM API node. The caller holds the RM API node's lock.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn ga10x_rusd_hwmon_sample(
    g: &mut crate::ga10x::Ga10xGpu,
) -> nv_rs_core::gpu::hwmon_telemetry::HwmonSample {
    unsafe {
        let node_ptr = RMAPI_NODE_PTR;
        if node_ptr.is_null() {
            return nv_rs_core::gpu::hwmon_telemetry::HwmonSample::default();
        }
        crate::gsp_route::rusd_hwmon_sample(&mut *node_ptr, &mut KernelOs, g)
    }
}

/// Host CPU-RM handler for `0x0000_013b` (`NV0000_CTRL_CMD_SYSTEM_NVPCF_GET_POWER_MODE_INFO`)
/// backed by ACPI `\_SB.NPCF._DSM` when present on laptop platforms.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn handle_host_nvpcf_013b(
    node: &Node,
    caller_is_admin: bool,
    params: &mut [u8],
) -> nv_rs_abi::NvStatus {
    use nv_rs_core::gpu::nvpcf;
    use nv_rs_core::rmapi::status;

    if params.len() != nvpcf::LEN_NVPCF_GET_POWER_MODE_INFO_580 {
        return status::INVALID_PARAM_STRUCT;
    }
    let gpu_id = nv_rs_core::le::idx::u32(params, 4);
    let gpu_present = node.gpus.facts(gpu_id).is_some();
    let scratch_bytes = 2 * nvpcf::NVPCF_DSM_SCRATCH_BYTES;
    let raw = crate::ga10x_gsp::alloc_zeroed(scratch_bytes);
    if raw.is_null() {
        return status::INSUFFICIENT_RESOURCES;
    }
    // SAFETY: `alloc_zeroed` returned `scratch_bytes` exclusively owned writable bytes.
    let scratch = unsafe { core::slice::from_raw_parts_mut(raw, scratch_bytes) };
    let (s_in, s_out) = scratch.split_at_mut(nvpcf::NVPCF_DSM_SCRATCH_BYTES);
    let st = nvpcf::handle_nvpcf_013b(
        params,
        gpu_present,
        caller_is_admin,
        s_in,
        s_out,
        |subfunc, inp, out| {
            let mut len = out.len().min(u16::MAX as usize) as u16;
            let in_ptr = if inp.is_empty() {
                core::ptr::null()
            } else {
                inp.as_ptr()
            };
            let in_len = inp.len().min(u16::MAX as usize) as u16;
            // SAFETY: `in_ptr` is null when `in_len == 0` or points to `in_len` readable bytes;
            // `out.as_mut_ptr()` points to `len` writable bytes; `len` is a valid stack local.
            let rc = unsafe {
                nv_rs_acpi_eval_nvpcf_dsm(subfunc, in_ptr, in_len, out.as_mut_ptr(), &mut len)
            };
            if rc == 0 && usize::from(len) <= out.len() {
                Some(usize::from(len))
            } else {
                None
            }
        },
    );
    crate::ga10x_gsp::free(raw);
    st
}

/// Updates `GpuFacts` and Linux `/sys/class/hwmon` from an active GSP-RM telemetry poll.
/// The caller holds the RM API node's lock.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn ga10x_publish_telemetry(
    gpu_id: u32,
    temp_c: Option<u32>,
    power_mw: Option<u32>,
    gpc_khz: Option<u32>,
    mclk_khz: Option<u32>,
    gpu_util_pct: Option<u32>,
    mem_util_pct: Option<u32>,
    power_cap_mw: u32,
    temp_max_c: u32,
    temp_crit_c: u32,
) {
    if power_cap_mw != 0 {
        publish_gsp_power_cap_mw(gpu_id, power_cap_mw);
    }
    // GSP telemetry updates live samples; GSP memory-clock validity stays Unread.
    unsafe {
        if power_cap_mw != 0 || temp_max_c != 0 || temp_crit_c != 0 {
            #[cfg(not(test))]
            nv_rs_hwmon_set_limits(gpu_id, power_cap_mw, temp_max_c, temp_crit_c);
        }
        let sample = nv_rs_core::gpu::hwmon_telemetry::HwmonSample::from_optional_readings(
            temp_c,
            power_mw,
            gpc_khz,
            mclk_khz,
            gpu_util_pct,
            mem_util_pct,
        );
        if sample.valid_mask != 0 {
            #[cfg(not(test))]
            nv_rs_hwmon_update_sample(gpu_id, &sample);
        }
        #[cfg(not(test))]
        nv_rs_hwmon_mark_polled(gpu_id);
        let node_ptr = RMAPI_NODE_PTR;
        if node_ptr.is_null() {
            return;
        }
        let Some(f) = (*node_ptr).gpus.facts_mut(gpu_id) else {
            return;
        };
        if let Some(c) = temp_c {
            f.temp_celsius = c as i32;
        }
        if let Some(mw) = power_mw {
            f.live_power_mw = mw;
        }
        if let Some(khz) = gpc_khz {
            f.live_gpc_khz = khz;
        }
        if let Some(khz) = mclk_khz {
            f.live_mclk_khz = khz;
            f.live_mclk_observed = true;
        }
        if let Some(pct) = gpu_util_pct {
            f.live_gpu_util_pct = pct;
        }
        if let Some(pct) = mem_util_pct {
            f.live_mem_util_pct = pct;
        }
    }
}

/// The GPUs whose worker published a state. A slot is free again after the GPU's removal
/// ([`release_live_state`]).
#[cfg(not(nv_rs_edu_guest))]
static LIVE_CLOCK_STATE_GPU_IDS: [nv_rs_core::gpu::telemetry_validity::GpuSlotKey; 32] =
    [const { nv_rs_core::gpu::telemetry_validity::GpuSlotKey::empty() }; 32];

#[cfg(not(nv_rs_edu_guest))]
static LIVE_CLOCK_STATE_VALUES: [core::sync::atomic::AtomicU32; 32] =
    [const { core::sync::atomic::AtomicU32::new(0) }; 32];
/// Time for which the power limit held the GPC clock below the rated clock, in ns, since the
/// runtime worker started, by the slot of `LIVE_CLOCK_STATE_GPU_IDS`.
#[cfg(not(nv_rs_edu_guest))]
static LIVE_POWER_CAP_NS: [core::sync::atomic::AtomicU64; 32] =
    [const { core::sync::atomic::AtomicU64::new(0) }; 32];
/// The temperature of the HBM2 plus one, 0 without a reading, by the slot of `LIVE_CLOCK_STATE_GPU_IDS`.
#[cfg(not(nv_rs_edu_guest))]
static LIVE_HBM_CELSIUS: [core::sync::atomic::AtomicU32; 32] =
    [const { core::sync::atomic::AtomicU32::new(0) }; 32];
/// Cumulative board energy in mJ integrated from the runtime worker's power readings since the
/// worker started (`stock divergence SD-3278`), by the slot of `LIVE_CLOCK_STATE_GPU_IDS`.
#[cfg(not(nv_rs_edu_guest))]
static LIVE_ENERGY_MJ: [core::sync::atomic::AtomicU64; 32] =
    [const { core::sync::atomic::AtomicU64::new(0) }; 32];
/// In `LIVE_CLOCK_STATE_VALUES`, next to the `CLOCK_REASON_*` bits: the P8 low-power state.
#[cfg(not(nv_rs_edu_guest))]
const LIVE_CLOCK_STATE_LOW_POWER: u32 = 1 << 31;

#[cfg(not(nv_rs_edu_guest))]
static LIVE_CLOCK_STATE_DIRTY: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

#[cfg(not(nv_rs_edu_guest))]
use live_fan::{activate_live_fan_slot_locked, clear_live_fan_slot, sync_live_fan_state};

#[cfg(not(nv_rs_edu_guest))]
pub(crate) mod live_fan {
    use super::{nv_rs_live_fan_lock_acquire, nv_rs_live_fan_lock_release, GpuFacts, Node, NvStatus};
    use crate::clock::LinuxClock;
    use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
    use nv_rs_core::gpu::{
        fan_cooler::{LiveFanCoolerIdentity, LivePmuFanStatus},
        telemetry_validity::{find_gpu_slot, find_or_claim_gpu_slot, GpuSlotKey},
    };

    const LIVE_FAN_SLOT_COUNT: usize = 32;
    /// For this long clients see an answer of the PMU, as in hwmon (`NV_RS_HWMON_MIRROR_MAX_AGE_MS`).
    const LIVE_FAN_MAX_AGE_NS: u64 = 2_000_000_000;

    struct LiveFanSlot {
        generation: u32,
        identity: Option<LiveFanCoolerIdentity>,
        pwm_fxp16: Option<u32>,
        status: Result<LivePmuFanStatus, NvStatus>,
        /// When `pwm_fxp16` and `status` are too old, `u64::MAX` without them.
        expires_ns: u64,
        info_pending: bool,
        status_pending: bool,
    }

    impl LiveFanSlot {
        const fn empty_with(generation: u32) -> Self {
            Self {
                generation,
                identity: None,
                pwm_fxp16: None,
                status: Err(NvStatus::NOT_SUPPORTED),
                expires_ns: u64::MAX,
                info_pending: false,
                status_pending: false,
            }
        }

        fn set_status(&mut self, pwm_fxp16: Option<u32>, status: Result<LivePmuFanStatus, NvStatus>, expires_ns: u64) {
            self.pwm_fxp16 = pwm_fxp16;
            self.status = status;
            self.expires_ns = expires_ns;
            self.status_pending = true;
        }

        fn sync(&mut self, facts: &mut GpuFacts, now_ns: u64) {
            // Nobody has answered the worker since then, or it did not ask.
            if now_ns >= self.expires_ns {
                self.set_status(None, Err(nv_rs_core::rmapi::status::TIMEOUT), u64::MAX);
            }
            if self.generation != facts.live_fan_gen {
                return;
            }
            // The RM fan controls reconcile the independently published fields.
            if self.info_pending {
                facts.live_fan_cooler_identity = self.identity;
                self.info_pending = false;
            }
            if self.status_pending {
                facts.live_fan_pwm_fxp16 = self.pwm_fxp16;
                facts.live_fan_pmu_status = self.status.ok();
                facts.live_fan_query_error = self.status.err();
                self.status_pending = false;
            }
        }
    }

    struct LiveFanSlots(core::cell::UnsafeCell<[LiveFanSlot; LIVE_FAN_SLOT_COUNT]>);

    // SAFETY: The payload can only be accessed through a LiveFanLockGuard.
    unsafe impl Sync for LiveFanSlots {}

    static LIVE_FAN_SLOTS: LiveFanSlots = LiveFanSlots(core::cell::UnsafeCell::new(
        [const { LiveFanSlot::empty_with(0) }; LIVE_FAN_SLOT_COUNT],
    ));
    static LIVE_FAN_KEYS: [GpuSlotKey; LIVE_FAN_SLOT_COUNT] =
        [const { GpuSlotKey::empty() }; LIVE_FAN_SLOT_COUNT];
    static NEXT_LIVE_FAN_GEN: AtomicU32 = AtomicU32::new(1);
    static LIVE_FAN_DIRTY: AtomicBool = AtomicBool::new(false);
    /// The first `expires_ns` of all slots. Only [`sync_live_fan_state`] uses it, under the node mutex.
    static LIVE_FAN_NEXT_EXPIRY_NS: AtomicU64 = AtomicU64::new(u64::MAX);

    /// Leaf guard. The node mutex, when needed, is already held by the caller.
    struct LiveFanLockGuard(core::marker::PhantomData<*mut ()>);

    impl LiveFanLockGuard {
        fn acquire() -> Self {
            // SAFETY: Call sites take the leaf lock once and perform only bounded data access.
            unsafe { nv_rs_live_fan_lock_acquire() };
            Self(core::marker::PhantomData)
        }

        fn slot_mut(&mut self, index: usize) -> &mut LiveFanSlot {
            // SAFETY: The guard owns the lock and its mutable borrow limits the slot borrow.
            unsafe { &mut (*LIVE_FAN_SLOTS.0.get())[index] }
        }

        fn publication_slot(&mut self, gpu_id: u32, generation: u32) -> Option<&mut LiveFanSlot> {
            let slot = self.slot_mut(find_gpu_slot(&LIVE_FAN_KEYS, gpu_id)?);
            if generation == 0 || slot.generation != generation {
                return None;
            }
            // Readers take the leaf lock before inspecting the pending payload.
            LIVE_FAN_DIRTY.store(true, Ordering::Release);
            Some(slot)
        }
    }

    impl Drop for LiveFanLockGuard {
        fn drop(&mut self) {
            // SAFETY: This non-Send guard was created by acquiring the lock on this task.
            unsafe { nv_rs_live_fan_lock_release() };
        }
    }

    fn reset_live_fan_facts(facts: &mut GpuFacts, generation: u32) {
        facts.live_fan_gen = generation;
        facts.live_fan_pwm_fxp16 = None;
        facts.live_fan_cooler_identity = None;
        facts.live_fan_pmu_status = None;
        facts.live_fan_query_error = None;
    }

    /// Starts a fresh publication epoch under the node mutex, after runtime startup succeeds.
    #[inline(never)]
    pub(super) fn activate_live_fan_slot_locked(facts: &mut GpuFacts, gpu_id: u32) {
        let generation = {
            let mut guard = LiveFanLockGuard::acquire();
            if let Some(index) = find_or_claim_gpu_slot(&LIVE_FAN_KEYS, gpu_id) {
                let mut generation = NEXT_LIVE_FAN_GEN.fetch_add(1, Ordering::Relaxed);
                if generation == 0 {
                    generation = NEXT_LIVE_FAN_GEN.fetch_add(1, Ordering::Relaxed);
                }
                *guard.slot_mut(index) = LiveFanSlot::empty_with(generation);
                generation
            } else {
                0
            }
        };
        reset_live_fan_facts(facts, generation);
    }

    /// Invalidates the generation and reclaims its slot under the caller's node mutex.
    /// Pass `None` if the node or its GPU facts have already been removed.
    #[inline(never)]
    pub(crate) fn clear_live_fan_slot(facts: Option<&mut GpuFacts>, gpu_id: u32) {
        if let Some(facts) = facts {
            reset_live_fan_facts(facts, 0);
        }
        let mut guard = LiveFanLockGuard::acquire();
        if let Some(index) = find_gpu_slot(&LIVE_FAN_KEYS, gpu_id) {
            *guard.slot_mut(index) = LiveFanSlot::empty_with(0);
            LIVE_FAN_KEYS[index].clear();
        }
    }

    /// Captures a publication generation before the runtime worker samples the GPU.
    pub(crate) fn live_fan_generation(gpu_id: u32) -> Option<u32> {
        let mut guard = LiveFanLockGuard::acquire();
        let index = find_gpu_slot(&LIVE_FAN_KEYS, gpu_id)?;
        Some(guard.slot_mut(index).generation)
    }

    /// Sets or clears cooler identity for the captured generation. Returns false for a retired epoch.
    pub(crate) fn publish_live_fan_info(
        gpu_id: u32,
        generation: u32,
        identity: Option<LiveFanCoolerIdentity>,
    ) -> bool {
        let mut guard = LiveFanLockGuard::acquire();
        let Some(slot) = guard.publication_slot(gpu_id, generation) else {
            return false;
        };
        slot.identity = identity;
        slot.info_pending = true;
        true
    }

    /// Publishes PWM and PMU status together. The error is what the status control returns.
    pub(crate) fn publish_live_fan_status(
        gpu_id: u32,
        generation: u32,
        pwm_fxp16: Option<u32>,
        status: Result<LivePmuFanStatus, NvStatus>,
    ) -> bool {
        let expires_ns = LinuxClock.monotonic_ns().saturating_add(LIVE_FAN_MAX_AGE_NS);
        let mut guard = LiveFanLockGuard::acquire();
        let Some(slot) = guard.publication_slot(gpu_id, generation) else {
            return false;
        };
        slot.set_status(pwm_fxp16, status, expires_ns);
        true
    }

    /// Applies pending data and drops answers that are too old, under the node mutex. The node mutex also serializes key changes.
    #[inline(never)]
    pub(super) fn sync_live_fan_state(node: &mut Node) {
        let now_ns = LinuxClock.monotonic_ns();
        let dirty = LIVE_FAN_DIRTY.swap(false, Ordering::AcqRel);
        if !dirty && now_ns < LIVE_FAN_NEXT_EXPIRY_NS.load(Ordering::Relaxed) {
            return;
        }
        let mut next_ns = u64::MAX;
        for (index, key) in LIVE_FAN_KEYS.iter().enumerate() {
            let gpu_id = key.load();
            if gpu_id != u32::MAX
                && let Some(facts) = node.gpus.facts_mut(gpu_id)
            {
                let mut guard = LiveFanLockGuard::acquire();
                let slot = guard.slot_mut(index);
                slot.sync(facts, now_ns);
                next_ns = next_ns.min(slot.expires_ns);
            }
        }
        LIVE_FAN_NEXT_EXPIRY_NS.store(next_ns, Ordering::Relaxed);
    }

    #[cfg(all(test, feature = "host"))]
    mod tests {
        use super::*;
        use crate::rmapi_node::{add_test_gpu, test_rmapi_node};
        use nv_rs_core::gpu::fan_cooler::LiveFanCoolerInfo;

        #[test]
        fn retired_slots_can_be_reused_for_more_than_32_gpu_ids() {
            let mut facts = GpuFacts::new(0x1400_00a1, 0x1dba_10de, 0, 0);
            for gpu_id in 0x10000..0x1001f {
                activate_live_fan_slot_locked(&mut facts, gpu_id);
                assert_ne!(facts.live_fan_gen, 0);
            }
            for gpu_id in 0x1001f..0x10047 {
                activate_live_fan_slot_locked(&mut facts, gpu_id);
                let generation = facts.live_fan_gen;
                assert_eq!(live_fan_generation(gpu_id), Some(generation));
                clear_live_fan_slot(Some(&mut facts), gpu_id);
                assert_eq!(live_fan_generation(gpu_id), None);
                assert!(!publish_live_fan_status(gpu_id, generation, Some(1), Err(NvStatus(0x65))));
            }
            for gpu_id in 0x10000..0x1001f {
                assert!(live_fan_generation(gpu_id).is_some());
                clear_live_fan_slot(None, gpu_id);
            }
        }

        #[test]
        fn sync_checks_generation_and_preserves_typed_fan_data_until_retirement() {
            let fixture = test_rmapi_node();
            let gpu_id = add_test_gpu(fixture.node, 91, 0x1dba, 0x1400_00a1);
            // SAFETY: The serial kernel-unit test owns this node exclusively.
            let node = unsafe { &mut *fixture.node };
            assert_eq!(live_fan_generation(gpu_id), None);
            let facts = node.gpus.facts_mut(gpu_id).unwrap();
            activate_live_fan_slot_locked(facts, gpu_id);
            let stale = facts.live_fan_gen;
            let identity = LiveFanCoolerIdentity {
                cooler_slot: 4,
                cooler_type: 2,
                info: LiveFanCoolerInfo {
                    cooler_idx: [4, 7, 0xff, 0xff],
                    flags: 0x47,
                    tach_rate: 2,
                    tach_supported: true,
                    control_unit: 2,
                    tach_pin: 13,
                    pwm_source: 10,
                    pwm_freq_hz: 27_000,
                    max_fan_min_time_ms: 5_000,
                    ..LiveFanCoolerInfo::DEFAULT
                },
            };
            let status = LivePmuFanStatus {
                cooler_slot: 4,
                cooler_type: 2,
                fw_cooler_type: 7,
                control_unit: 2,
                rpm_curr: 1200,
                pwm_requested_fxp16: 0x6000,
                max_fan_active: true,
                pwm_actual_fxp16: 0x4e00,
                rpm_target: 1500,
                rpm_last: 1180,
                rpm_min: 1100,
                rpm_max: 3770,
                pwm_min_fxp16: 0x3333,
                pwm_max_fxp16: 0x1_0000,
                bounded_level_scale: true,
            };
            let pwm = Some(status.pwm_actual_fxp16);
            let sample = Ok(status);
            assert!(publish_live_fan_info(gpu_id, stale, Some(identity)));
            assert!(publish_live_fan_status(gpu_id, stale, pwm, sample));
            activate_live_fan_slot_locked(facts, gpu_id);
            let active = facts.live_fan_gen;
            assert_ne!(active, stale);
            assert!(!publish_live_fan_info(gpu_id, stale, Some(identity)));
            assert!(!publish_live_fan_status(gpu_id, stale, pwm, sample));
            sync_live_fan_state(node);
            let facts = node.gpus.facts(gpu_id).unwrap();
            assert_eq!(facts.live_fan_cooler_identity, None);
            assert_eq!(facts.live_fan_pmu_status, None);
            let unknown = LivePmuFanStatus {
                control_unit: 0,
                ..status
            };
            let conflict = LivePmuFanStatus {
                cooler_slot: 5,
                cooler_type: 1,
                control_unit: 1,
                ..status
            };
            assert!(publish_live_fan_info(gpu_id, active, Some(identity)));
            for sample in [Ok(unknown), Ok(conflict), Err(NvStatus(0x65)), Ok(status)] {
                assert!(publish_live_fan_status(gpu_id, active, pwm, sample));
                sync_live_fan_state(node);
                let facts = node.gpus.facts(gpu_id).unwrap();
                assert_eq!(facts.live_fan_cooler_identity, Some(identity));
                assert_eq!(facts.live_fan_pmu_status, sample.ok());
                assert_eq!(facts.live_fan_query_error, sample.err());
                assert_eq!(facts.live_fan_pwm_fxp16, pwm);
            }
            assert!(publish_live_fan_info(gpu_id, active, None));
            sync_live_fan_state(node);
            let facts = node.gpus.facts(gpu_id).unwrap();
            assert_eq!(facts.live_fan_cooler_identity, None);
            assert_eq!(facts.live_fan_pmu_status, sample.ok());
            assert_eq!(facts.live_fan_pwm_fxp16, pwm);
            assert!(publish_live_fan_info(gpu_id, active, Some(identity)));
            sync_live_fan_state(node);
            let facts = node.gpus.facts_mut(gpu_id).unwrap();
            assert_eq!(facts.live_fan_pmu_status, Some(status));
            // The answer ages out by itself, and the cooler stays. The next answer is there at once.
            // SAFETY: the fixture's clock, in a serial test.
            unsafe { super::super::fixture_clock_stop_host_time(true) };
            assert!(publish_live_fan_status(gpu_id, active, pwm, sample));
            for (wait_ns, seen) in [(LIVE_FAN_MAX_AGE_NS - 1, true), (1, false), (0, false)] {
                // SAFETY: as above.
                unsafe { super::super::fixture_clock_advance(wait_ns) };
                sync_live_fan_state(node);
                let facts = node.gpus.facts(gpu_id).unwrap();
                assert_eq!(facts.live_fan_pmu_status, Some(status).filter(|_| seen));
                assert_eq!(facts.live_fan_query_error, (!seen).then_some(nv_rs_core::rmapi::status::TIMEOUT));
                assert_eq!(facts.live_fan_pwm_fxp16, pwm.filter(|_| seen));
                assert_eq!(facts.live_fan_cooler_identity, Some(identity));
            }
            assert!(publish_live_fan_status(gpu_id, active, pwm, sample));
            sync_live_fan_state(node);
            // SAFETY: as above.
            unsafe { super::super::fixture_clock_stop_host_time(false) };
            let facts = node.gpus.facts_mut(gpu_id).unwrap();
            assert_eq!(facts.live_fan_pmu_status, Some(status));
            facts.live_fan_query_error = Some(NvStatus(0x65));
            clear_live_fan_slot(Some(facts), gpu_id);
            assert_eq!(facts.live_fan_query_error, None);
            assert_eq!(facts.live_fan_gen, 0);
            assert_eq!(facts.live_fan_cooler_identity, None);
            assert_eq!(facts.live_fan_pmu_status, None);
            assert_eq!(facts.live_fan_pwm_fxp16, None);
            assert!(!publish_live_fan_info(gpu_id, active, Some(identity)));
        }
    }
}

/// Runs `store` with the slot of the GPU, and lets the next request apply what it stored
/// ([`sync_live_clock_state`]). Nothing waits for the node lock, and nothing is lost while it is held.
#[cfg(not(nv_rs_edu_guest))]
fn publish_live_state(gpu_id: u32, store: impl FnOnce(usize)) {
    if let Some(index) = nv_rs_core::gpu::telemetry_validity::find_or_claim_gpu_slot(
        &LIVE_CLOCK_STATE_GPU_IDS,
        gpu_id,
    ) {
        store(index);
        LIVE_CLOCK_STATE_DIRTY.store(true, core::sync::atomic::Ordering::Release);
    }
}

/// Publishes the reading of `hbm_temperature::hottest_stack`, also when it is that there is none.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn set_live_hbm_celsius(gpu_id: u32, celsius: Option<u8>) {
    let word = celsius.map_or(0, |celsius| u32::from(celsius) + 1);
    publish_live_state(gpu_id, |index| {
        LIVE_HBM_CELSIUS[index].store(word, core::sync::atomic::Ordering::Release)
    });
}

/// Nothing refreshes the state of this GPU any more: its runtime ended or did not start.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn end_live_state(gpu_id: u32) {
    set_live_clock_state(gpu_id, false, 0);
    set_live_hbm_celsius(gpu_id, None);
}

/// Frees the slot of a removed GPU for another one, its values first. The caller holds the node
/// lock and has joined the GPU's runtime worker, so nothing publishes for this GPU any more.
#[cfg(not(nv_rs_edu_guest))]
fn release_live_state(gpu_id: u32) {
    use core::sync::atomic::Ordering;
    if let Some(index) = nv_rs_core::gpu::telemetry_validity::find_gpu_slot(
        &LIVE_CLOCK_STATE_GPU_IDS,
        gpu_id,
    ) {
        LIVE_CLOCK_STATE_VALUES[index].store(0, Ordering::Release);
        LIVE_POWER_CAP_NS[index].store(0, Ordering::Release);
        LIVE_HBM_CELSIUS[index].store(0, Ordering::Release);
        LIVE_ENERGY_MJ[index].store(0, Ordering::Release);
        LIVE_CLOCK_STATE_GPU_IDS[index].clear();
    }
}

/// Publishes whether the GPU's idle P-state governor is currently holding a P8 low-power state, and
/// why the worker holds the GPC clock below its target (`thermal_power::CLOCK_REASON_*`), without
/// blocking on `nv_rs_rmapi_node_lock` (which `RM_FREE` may hold while waiting on the runtime
/// worker to service a GR reset).
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn set_live_clock_state(gpu_id: u32, low_power: bool, reasons: u32) {
    let low_power = if low_power { LIVE_CLOCK_STATE_LOW_POWER } else { 0 };
    publish_live_state(gpu_id, |index| {
        LIVE_CLOCK_STATE_VALUES[index]
            .store(low_power | reasons, core::sync::atomic::Ordering::Release)
    });
}

/// Adds to the power capping time of the GPU. [`set_live_clock_state`], which the worker calls
/// next, publishes it.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn add_live_power_cap_time(gpu_id: u32, ns: u64) {
    if let Some(index) = nv_rs_core::gpu::telemetry_validity::find_or_claim_gpu_slot(
        &LIVE_CLOCK_STATE_GPU_IDS,
        gpu_id,
    ) {
        LIVE_POWER_CAP_NS[index].fetch_add(ns, core::sync::atomic::Ordering::AcqRel);
    }
}

/// Starts the power capping time of the GPU at 0, for a new runtime worker.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn reset_live_power_cap_time(gpu_id: u32) {
    publish_live_state(gpu_id, |index| {
        LIVE_POWER_CAP_NS[index].store(0, core::sync::atomic::Ordering::Release)
    });
}

/// Adds integrated board energy in mJ for `gpu_id` (`stock divergence SD-3278`).
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn add_live_energy_mj(gpu_id: u32, mj: u64) {
    if mj != 0 {
        publish_live_state(gpu_id, |index| {
            let _ = LIVE_ENERGY_MJ[index].try_update(
                core::sync::atomic::Ordering::AcqRel,
                core::sync::atomic::Ordering::Acquire,
                |total| Some(total.saturating_add(mj)),
            );
        });
    }
}

/// Resets integrated board energy to 0 when a new runtime worker starts (`stock divergence SD-3278`).
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn reset_live_energy_mj(gpu_id: u32) {
    publish_live_state(gpu_id, |index| {
        LIVE_ENERGY_MJ[index].store(0, core::sync::atomic::Ordering::Release);
    });
}

/// Applies any nonblocking runtime-worker clock state updates into `node.gpus` while the
/// caller already holds `nv_rs_rmapi_node_lock`.
#[cfg(not(nv_rs_edu_guest))]
fn sync_live_clock_state(node: &mut Node) {
    use core::sync::atomic::Ordering;
    if !LIVE_CLOCK_STATE_DIRTY.swap(false, Ordering::AcqRel) {
        return;
    }
    for (index, key) in LIVE_CLOCK_STATE_GPU_IDS.iter().enumerate() {
        let gpu_id = key.load();
        if gpu_id == u32::MAX {
            continue;
        }
        if let Some(f) = node.gpus.facts_mut(gpu_id) {
            let state = LIVE_CLOCK_STATE_VALUES[index].load(Ordering::Acquire);
            f.live_pstate_low_power = state & LIVE_CLOCK_STATE_LOW_POWER != 0;
            f.clock_reasons = state & !LIVE_CLOCK_STATE_LOW_POWER;
            f.power_cap_time_ns = LIVE_POWER_CAP_NS[index].load(Ordering::Acquire);
            let hbm = LIVE_HBM_CELSIUS[index].load(Ordering::Acquire);
            f.hbm_celsius = hbm.checked_sub(1).map(|celsius| celsius as u8);
            f.live_energy_mj = LIVE_ENERGY_MJ[index].load(Ordering::Acquire);
        }
    }
}

/// Lock-free lookup of the latest runtime-worker P8 low-power flag for `gpu_id`, if published.
#[cfg(not(nv_rs_edu_guest))]
fn live_pstate_low_power_for(gpu_id: u32) -> Option<bool> {
    use core::sync::atomic::Ordering;
    let index = nv_rs_core::gpu::telemetry_validity::find_gpu_slot(
        &LIVE_CLOCK_STATE_GPU_IDS,
        gpu_id,
    )?;
    let state = LIVE_CLOCK_STATE_VALUES[index].load(Ordering::Acquire);
    Some(state & LIVE_CLOCK_STATE_LOW_POWER != 0)
}

/// A new runtime worker starts the power capping time at 0, also in the facts that had the old sum.
#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn live_power_cap_time_starts_again_with_a_new_worker() {
    let _pool = lock_test_engine_pool();
    let test_node = test_rmapi_node();
    let gpu_id = add_test_gpu(test_node.node, 0x6c, 0x1db5, 0x1400_00a1);
    let published = || {
        // SAFETY: the test owns the node.
        unsafe {
            sync_live_clock_state(&mut *test_node.node);
            (*test_node.node).gpus.facts(gpu_id).unwrap().power_cap_time_ns
        }
    };
    reset_live_power_cap_time(gpu_id);
    add_live_power_cap_time(gpu_id, 200);
    set_live_clock_state(gpu_id, false, 0);
    assert_eq!(published(), 200);
    reset_live_power_cap_time(gpu_id);
    assert_eq!(published(), 0);
}

/// Integrated energy accumulates monotonically while the worker runs and resets on a new worker.
#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn live_energy_mj_accumulates_and_resets_with_a_new_worker() {
    let _pool = lock_test_engine_pool();
    let test_node = test_rmapi_node();
    let gpu_id = add_test_gpu(test_node.node, 0x6d, 0x1db5, 0x1400_00a1);
    // SAFETY: the test owns the node exclusively under `lock_test_engine_pool`.
    let published = || unsafe { sync_live_clock_facts(test_node.node, gpu_id).4 };
    reset_live_energy_mj(gpu_id);
    add_live_energy_mj(gpu_id, 12_000);
    add_live_energy_mj(gpu_id, 0);
    add_live_energy_mj(gpu_id, 8_500);
    assert_eq!(published(), 20_500);
    add_live_energy_mj(gpu_id, u64::MAX);
    add_live_energy_mj(gpu_id, 1);
    assert_eq!(published(), u64::MAX);
    reset_live_energy_mj(gpu_id);
    assert_eq!(published(), 0);
}

/// The runtime worker's clock state reaches the facts of its GPU, and ends with the worker.
#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn live_clock_state_carries_the_reasons_next_to_the_low_power_state() {
    use nv_rs_core::gpu::thermal_power::{CLOCK_REASON_SW_POWER_CAP, CLOCK_REASON_SW_THERMAL};
    let _pool = lock_test_engine_pool();
    let test_node = test_rmapi_node();
    let gpu_id = add_test_gpu(test_node.node, 0x6b, 0x1db5, 0x1400_00a1);
    for (low_power, reasons) in [
        (false, CLOCK_REASON_SW_POWER_CAP | CLOCK_REASON_SW_THERMAL),
        (true, 0),
        (false, CLOCK_REASON_SW_THERMAL),
        (false, 0),
    ] {
        set_live_clock_state(gpu_id, low_power, reasons);
        assert_eq!(live_pstate_low_power_for(gpu_id), Some(low_power));
        // SAFETY: the test owns the node.
        let facts = unsafe {
            sync_live_clock_state(&mut *test_node.node);
            (*test_node.node).gpus.facts(gpu_id).unwrap()
        };
        assert_eq!((facts.live_pstate_low_power, facts.clock_reasons), (low_power, reasons));
    }
}

/// The next request sees the last reading of the memory's temperature, also when that is `None`.
/// The reading ends with the worker.
#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn no_request_sees_an_old_memory_temperature() {
    let _pool = lock_test_engine_pool();
    let test_node = test_rmapi_node();
    let [a, b] = [0x6d, 0x6e].map(|bus| add_test_gpu(test_node.node, bus, 0x1db5, 0x1400_00a1));
    let seen = || {
        // SAFETY: the test owns the node.
        let node = unsafe { &mut *test_node.node };
        sync_live_clock_state(node);
        [a, b].map(|gpu_id| node.gpus.facts(gpu_id).unwrap().hbm_celsius)
    };
    assert_eq!(seen(), [None, None]);
    set_live_hbm_celsius(a, Some(64));
    set_live_hbm_celsius(b, Some(0));
    assert_eq!(seen(), [Some(64), Some(0)]);
    set_live_clock_state(a, true, 0);
    assert_eq!(seen(), [Some(64), Some(0)]);
    set_live_hbm_celsius(a, None);
    assert_eq!(seen(), [None, Some(0)]);
    set_live_hbm_celsius(a, Some(64));
    end_live_state(a);
    assert_eq!(seen(), [None, Some(0)]);
    end_live_state(b);
}

#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
unsafe fn sync_live_clock_facts(node: *mut Node, gpu_id: u32) -> (bool, u32, u64, Option<u8>, u64) {
    // SAFETY: caller owns the test node exclusively and serializes static slot access.
    let node = unsafe { &mut *node };
    sync_live_clock_state(node);
    let f = node.gpus.facts(gpu_id).unwrap();
    (f.live_pstate_low_power, f.clock_reasons, f.power_cap_time_ns, f.hbm_celsius, f.live_energy_mj)
}

/// The table serves any number of GPUs, one after the other, and none sees a value of the one before.
#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn a_removed_gpu_gives_its_live_state_slot_back() {
    use nv_rs_core::gpu::thermal_power::CLOCK_REASON_SW_POWER_CAP;
    let _pool = lock_test_engine_pool();
    let test_node = test_rmapi_node();
    // SAFETY: the test owns the node exclusively under `lock_test_engine_pool`.
    let seen = |gpu_id| unsafe { sync_live_clock_facts(test_node.node, gpu_id) };
    // One more GPU than slots. The first has the ID 0, which is a valid one.
    for bus in 0..=LIVE_CLOCK_STATE_GPU_IDS.len() as u8 {
        let gpu_id = add_test_gpu(test_node.node, bus, 0x1db5, 0x1400_00a1);
        // Claims the slot and shows what is in it.
        publish_live_state(gpu_id, |_| ());
        assert_eq!(seen(gpu_id), (false, 0, 0, None, 0));
        add_live_power_cap_time(gpu_id, 200);
        set_live_clock_state(gpu_id, true, CLOCK_REASON_SW_POWER_CAP);
        set_live_hbm_celsius(gpu_id, Some(64));
        add_live_energy_mj(gpu_id, 900);
        assert_eq!(seen(gpu_id), (true, CLOCK_REASON_SW_POWER_CAP, 200, Some(64), 900));
        // SAFETY: the test owns the node, and no worker runs.
        unsafe {
            assert_eq!(nv_rs_rmapi_gpu_remove(test_node.node, 0, bus, 0), 0);
            inforom::nv_rs_rmapi_gpu_inforom_remove(gpu_id, 0);
        }
        assert_eq!(live_pstate_low_power_for(gpu_id), Some(true));
        end_live_state(gpu_id);
        nv_rs_rmapi_gpu_release_power_slot(gpu_id);
        assert_eq!(live_pstate_low_power_for(gpu_id), None);
    }
}

/// On PCI removal without an RMAPI minor (for example after failed registration with an already
/// admitted worker), `nv_rs_rmapi_gpu_inforom_remove` runs before the final PCI owner join and
/// must keep the GPU's live-state slot intact so a second GPU cannot reuse it while the worker
/// still ticks or calls `end_live_state`. The post-join slot release frees and zeroes it once.
#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn live_state_slot_stays_owned_until_post_join_release() {
    use core::sync::atomic::Ordering;
    use nv_rs_core::gpu::{
        telemetry_validity::find_gpu_slot,
        thermal_power::CLOCK_REASON_SW_POWER_CAP,
    };
    let _pool = lock_test_engine_pool();
    let test_node = test_rmapi_node();
    let (a, b) = (0x0000_7400, 0x0000_7500);
    reset_live_power_cap_time(a);
    add_live_power_cap_time(a, 100);
    set_live_clock_state(a, true, CLOCK_REASON_SW_POWER_CAP);
    set_live_hbm_celsius(a, Some(64));
    let slot_a = find_gpu_slot(&LIVE_CLOCK_STATE_GPU_IDS, a).unwrap();

    // Missing-minor PCI remove runs InfoROM cleanup before `pci_driver.c` joins `a`'s owner.
    // SAFETY: the test owns the node and serializes slot access under `lock_test_engine_pool`.
    unsafe { inforom::nv_rs_rmapi_gpu_inforom_remove(a, 0) };
    assert_eq!(find_gpu_slot(&LIVE_CLOCK_STATE_GPU_IDS, a), Some(slot_a));

    // A second GPU claiming a slot while `a`'s worker still runs must get a distinct slot and
    // stay isolated from `a`'s remaining tick and `end_live_state`.
    reset_live_power_cap_time(b);
    add_live_power_cap_time(b, 17);
    set_live_hbm_celsius(b, Some(51));
    let slot_b = find_gpu_slot(&LIVE_CLOCK_STATE_GPU_IDS, b).unwrap();
    assert_ne!(slot_b, slot_a);
    add_live_power_cap_time(a, 900);
    end_live_state(a);
    assert_eq!(find_gpu_slot(&LIVE_CLOCK_STATE_GPU_IDS, a), Some(slot_a));
    assert_eq!(LIVE_POWER_CAP_NS[slot_a].load(Ordering::Acquire), 1_000);
    assert_eq!(LIVE_POWER_CAP_NS[slot_b].load(Ordering::Acquire), 17);
    assert_eq!(LIVE_HBM_CELSIUS[slot_b].load(Ordering::Acquire), 52);

    // After PCI's final owner join, slot release frees and zeroes `a`'s slot for clean reuse.
    nv_rs_rmapi_gpu_release_power_slot(a);
    assert_eq!(find_gpu_slot(&LIVE_CLOCK_STATE_GPU_IDS, a), None);
    assert_eq!(LIVE_CLOCK_STATE_VALUES[slot_a].load(Ordering::Acquire), 0);
    assert_eq!(LIVE_POWER_CAP_NS[slot_a].load(Ordering::Acquire), 0);
    assert_eq!(LIVE_HBM_CELSIUS[slot_a].load(Ordering::Acquire), 0);
    assert_eq!(LIVE_POWER_CAP_NS[slot_b].load(Ordering::Acquire), 17);

    let c = add_test_gpu(test_node.node, 0x76, 0x1db5, 0x1400_00a1);
    publish_live_state(c, |_| ());
    assert_eq!(find_gpu_slot(&LIVE_CLOCK_STATE_GPU_IDS, c), Some(slot_a));
    // SAFETY: the test owns the node exclusively under `lock_test_engine_pool`.
    assert_eq!(unsafe { sync_live_clock_facts(test_node.node, c) }, (false, 0, 0, None, 0));
    // SAFETY: the test owns the node.
    assert_eq!(unsafe { nv_rs_rmapi_gpu_remove(test_node.node, 0, 0x76, 0) }, 0);
    nv_rs_rmapi_gpu_release_power_slot(c);
    nv_rs_rmapi_gpu_release_power_slot(b);
    assert_eq!(find_gpu_slot(&LIVE_CLOCK_STATE_GPU_IDS, c), None);
    assert_eq!(find_gpu_slot(&LIVE_CLOCK_STATE_GPU_IDS, b), None);
}

/// Bytes of a GV100's video memory its BAR1 identity window maps from VRAM 0 (`bar1_bringup`'s
/// initial window — 252 MiB on 256 MiB BAR1 SKUs, 2 GiB - 2 MiB on >= 2 GiB BAR1 SKUs —
/// or what `extend_bar1_identity_map` extended it to); 0 without a window.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn bar1_identity_bytes(gpu_id: u32) -> u64 {
    if let Some(e) = unsafe { (*ptr::addr_of!(LIVE_ENGINES)).by_gpu(gpu_id) } {
        return if e.bar1_identity_base == 0 {
            0
        } else if e.bar1_ext_bytes != 0 {
            e.bar1_ext_bytes
        } else {
            e.bar1_identity_bytes
        };
    }
    let gsp_bytes = crate::gsp_bringup::bar1_identity_window_locked(gpu_id).1;
    if gsp_bytes != 0 {
        gsp_bytes
    } else {
        crate::ga10x::bar1_mapped_end(gpu_id)
    }
}

/// True when `gpu_id` has an active Volta/GSP runtime engine whose BAR1 identity map
/// failed to establish (`bar1_identity_base == 0` or mapped length `0`) and dynamic BAR1
/// is not active.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn bar1_identity_unmapped(gpu_id: u32) -> bool {
    unsafe {
        (*ptr::addr_of!(LIVE_ENGINES))
            .by_gpu(gpu_id)
            .is_some_and(|e| {
                matches!(
                    e.arch_mode,
                    crate::rmapi_engine::EngineArchMode::VoltaGv100
                        | crate::rmapi_engine::EngineArchMode::GspRm(_)
                ) && !e.has_dynamic_bar1()
                    && (e.bar1_identity_base == 0
                        || (e.bar1_ext_bytes == 0 && e.bar1_identity_bytes == 0))
            })
    }
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn bar1_dynamic_active(gpu_id: u32) -> bool {
    // SAFETY: Caller holds `nv_rs_rmapi_node_lock`, serializing all `LIVE_ENGINES` access.
    let engines = unsafe { &*ptr::addr_of!(LIVE_ENGINES) };
    bar1_dynamic_active_in(engines, gpu_id)
}

#[cfg(not(nv_rs_edu_guest))]
fn bar1_dynamic_active_in(engines: &LiveEnginePool, gpu_id: u32) -> bool {
    engines.by_gpu(gpu_id).is_some_and(|e| e.has_dynamic_bar1())
        || crate::ga10x::has_dynamic_bar1(gpu_id)
}

#[cfg(not(nv_rs_edu_guest))]
fn bar1_allows_static_modeset_prefix(gpu_id: u32) -> bool {
    !bar1_dynamic_active(gpu_id) || crate::ga10x::has_static_bar1_client_prefix(gpu_id)
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn bar1_static_prefix_end(gpu_id: u32) -> u64 {
    crate::ga10x::static_bar1_prefix_end(gpu_id)
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn mark_dyn_bar1_ready(gpu_id: u32, static_end: u64) {
    // SAFETY: Caller does not hold `nv_rs_rmapi_node_lock`; `nv_rs_rmapi_dyn_bar1_ready` opens
    // dynamic BAR1 admission and revokes any pre-activation dma-bufs above `static_end`.
    unsafe { nv_rs_rmapi_dyn_bar1_ready(gpu_id, static_end) };
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn mark_bar1_static_ready(gpu_id: u32, static_end: u64) {
    // SAFETY: Caller does not hold `nv_rs_rmapi_node_lock`; publishes the verified static BAR1
    // extent without enabling dynamic BAR1 admission and revokes dma-bufs above it.
    unsafe { nv_rs_rmapi_bar1_static_ready(gpu_id, static_end) };
}

/// Withdraws the static BAR1 ceiling published by [`mark_bar1_static_ready`] after a failed
/// GPU open has restored the previous BAR1 root. The dma-bufs revoked above that ceiling
/// stay revoked; only the published limit (and dynamic admission) is cleared.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn clear_bar1_static_state(gpu_id: u32) {
    // SAFETY: Caller does not hold `nv_rs_rmapi_node_lock`; the C helper takes the dyn-BAR1
    // locks and clears only the published static ceiling for this GPU.
    unsafe { nv_rs_rmapi_bar1_static_clear(gpu_id) };
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn revoke_runtime_bar1(gpu_id: u32, pm_lost: bool) {
    // SAFETY: Caller does not hold `nv_rs_rmapi_node_lock`, matching `rmapi_node.c` revocation lock order.
    unsafe { nv_rs_rmapi_revoke_runtime_userd(gpu_id, pm_lost) };
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn release_bar1_mappings_locked(gpu_id: u32) {
    // SAFETY: Caller holds `nv_rs_rmapi_node_lock`, which guards `RMAPI_NODE_PTR`, its memory
    // table, and revoked dma-buf pin release before dynamic BAR1 teardown. Check presence before
    // borrowing `&mut Node` so `nv_rs_rmapi_drop_revoked_dmabuf_pins` can safely re-enter
    // `nv_rs_rmapi_dmabuf_unpin` with no overlapping `&mut Node` reference.
    unsafe {
        if !(*ptr::addr_of!(RMAPI_NODE_PTR)).is_null() {
            nv_rs_rmapi_drop_revoked_dmabuf_pins(gpu_id);
        }
        if let Some(node) = live_rmapi_node_mut() {
            node.classes
                .memory
                .release_bar1_mappings_for_gpu(&mut KernelOs, gpu_id);
        }
    }
}

/// Tells the channels of every program that its GPU goes away ([`crate::gsp_route::fail_channels`]).
///
/// # Safety
/// The caller holds `nv_rs_rmapi_node_lock` and no reference to the node.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn fail_channels_locked(
    g: &mut crate::ga10x::Ga10xGpu,
    why: crate::gsp_route::ChannelsEnd,
) {
    // SAFETY: the caller's contract
    let node = unsafe { live_rmapi_node_mut() };
    crate::gsp_route::fail_channels(g, node.map(|n| &n.classes), why);
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn bar1_dynamic_stats(gpu_id: u32) -> Option<(u64, u64)> {
    unsafe {
        (*ptr::addr_of!(LIVE_ENGINES))
            .by_gpu(gpu_id)
            .and_then(|e| e.bar1_dynamic_stats())
    }
    .or_else(|| crate::ga10x::bar1_dynamic_stats(gpu_id))
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn bar1_dynamic_map_raw(
    gpu_id: u32,
    extents: &[(u64, u64)],
    read_only: bool,
    allow_discontig: bool,
    out_extents: &mut crate::kernel_vec::KernelVec<nv_rs_core::rmapi::memory::Extent>,
) -> Result<u64, nv_rs_abi::NvStatus> {
    unsafe {
        if !nv_rs_rmapi_dyn_bar1_is_live(gpu_id) {
            return Err(nv_rs_core::rmapi::status::NOT_SUPPORTED);
        }
        if let Some(engine) = (*ptr::addr_of_mut!(LIVE_ENGINES)).by_gpu_mut(gpu_id) {
            return engine.bar1_map_dynamic(extents, read_only, allow_discontig, out_extents);
        }
    }
    crate::ga10x::bar1_map_dynamic(gpu_id, extents, read_only, allow_discontig, out_extents)
}

/// The status of an RM/CPU BAR1 map: a full dynamic window is stock's `NV_ERR_NO_MEMORY` (`0x51`;
/// `gvaspaceAlloc_IMPL` returns it for every `eheapAlloc` failure, `gpu_vaspace.c:1213-1217`, 620.85.02).
/// dma-buf maps skip this, so there a full window stays `0x1a` and becomes `-ENOSPC` (stock divergence SD-34).
#[cfg(not(nv_rs_edu_guest))]
fn rm_bar1_map_status(st: nv_rs_abi::NvStatus) -> nv_rs_abi::NvStatus {
    use nv_rs_core::rmapi::status;
    if st == status::INSUFFICIENT_RESOURCES {
        status::NO_MEMORY
    } else {
        st
    }
}

/// Dynamic BAR1 map for RM/CPU mappings, see [`rm_bar1_map_status`].
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) fn bar1_dynamic_map(
    gpu_id: u32,
    extents: &[(u64, u64)],
    read_only: bool,
    allow_discontig: bool,
    out_extents: &mut crate::kernel_vec::KernelVec<nv_rs_core::rmapi::memory::Extent>,
) -> Result<u64, nv_rs_abi::NvStatus> {
    bar1_dynamic_map_raw(gpu_id, extents, read_only, allow_discontig, out_extents)
        .map_err(rm_bar1_map_status)
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) fn bar1_dynamic_map_contiguous(
    gpu_id: u32,
    vram_phys: u64,
    len: u64,
    read_only: bool,
) -> Result<(u64, u64), nv_rs_abi::NvStatus> {
    let mut chunks = crate::kernel_vec::KernelVec::new();
    let res = bar1_dynamic_map(gpu_id, &[(vram_phys, len)], read_only, false, &mut chunks);
    let out = match res {
        Ok(cookie) => {
            if chunks.len() == 1 {
                Ok((chunks.as_slice()[0].base, cookie))
            } else {
                bar1_dynamic_unmap(gpu_id, cookie);
                Err(nv_rs_core::rmapi::status::INVALID_STATE)
            }
        }
        Err(err) => Err(err),
    };
    chunks.clear_and_free();
    out
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) fn bar1_dynamic_unmap(gpu_id: u32, cookie: u64) {
    if cookie == 0 {
        return;
    }
    // SAFETY: Caller holds `nv_rs_rmapi_node_lock`, serializing `LIVE_ENGINES`.
    unsafe {
        (*ptr::addr_of_mut!(LIVE_ENGINES)).bar1_unmap_dynamic(gpu_id, cookie);
    }
    crate::ga10x::bar1_unmap_dynamic(gpu_id, cookie);
}

/// Splits VRAM `(phys, len)` segments across the hybrid `[0, static_end)` static 1:1 BAR1
/// prefix and dynamic BAR1 window, collecting ordered [`HybridBar1Piece`] descriptors and the
/// dynamic `(phys, len)` pairs. Returns `Ok(has_static)`.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) fn split_hybrid_bar1_pairs(
    pairs: &[(u64, u64)],
    static_end: u64,
    pieces: &mut crate::kernel_vec::KernelVec<nv_rs_core::gpu::ga10x_gsp::HybridBar1Piece>,
    dyn_pairs: &mut crate::kernel_vec::KernelVec<(u64, u64)>,
) -> Result<bool, nv_rs_abi::NvStatus> {
    use nv_rs_core::gpu::ga10x_gsp::{split_hybrid_bar1_segment, HybridBar1Piece};
    use nv_rs_core::rmapi::status;

    pieces.clear();
    dyn_pairs.clear();
    let mut has_static = false;
    for &(phys, len) in pairs {
        if phys.checked_add(len).is_none() {
            return Err(status::INVALID_ADDRESS);
        }
        let (parts, count) = split_hybrid_bar1_segment(phys, len, static_end);
        for part in parts.into_iter().take(count).flatten() {
            match part {
                HybridBar1Piece::Static { .. } => has_static = true,
                HybridBar1Piece::Dynamic { phys, len } => {
                    if dyn_pairs.push((phys, len)).is_none() {
                        return Err(status::NO_MEMORY);
                    }
                }
            }
            if pieces.push(part).is_none() {
                return Err(status::NO_MEMORY);
            }
        }
    }
    Ok(has_static)
}

#[cfg(not(nv_rs_edu_guest))]
trait HybridBar1Ops {
    fn map_dyn(
        &mut self,
        pairs: &[(u64, u64)],
        out_chunks: &mut crate::kernel_vec::KernelVec<nv_rs_core::rmapi::memory::Extent>,
    ) -> Result<u64, nv_rs_abi::NvStatus>;
    fn unmap_dyn(&mut self, cookie: u64);
}

#[cfg(not(nv_rs_edu_guest))]
struct GpuHybridBar1Ops(u32);

#[cfg(not(nv_rs_edu_guest))]
impl HybridBar1Ops for GpuHybridBar1Ops {
    fn map_dyn(
        &mut self,
        pairs: &[(u64, u64)],
        out_chunks: &mut crate::kernel_vec::KernelVec<nv_rs_core::rmapi::memory::Extent>,
    ) -> Result<u64, nv_rs_abi::NvStatus> {
        bar1_dynamic_map_raw(self.0, pairs, false, true, out_chunks)
    }
    fn unmap_dyn(&mut self, cookie: u64) {
        bar1_dynamic_unmap(self.0, cookie);
    }
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn map_hybrid_bar1_pieces_with(
    pieces: &[nv_rs_core::gpu::ga10x_gsp::HybridBar1Piece],
    dyn_pairs: &[(u64, u64)],
    coalesce: bool,
    ops: &mut impl HybridBar1Ops,
    out_extents: &mut crate::kernel_vec::KernelVec<nv_rs_core::rmapi::memory::Extent>,
) -> Result<u64, nv_rs_abi::NvStatus> {
    use nv_rs_core::rmapi::memory::Extent;
    use nv_rs_core::rmapi::status;

    out_extents.clear();
    let mut dyn_chunks = crate::kernel_vec::AutoKernelVec::new();
    let cookie = ops.map_dyn(dyn_pairs, &mut dyn_chunks.0)?;
    let mut dyn_tuples = crate::kernel_vec::AutoKernelVec::new();
    for ext in dyn_chunks.0.as_slice() {
        if dyn_tuples.0.push((ext.base, ext.last)).is_none() {
            ops.unmap_dyn(cookie);
            return Err(status::NO_MEMORY);
        }
    }
    let merged = nv_rs_core::gpu::ga10x_gsp::merge_hybrid_bar1_extents(
        pieces,
        dyn_tuples.0.as_slice(),
        |base, last| {
            if coalesce {
                let len = out_extents.len();
                if len != 0 {
                    let prev = &mut out_extents.as_mut_slice()[len - 1];
                    if prev.last.checked_add(1) == Some(base) {
                        prev.last = last;
                        return true;
                    }
                }
            }
            out_extents.push(Extent { base, last }).is_some()
        },
    );
    if !merged {
        out_extents.clear();
        ops.unmap_dyn(cookie);
        return Err(status::NO_MEMORY);
    }
    Ok(cookie)
}

/// Maps the dynamic portion of a hybrid BAR1 segment list and merges static + dynamic BAR1
/// extents in original byte order. On failure unmaps any dynamic BAR1 cookie before returning.
/// For RM/CPU mappings, see [`rm_bar1_map_status`].
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn map_hybrid_bar1_pieces(
    ops: &mut impl HybridBar1Ops,
    pieces: &[nv_rs_core::gpu::ga10x_gsp::HybridBar1Piece],
    dyn_pairs: &[(u64, u64)],
    coalesce: bool,
    out_extents: &mut crate::kernel_vec::KernelVec<nv_rs_core::rmapi::memory::Extent>,
) -> Result<u64, nv_rs_abi::NvStatus> {
    map_hybrid_bar1_pieces_with(pieces, dyn_pairs, coalesce, ops, out_extents)
        .map_err(rm_bar1_map_status)
}

/// Classifies `gpu_id`'s runtime BAR1 identity state for [`modeset_bar1_window`], keeping
/// a failed or unestablished Volta/GSP identity map distinct from a legacy pre-Volta aperture.
#[cfg(not(nv_rs_edu_guest))]
fn runtime_bar1_window(gpu_id: u32, boot0: u32) -> nv_rs_core::mmu::bar1_setup::RuntimeBar1Window {
    use nv_rs_core::mmu::bar1_setup::RuntimeBar1Window;
    if let Some(e) = unsafe { (*ptr::addr_of!(LIVE_ENGINES)).by_gpu(gpu_id) } {
        return match e.arch_mode {
            crate::rmapi_engine::EngineArchMode::VoltaGv100
            | crate::rmapi_engine::EngineArchMode::GspRm(_) => {
                let bytes = if e.bar1_identity_base == 0 {
                    0
                } else if e.bar1_ext_bytes != 0 {
                    e.bar1_ext_bytes
                } else {
                    e.bar1_identity_bytes
                };
                if e.bar1_identity_base != 0 && bytes != 0 {
                    RuntimeBar1Window::Mapped {
                        base: e.bar1_identity_base,
                        bytes,
                    }
                } else {
                    RuntimeBar1Window::Unmapped
                }
            }
            crate::rmapi_engine::EngineArchMode::Maxwell(_)
            | crate::rmapi_engine::EngineArchMode::Pascal(_) => RuntimeBar1Window::LegacyAperture,
        };
    }
    let (gsp_base, gsp_bytes) = crate::gsp_bringup::bar1_identity_window_locked(gpu_id);
    if gsp_base != 0 && gsp_bytes != 0 {
        return RuntimeBar1Window::Mapped {
            base: gsp_base,
            bytes: gsp_bytes,
        };
    }
    // Volta (0x140) and Turing+ (>= 0x160) require a runtime-established BAR1 identity
    // window (`bar1_bringup` or `ga10x`); do not fall back to the raw PCI BAR1 aperture
    // before a window is verified.
    let arch = (boot0 >> 20) & 0x1ff;
    if arch == 0x140 || arch >= 0x160 {
        RuntimeBar1Window::Unmapped
    } else {
        RuntimeBar1Window::LegacyAperture
    }
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn pascal_userd_bar1_active(gpu_id: u32) -> bool {
    unsafe {
        (&*ptr::addr_of!(LIVE_ENGINES))
            .by_gpu(gpu_id)
            .is_some_and(|engine| engine.has_pascal_userd_bar1())
    }
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn pascal_userd_offset(
    gpu_id: u32,
    address: u64,
    length: u64,
    block: u32,
) -> Option<u64> {
    unsafe {
        (&*ptr::addr_of!(LIVE_ENGINES))
            .by_gpu(gpu_id)?
            .pascal_userd_offset(address, length, block)
    }
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn bar1_identity_base(gpu_id: u32) -> u64 {
    if let Some(e) = unsafe { (*ptr::addr_of!(LIVE_ENGINES)).by_gpu(gpu_id) } {
        return e.bar1_identity_base;
    }
    crate::gsp_bringup::bar1_identity_window_locked(gpu_id).0
}

/// Returns the PCIe bus physical base of `gpu_id`'s BAR1 identity window
/// (`bar1_phys + bar1_identity_base`) for direct hardware PCIe BAR1 P2P mappings.
#[cfg(not(nv_rs_edu_guest))]
#[allow(dead_code)]
pub(crate) unsafe fn bar1_p2p_bus_base(gpu_id: u32) -> Option<u64> {
    unsafe {
        let ptr = RMAPI_NODE_PTR;
        if ptr.is_null() {
            return None;
        }
        let id_base = bar1_identity_base(gpu_id);
        if id_base == 0 {
            return None;
        }
        (&*ptr).gpus.bar1_phys(gpu_id)?.checked_add(id_base)
    }
}

/// Returns `true` when raw physical BAR0/BAR1 PCIe P2P is allowed between `gpu_a` and `gpu_b`
/// (`force_p2p` enabled and neither GPU sits behind a translating IOMMU).
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn pcie_p2p_allowed(gpu_a: u32, gpu_b: u32) -> bool {
    unsafe {
        if gpu_a == 0 || gpu_b == 0 || gpu_a == gpu_b {
            return false;
        }
        let ptr = RMAPI_NODE_PTR;
        if ptr.is_null() {
            return false;
        }
        (&*ptr).gpus.pcie_p2p_allowed_pair(gpu_a, gpu_b)
    }
}

#[cfg(nv_rs_edu_guest)]
#[allow(dead_code)]
pub(crate) unsafe fn pcie_p2p_allowed(_gpu_a: u32, _gpu_b: u32) -> bool {
    false
}

/// Returns `true` when P2P transport is permitted between `gpu_a` and `gpu_b` — either via
/// reciprocal active NVLink 2.0 links or via allowed raw-BAR PCIe P2P.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn p2p_transport_allowed(gpu_a: u32, gpu_b: u32) -> bool {
    unsafe {
        (nvlink_link_count(gpu_a, gpu_b) > 0 && nvlink_link_count(gpu_b, gpu_a) > 0)
            || pcie_p2p_allowed(gpu_a, gpu_b)
    }
}

#[cfg(nv_rs_edu_guest)]
#[allow(dead_code)]
pub(crate) unsafe fn p2p_transport_allowed(_gpu_a: u32, _gpu_b: u32) -> bool {
    false
}

/// Ensures the GV100 hardware PCIe P2P Mailbox is programmed between `local_gpu` and
/// `remote_gpu`, returning `local_gpu`'s 3-bit `peer_id` (0..7) for
/// `NV_MMU_VER2_PTE_APERTURE_PEER_MEMORY` PTEs.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn ensure_p2p_peer_id(local_gpu: u32, remote_gpu: u32) -> Option<u8> {
    unsafe {
        if local_gpu == 0 || remote_gpu == 0 || local_gpu == remote_gpu {
            return None;
        }
        if !p2p_transport_allowed(local_gpu, remote_gpu) {
            return None;
        }
        let engines = &mut *ptr::addr_of_mut!(LIVE_ENGINES);
        if let Some(peer_id) = engines.peer_id_for(local_gpu, remote_gpu) {
            return Some(peer_id);
        }
        let ptr = RMAPI_NODE_PTR;
        if ptr.is_null() {
            return None;
        }
        let gpus = &(&*ptr).gpus;
        let bar0_a = gpus.bar0_phys(local_gpu)?;
        let bar1_a = gpus.bar1_phys(local_gpu)?;
        let bar0_b = gpus.bar0_phys(remote_gpu)?;
        let bar1_b = gpus.bar1_phys(remote_gpu)?;
        engines
            .setup_p2p_mailbox(local_gpu, bar0_a, bar1_a, remote_gpu, bar0_b, bar1_b)
            .map(|(peer_a, _)| peer_a)
    }
}

/// Returns `(peer_a_to_b, peer_b_to_a)` if the hardware PCIe P2P Mailbox is already
/// programmed between `gpu_a` and `gpu_b` (without allocating a new link).
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn p2p_peer_ids(gpu_a: u32, gpu_b: u32) -> Option<(u8, u8)> {
    unsafe {
        if gpu_a == 0 || gpu_b == 0 || gpu_a == gpu_b {
            return None;
        }
        let engines = &*ptr::addr_of!(LIVE_ENGINES);
        let pa = engines.peer_id_for(gpu_a, gpu_b)?;
        let pb = engines.peer_id_for(gpu_b, gpu_a)?;
        Some((pa, pb))
    }
}

#[cfg(nv_rs_edu_guest)]
pub(crate) unsafe fn p2p_peer_ids(_gpu_a: u32, _gpu_b: u32) -> Option<(u8, u8)> {
    None
}

/// Returns the number of ACTIVE NVLink 2.0 links from `gpu_a` to `gpu_b` (0 if PCIe-only).
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn nvlink_link_count(gpu_a: u32, gpu_b: u32) -> u32 {
    unsafe {
        if gpu_a == 0 || gpu_b == 0 || gpu_a == gpu_b {
            return 0;
        }
        (*ptr::addr_of!(LIVE_ENGINES))
            .nvlink_mask_between(gpu_a, gpu_b)
            .count_ones()
    }
}

#[cfg(nv_rs_edu_guest)]
pub(crate) unsafe fn nvlink_link_count(_gpu_a: u32, _gpu_b: u32) -> u32 {
    0
}

/// Programs (or increments refcount on) the bidirectional GV100 hardware PCIe P2P Mailbox
/// between `gpu_a` and `gpu_b`, returning `(peer_a_to_b, peer_b_to_a)`.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn setup_p2p_mailbox_pair(gpu_a: u32, gpu_b: u32) -> Option<(u8, u8)> {
    unsafe {
        if gpu_a == 0 || gpu_b == 0 || gpu_a == gpu_b {
            return None;
        }
        let _node_guard = RmapiNodeLockGuard::acquire();
        if !p2p_transport_allowed(gpu_a, gpu_b) {
            return None;
        }
        let ptr = RMAPI_NODE_PTR;
        if ptr.is_null() {
            return None;
        }
        let gpus = &(&*ptr).gpus;
        let bar0_a = gpus.bar0_phys(gpu_a)?;
        let bar1_a = gpus.bar1_phys(gpu_a)?;
        let bar0_b = gpus.bar0_phys(gpu_b)?;
        let bar1_b = gpus.bar1_phys(gpu_b)?;
        (&mut *ptr::addr_of_mut!(LIVE_ENGINES))
            .setup_p2p_mailbox(gpu_a, bar0_a, bar1_a, gpu_b, bar0_b, bar1_b)
    }
}

#[cfg(nv_rs_edu_guest)]
pub(crate) unsafe fn setup_p2p_mailbox_pair(_gpu_a: u32, _gpu_b: u32) -> Option<(u8, u8)> {
    None
}

/// Decrements refcount and tears down the GV100 hardware PCIe P2P Mailbox between
/// `gpu_a` and `gpu_b` when the last P2P object referencing the pair is destroyed.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn teardown_p2p_mailbox_pair(gpu_a: u32, gpu_b: u32) {
    unsafe {
        if gpu_a == 0 || gpu_b == 0 || gpu_a == gpu_b {
            return;
        }
        let _node_guard = RmapiNodeLockGuard::acquire();
        (&mut *ptr::addr_of_mut!(LIVE_ENGINES)).teardown_p2p_mailbox(gpu_a, gpu_b);
    }
}

#[cfg(nv_rs_edu_guest)]
pub(crate) unsafe fn teardown_p2p_mailbox_pair(_gpu_a: u32, _gpu_b: u32) {}

/// Cross-node lookup of a GPU by its 16-byte UUID, returning `(minor, gpu_id)`.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn lookup_gpu_by_uuid(uuid: &[u8; 16]) -> Option<(u8, u32)> {
    unsafe {
        let ptr = RMAPI_NODE_PTR;
        if ptr.is_null() {
            return None;
        }
        (&*ptr)
            .gpus
            .find_by_uuid(uuid)
            .map(|(minor, gpu_id)| (minor as u8, gpu_id))
    }
}

/// Cross-node lookup of `gpu_id` by device-node `minor` number.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn gpu_id_of_minor(minor: u8) -> Option<u32> {
    unsafe {
        let ptr = RMAPI_NODE_PTR;
        if ptr.is_null() {
            return None;
        }
        (&*ptr).gpus.gpu_id_of_minor(u32::from(minor))
    }
}

/// Returns the `NV2080_CTRL_MC_ARCH_INFO_ARCHITECTURE_*` code for `minor` (0 if unknown).
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn gpu_arch_of_minor(minor: u8) -> u32 {
    unsafe {
        let ptr = RMAPI_NODE_PTR;
        if ptr.is_null() {
            return 0;
        }
        let Some(gpu_id) = (&*ptr).gpus.gpu_id_of_minor(u32::from(minor)) else {
            return 0;
        };
        (&*ptr).gpus.facts(gpu_id).map_or(0, |f| f.arch()[0])
    }
}

/// Returns the `PMC_BOOT_0` implementation nibble for `minor` (0 if unknown).
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn gpu_impl_of_minor(minor: u8) -> u32 {
    unsafe {
        let ptr = RMAPI_NODE_PTR;
        if ptr.is_null() {
            return 0;
        }
        let Some(gpu_id) = (&*ptr).gpus.gpu_id_of_minor(u32::from(minor)) else {
            return 0;
        };
        (&*ptr).gpus.facts(gpu_id).map_or(0, |f| f.arch()[1])
    }
}

/// Returns the allocation page size (in bytes) of a `0x40` video memory object.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn lookup_video_page_size(client: u32, handle: u32) -> Option<u64> {
    unsafe {
        let ptr = RMAPI_NODE_PTR;
        if ptr.is_null() {
            return None;
        }
        let obj = (&*ptr).classes.memory.find(client, handle)?;
        match obj.backing {
            nv_rs_core::rmapi::memory::Backing::Video { page, .. } => Some(page),
            _ => None,
        }
    }
}

/// Whether the process calling into `/dev/nvidia-rs-uvm` may use the RM object
/// `(client, handle)` it names in a `uvm_rm_user_object_t` (`rmCtrlFd`, `hClient`, `hObject`).
/// The original dups that object through RM, so the RM dup share policy applies
/// (`Server::may_share`): the `/dev/nvidiactl` file behind `control_fd` owns the client, the
/// client was created by the calling process, the caller is admin, or the object was shared
/// with it. The caller holds the RM API node's lock (the UVM ioctl path takes it).
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn uvm_may_use_rm_object(
    control_fd: i32,
    client: u32,
    handle: u32,
) -> nv_rs_abi::NvStatus {
    // SAFETY: Caller holds the RMAPI node lock, so `RMAPI_NODE_PTR` (null-checked below) is valid.
    unsafe {
        let ptr = RMAPI_NODE_PTR;
        if ptr.is_null() {
            return nv_rs_core::rmapi::status::INVALID_STATE;
        }
        // 0: not a control-node descriptor of this process. Kernel-internal clients are
        // created with owner 0, so that must not compare equal to anything.
        let owner = match nv_rs_rmapi_os_ctl_fd_owner(control_fd) {
            0 => u64::MAX,
            owner => owner,
        };
        let caller = Caller {
            owner,
            pid: nv_rs_os_tgid(),
            admin: nv_rs_os_capable_admin(),
            gpu_access: 0,
            pinned: false,
        };
        match (&*ptr).server.may_share(&caller, client, handle) {
            Ok(()) => nv_rs_core::rmapi::status::OK,
            Err(st) => st,
        }
    }
}

/// [`nv_rs_core::rmapi::gpu::GpuClasses::uvm_space_on_gpu`]: the `0x90f1` space `(client, handle)`
/// is on GPU `gpu_id`, else `OTHER_DEVICE_FOUND`. The caller holds the RM API node's lock.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn uvm_space_on_gpu(
    client: u32,
    handle: u32,
    gpu_id: u32,
) -> nv_rs_abi::NvStatus {
    unsafe {
        let ptr = RMAPI_NODE_PTR;
        if ptr.is_null() {
            return nv_rs_core::rmapi::status::INVALID_STATE;
        }
        (&*ptr).classes.uvm_space_on_gpu(client, handle, gpu_id)
    }
}

/// [`Table::pin_object`]: a kernel reference to the memory object `(client, handle)` for a UVM
/// external mapping or a bridge `DupMemory`; `(0, pin)` takes one more. The caller holds the
/// RM API node's lock.
///
/// [`Table::pin_object`]: nv_rs_core::rmapi::memory::Table::pin_object
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn uvm_pin_memory(client: u32, handle: u32) -> Result<u32, nv_rs_abi::NvStatus> {
    unsafe {
        let ptr = RMAPI_NODE_PTR;
        if ptr.is_null() {
            return Err(nv_rs_core::rmapi::status::INVALID_STATE);
        }
        (&mut *ptr).classes.memory.pin_object(client, handle)
    }
}

/// Check the user object against its UVM pin while the caller holds the node mutex.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn uvm_check_pin_backing(
    client: u32,
    handle: u32,
    pin: u32,
) -> Result<(), nv_rs_abi::NvStatus> {
    let node =
        unsafe { RMAPI_NODE_PTR.as_ref() }.ok_or(nv_rs_core::rmapi::status::INVALID_STATE)?;
    node.classes.memory.check_pin_backing(client, handle, pin)
}

/// [`Table::unpin_object`]: drops a reference [`uvm_pin_memory`] gave and frees the memory when
/// nothing holds it any more. The caller holds the RM API node's lock.
///
/// [`Table::unpin_object`]: nv_rs_core::rmapi::memory::Table::unpin_object
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn uvm_unpin_memory(pin: u32) {
    unsafe {
        let ptr = RMAPI_NODE_PTR;
        if !ptr.is_null() {
            // SAFETY: the caller holds the RM API node lock. A `LIVE_ENGINES` borrow is
            // only taken under that same non-reentrant lock, so no borrow of it is
            // outstanding on this thread here; UVM entry points hold the lock
            // themselves and are never called from inside an RM operation.
            with_live_engines_locked(|engines| {
                (&mut *ptr)
                    .classes
                    .memory
                    .unpin_object(pin, &mut KernelOs, engines)
            });
        }
    }
}

/// The UVM GPU VA space token (`client << 32 | space`) of the channel whose instance block
/// is at `inst_ptr` on GPU `gpu_id` (a replayable fault packet), if a channel on its own space
/// has it. The caller holds the RM API node's lock (the fault worker does).
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn fault_space(gpu_id: u32, inst_ptr: u64) -> Option<u64> {
    unsafe {
        let ptr = RMAPI_NODE_PTR;
        if ptr.is_null() {
            return None;
        }
        let (client, space) = (&*ptr)
            .classes
            .channels
            .space_by_instance(gpu_id, inst_ptr)?;
        (space != 0).then_some((u64::from(client) << 32) | u64::from(space))
    }
}

/// `Node::uvm_bridge_owner` for the calling process. The UVM bridge has no control file.
/// UVM setup checks ownership with a node trylock under rm_api. The RM ioctl pins user pages
/// before acquiring the node mutex.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) unsafe fn uvm_bridge_owner(
    client: u32,
    handle: u32,
    gpu_id: u32,
) -> Result<nv_rs_core::uvm::interface_dispatch::BridgeOwner, nv_rs_abi::NvStatus> {
    // SAFETY: Caller holds the RMAPI node lock, so `RMAPI_NODE_PTR` (null-checked below) is valid.
    unsafe {
        let ptr = RMAPI_NODE_PTR;
        if ptr.is_null() {
            return Err(nv_rs_core::rmapi::status::INVALID_STATE);
        }
        let caller = Caller {
            owner: u64::MAX,
            pid: nv_rs_os_tgid(),
            admin: nv_rs_os_capable_admin(),
            gpu_access: 0,
            pinned: false,
        };
        (&*ptr).uvm_bridge_owner(&caller, client, handle, gpu_id)
    }
}

/// `Node::uvm_bridge_recheck` at a later use of a stored bridge handle. It uses the dup-time owner,
/// not the current process: stock UVM can stop channels and unset page directories from the fd release of
/// another process or a worker (`uvm.c` `uvm_release`, `uvm_release_deferred`). Same lock as `uvm_bridge_owner`.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) unsafe fn uvm_bridge_recheck(
    owner: nv_rs_core::uvm::interface_dispatch::BridgeOwner,
    client: u32,
    handle: u32,
    gpu_id: u32,
) -> nv_rs_abi::NvStatus {
    unsafe {
        let ptr = RMAPI_NODE_PTR;
        if ptr.is_null() {
            return nv_rs_core::rmapi::status::INVALID_STATE;
        }
        (&*ptr).uvm_bridge_recheck(owner, client, handle, gpu_id)
    }
}

/// Unset page directory and stop channel recheck identity under the node mutex alone and
/// keep it through the RM operation.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) unsafe fn uvm_bridge_same_object(
    owner: nv_rs_core::uvm::interface_dispatch::BridgeOwner,
    client: u32,
    handle: u32,
    gpu_id: u32,
) -> nv_rs_abi::NvStatus {
    unsafe {
        let ptr = RMAPI_NODE_PTR;
        if ptr.is_null() {
            return nv_rs_core::rmapi::status::INVALID_STATE;
        }
        (&*ptr).uvm_bridge_same_object(owner, client, handle, gpu_id)
    }
}

/// edu_guest: the bridge reads no RM tables (`lookup_memory`, `lookup_channel` are not built there), and the
/// RM-side sinks are stubs, so no stored handle reaches an RM object.
#[cfg(nv_rs_edu_guest)]
pub(crate) unsafe fn uvm_bridge_recheck(
    _owner: nv_rs_core::uvm::interface_dispatch::BridgeOwner,
    _client: u32,
    _handle: u32,
    _gpu_id: u32,
) -> nv_rs_abi::NvStatus {
    nv_rs_core::rmapi::status::OK
}

/// edu_guest: as `uvm_bridge_recheck` there.
#[cfg(nv_rs_edu_guest)]
pub(crate) unsafe fn uvm_bridge_same_object(
    _owner: nv_rs_core::uvm::interface_dispatch::BridgeOwner,
    _client: u32,
    _handle: u32,
    _gpu_id: u32,
) -> nv_rs_abi::NvStatus {
    nv_rs_core::rmapi::status::OK
}

/// Resolved backing metadata for an external RM memory object (`0x3e`, `0x40`, `0x71`).
pub(crate) struct ExternalMemory {
    pub is_video: bool,
    pub gpu: u32,
    pub address: u64,
    pub size: u64,
    /// As the allocation recorded it; [`Self::pte_kind_on`] is the kind for a mapping.
    pte_kind: u8,
    pub device_read_only: bool,
    pub gpu_cacheable: bool,
}

impl ExternalMemory {
    /// R580 nvGpuOpsBuildExternalAllocPtes chooses the layout before the aperture.
    /// Explicit block-linear format uses the mapping GPU's generic block-linear kind.
    pub fn external_pte_kind(&self, gpu: u32, format_type: u32) -> u64 {
        if format_type != 1 {
            return u64::from(self.pte_kind_on(gpu));
        }
        let block = nv_rs_core::uvm::mmu_v2::PTE_KIND_GENERIC_16BX2;
        #[cfg(not(nv_rs_edu_guest))]
        return u64::from(crate::gsp_route::uvm_memory_kind(gpu, gpu, block as u8));
        #[cfg(nv_rs_edu_guest)]
        block
    }

    /// The PTE kind of the memory when `gpu` maps it (`memdescGetPteKindForGpu`). The bridge returns it as it is;
    /// integrated UVM's leaf writers then turn Volta's 0xfe into 6 from Turing on ([`crate::gsp_route::ga10x_kind`]).
    pub fn pte_kind_on(&self, gpu: u32) -> u8 {
        #[cfg(not(nv_rs_edu_guest))]
        return crate::gsp_route::uvm_memory_kind(self.gpu, gpu, self.pte_kind);
        #[cfg(nv_rs_edu_guest)]
        {
            let _ = gpu;
            self.pte_kind
        }
    }
}

/// Cross-node lookup of a `0x3e` sysmem, `0x40` video, or `0x71` OS-descriptor memory object
/// for `/dev/nvidia-rs-uvm` and the UVM bridge.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn lookup_memory(client: u32, handle: u32) -> Option<ExternalMemory> {
    use nv_rs_core::rmapi::memory::Backing;
    unsafe {
        let obj = RMAPI_NODE_PTR
            .as_ref()?
            .classes
            .memory
            .find(client, handle)?;
        let (is_video, address, pte_kind, read_only, gpu_cacheable) = match obj.backing {
            Backing::System {
                pages,
                gpu_cacheable,
                pte_kind,
                ..
            } => (false, pages, pte_kind, false, gpu_cacheable),
            Backing::UserPages {
                pages,
                writable,
                gpu_cacheable,
                pte_kind,
                ..
            } => (false, pages, pte_kind, !writable, gpu_cacheable),
            Backing::Video {
                offset, pte_kind, ..
            } => (true, offset, pte_kind, false, true),
            _ => return None,
        };
        Some(ExternalMemory {
            is_video,
            gpu: obj.gpu,
            address,
            size: obj.size,
            pte_kind,
            device_read_only: obj.device_read_only || read_only,
            gpu_cacheable,
        })
    }
}

/// Returns `Entry::instance` for `(client, handle)` from `RMAPI_NODE_PTR` (e.g. display
/// channel instance for `nvidia_rs_modeset.ko` `modeset_gsp_bind_ctxdma`).
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn lookup_class_instance(client: u32, handle: u32) -> u32 {
    unsafe {
        let Some(node) = live_rmapi_node_ref() else {
            return 0;
        };
        node.classes.find(client, handle).map_or(0, |e| e.instance)
    }
}

/// Registers a `nvidia_rs_modeset.ko` VRAM scanout buffer in `RMAPI_NODE_PTR` so
/// `0x3d05`/`0x3d06` (`EXPORT_OBJECT_TO_FD`/`IMPORT_OBJECT_FROM_FD`) can share it with
/// Wayland/GBM clients. Caller holds `nv_rs_rmapi_lock`.
#[cfg(not(nv_rs_edu_guest))]
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn register_modeset_video_mem(
    client: u32,
    device: u32,
    handle: u32,
    gpu_id: u32,
    offset: u64,
    bytes: u64,
    pte_kind: u8,
) -> u32 {
    unsafe {
        let Some(node) = live_rmapi_node_mut() else {
            return 0x56;
        };
        node.register_external_video_memory(client, device, handle, gpu_id, offset, bytes, pte_kind)
            .0
    }
}

/// Registers an externally backed `0x71` (`NV01_MEMORY_SYSTEM_OS_DESCRIPTOR`) `UserPages`
/// object (e.g. an imported PRIME DMA-BUF scatterlist) in `RMAPI_NODE_PTR` so `0x3d05` /
/// `0x3d06` (`EXPORT_OBJECT_TO_FD` / `IMPORT_OBJECT_FROM_FD`) share its backing and pin its
/// lifetime until the export FD and all imported RM handles are released.
///
/// Caller holds `nv_rs_rmapi_lock`.
#[cfg(not(nv_rs_edu_guest))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rmapi_reg_ext_user_pages(
    client: u32,
    device: u32,
    handle: u32,
    gpu_id: u32,
    token: u64,
    bytes: u64,
) -> u32 {
    unsafe {
        let Some(node) = live_rmapi_node_mut() else {
            return 0x56;
        };
        node.register_external_user_pages(client, device, handle, gpu_id, token, bytes)
            .0
    }
}

/// Returns `true` when `(client, handle)` is a physically contiguous `0x40` video allocation.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn is_video_memory_contiguous(client: u32, handle: u32) -> bool {
    unsafe {
        let ptr = RMAPI_NODE_PTR;
        if ptr.is_null() {
            return false;
        }
        matches!(
            (&*ptr)
                .classes
                .memory
                .find(client, handle)
                .map(|o| o.backing),
            Some(nv_rs_core::rmapi::memory::Backing::Video { scatter_id: 0, .. })
        )
    }
}

/// Visits every physical sub-range of a `0x40` video memory object overlapping
/// `[start_off, start_off + length)` in a single O(S) pass over the scatter chain,
/// passing `(delta_from_start, phys_addr, chunk_len)` to `visit`.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn visit_video_range(
    client: u32,
    handle: u32,
    start_off: u64,
    length: u64,
    visit: impl FnMut(u64, u64, u64) -> Result<(), nv_rs_abi::NvStatus>,
) -> Result<(), nv_rs_abi::NvStatus> {
    unsafe {
        let ptr = RMAPI_NODE_PTR;
        if ptr.is_null() {
            return Err(nv_rs_core::rmapi::status::INVALID_STATE);
        }
        let table = &(&*ptr).classes.memory;
        let Some(obj) = table.find(client, handle) else {
            return Err(nv_rs_core::rmapi::status::INVALID_ARGUMENT);
        };
        table.visit_video_range(&obj, start_off, length, visit)
    }
}

/// Initializes a forward-only cursor over a `0x40` video memory object's physical backing for
/// monotonic sub-range visits via [`visit_video_range_cursor`].
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn video_range_cursor(
    client: u32,
    handle: u32,
) -> Result<nv_rs_core::rmapi::memory::VideoRangeCursor, nv_rs_abi::NvStatus> {
    unsafe {
        let ptr = RMAPI_NODE_PTR;
        if ptr.is_null() {
            return Err(nv_rs_core::rmapi::status::INVALID_STATE);
        }
        let table = &(&*ptr).classes.memory;
        let Some(obj) = table.find(client, handle) else {
            return Err(nv_rs_core::rmapi::status::INVALID_ARGUMENT);
        };
        table.video_range_cursor(&obj)
    }
}

/// Advances a [`VideoRangeCursor`] across `[start_off, start_off + length)` in logical order,
/// visiting each overlapping physical sub-range without restarting at the scatter-chain head.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn visit_video_range_cursor(
    cursor: &mut nv_rs_core::rmapi::memory::VideoRangeCursor,
    start_off: u64,
    length: u64,
    visit: impl FnMut(u64, u64, u64) -> Result<(), nv_rs_abi::NvStatus>,
) -> Result<(), nv_rs_abi::NvStatus> {
    unsafe {
        let ptr = RMAPI_NODE_PTR;
        if ptr.is_null() {
            return Err(nv_rs_core::rmapi::status::INVALID_STATE);
        }
        (&*ptr)
            .classes
            .memory
            .visit_video_range_cursor(cursor, start_off, length, visit)
    }
}

/// Records a newly allocated `0xa06c` TSG in `gpu_nice` using the caller's active `Node` borrow
/// and returns its initial policy.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) fn on_tsg_alloc(
    node: &mut Node,
    gpu_id: u32,
    client: u32,
    handle: u32,
    engine_type: u32,
) -> Option<nv_rs_core::gpu_nice::TsgSchedulePolicy> {
    on_tsg_alloc_with_legacy_subdev(node, gpu_id, client, handle, engine_type, None)
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn on_tsg_alloc_with_legacy_subdev(
    node: &mut Node,
    gpu_id: u32,
    client: u32,
    handle: u32,
    engine_type: u32,
    legacy_subdevices: Option<&[(u32, u32)]>,
) -> Option<nv_rs_core::gpu_nice::TsgSchedulePolicy> {
    let (pid, start_time, nice, uid, has_desktop_cap, mut comm) = unsafe {
        (
            nv_rs_current_tgid(),
            nv_rs_current_start_time(),
            nv_rs_current_nice(),
            nv_rs_current_uid(),
            nv_rs_current_has_desktop_cap(),
            [0u8; 16],
        )
    };
    unsafe { nv_rs_current_comm(comm.as_mut_ptr(), comm.len()) };
    let subdev = node
        .classes
        .first_subdevice_for_gpu(client, Some(gpu_id))
        .or_else(|| crate::gsp_route::subdevice_of_for_gpu(client, gpu_id))
        .or_else(|| match legacy_subdevices {
            Some(subs) => subs
                .iter()
                .find(|&&(c, h)| c == client && h != 0)
                .map(|&(_, h)| h),
            None => crate::gsp_bringup::subdevice_of_for_gpu(client, gpu_id),
        })
        .unwrap_or(0);
    node.gpu_nice.register_tsg(
        pid,
        start_time,
        uid,
        &comm,
        has_desktop_cap,
        nice,
        gpu_id,
        client,
        handle,
        subdev,
        engine_type,
    )
}

/// Records a newly allocated `0xa06c` TSG in `gpu_nice` and returns its initial policy.
///
/// When called from a context already borrowing an active legacy `GspRpcSession`, pass
/// `Some(&session.subdevices)` in `legacy_subdevices` so subdevice resolution never re-borrows
/// `GSP_SESSIONS`.
///
/// # Safety
/// Caller holds `nv_rs_rmapi_lock` and no `&mut Node` borrow is currently active.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) unsafe fn on_gsp_tsg_alloc(
    gpu_id: u32,
    client: u32,
    handle: u32,
    engine_type: u32,
    legacy_subdevices: Option<&[(u32, u32)]>,
) -> Option<nv_rs_core::gpu_nice::TsgSchedulePolicy> {
    unsafe {
        let ptr = RMAPI_NODE_PTR;
        if ptr.is_null() {
            return None;
        }
        on_tsg_alloc_with_legacy_subdev(
            &mut *ptr,
            gpu_id,
            client,
            handle,
            engine_type,
            legacy_subdevices,
        )
    }
}

/// Records an allocation-time scheduling sync outcome on `(client, tsg_handle)`.
///
/// # Safety
/// Caller holds `nv_rs_rmapi_lock` and no `&mut Node` borrow is currently active.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn on_gsp_initial_tsg_sync(
    client: u32,
    tsg_handle: u32,
    policy: nv_rs_core::gpu_nice::TsgSchedulePolicy,
    outcome: nv_rs_core::gpu_nice::SchedSyncOutcome,
) {
    // SAFETY: Caller holds `nv_rs_rmapi_lock` with no active `&mut Node` borrow.
    unsafe {
        let ptr = RMAPI_NODE_PTR;
        if !ptr.is_null() {
            (&mut *ptr)
                .gpu_nice
                .record_initial_tsg_sync(client, tsg_handle, policy, outcome);
        }
    }
}

/// Attaches a channel handle to its parent TSG using an active `&mut GpuNiceTable` borrow.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) fn on_channel_alloc(
    gpu_nice: &mut nv_rs_core::gpu_nice::GpuNiceTable,
    client: u32,
    tsg_handle: u32,
    channel_handle: u32,
    is_compute_heavy: bool,
) -> Option<(u32, u32, nv_rs_core::gpu_nice::TsgSchedulePolicy)> {
    gpu_nice.attach_channel(client, tsg_handle, channel_handle, is_compute_heavy)
}

/// Attaches a channel handle to its parent TSG in `gpu_nice`.
///
/// # Safety
/// Caller holds `nv_rs_rmapi_lock` and no `&mut Node` borrow is currently active.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) unsafe fn on_gsp_channel_alloc(
    client: u32,
    tsg_handle: u32,
    channel_handle: u32,
    is_compute_heavy: bool,
) -> Option<(u32, u32, nv_rs_core::gpu_nice::TsgSchedulePolicy)> {
    unsafe {
        let ptr = RMAPI_NODE_PTR;
        if ptr.is_null() {
            return None;
        }
        on_channel_alloc(
            &mut (&mut *ptr).gpu_nice,
            client,
            tsg_handle,
            channel_handle,
            is_compute_heavy,
        )
    }
}

/// Marks a channel (resolved via its handle) as owning a GR object (and compute-heavy when
/// `is_compute_heavy` is `true`) on GR/compute object allocation.
///
/// When called from a context already borrowing an active legacy `GspRpcSession`, pass
/// `Some(&session.subdevices)` in `legacy_subdevices` so subdevice validation/resolution never
/// re-borrows `GSP_SESSIONS`.
///
/// # Safety
/// Caller holds `nv_rs_rmapi_lock` and no `&mut Node` borrow is currently active.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) unsafe fn on_gsp_gr_object_alloc(
    client: u32,
    channel_handle: u32,
    is_compute_heavy: bool,
    legacy_subdevices: Option<&[(u32, u32)]>,
) -> Option<(u32, u32, nv_rs_core::gpu_nice::TsgSchedulePolicy)> {
    unsafe {
        let ptr = RMAPI_NODE_PTR;
        if ptr.is_null() {
            return None;
        }
        let (mut subdev, chan, pol) = (&mut *ptr).gpu_nice.attach_channel_by_handle(
            client,
            channel_handle,
            is_compute_heavy,
        )?;
        if let Some((gpu_id, tsg_handle)) = (&*ptr).gpu_nice.tsg_for_channel(client, channel_handle)
        {
            let subdev_live = subdev != 0
                && ((&*ptr).classes.find(client, subdev).is_some_and(|e| {
                    e.kind == nv_rs_core::rmapi::gpu::Kind::Subdevice && e.gpu_id == gpu_id
                }) || crate::gsp_route::is_live_subdevice(client, gpu_id, subdev)
                    || match legacy_subdevices {
                        Some(subs) => subs.iter().any(|&(c, h)| c == client && h == subdev),
                        None => crate::gsp_bringup::is_live_subdevice(client, gpu_id, subdev),
                    });
            if !subdev_live {
                let resolved = (&*ptr)
                    .classes
                    .first_subdevice_for_gpu(client, Some(gpu_id))
                    .or_else(|| crate::gsp_route::subdevice_of_for_gpu(client, gpu_id))
                    .or_else(|| match legacy_subdevices {
                        Some(subs) => subs
                            .iter()
                            .find(|&&(c, h)| c == client && h != 0)
                            .map(|&(_, h)| h),
                        None => crate::gsp_bringup::subdevice_of_for_gpu(client, gpu_id),
                    })
                    .filter(|&s| s != 0)
                    .unwrap_or(0);
                (&mut *ptr)
                    .gpu_nice
                    .set_tsg_subdevice(client, tsg_handle, resolved);
                subdev = resolved;
            }
        }
        Some((subdev, chan, pol))
    }
}

/// Queries tracked preemption state for `(client, channel_handle)`.
///
/// # Safety
/// Caller holds `nv_rs_rmapi_lock` and no `&mut Node` borrow is currently active.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn on_gsp_channel_preempt_state(
    client: u32,
    channel_handle: u32,
) -> Option<nv_rs_core::gpu_nice::ChannelPreemptState> {
    unsafe {
        let ptr = RMAPI_NODE_PTR;
        if ptr.is_null() {
            return None;
        }
        (&*ptr)
            .gpu_nice
            .channel_preempt_state(client, channel_handle)
    }
}

/// Records the outcome of allocation-time `0x2080_1210` on `(client, channel_handle)`.
///
/// # Safety
/// Caller holds `nv_rs_rmapi_lock` and no `&mut Node` borrow is currently active.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn on_gsp_channel_preempt_result(
    gpu: u32,
    client: u32,
    channel_handle: u32,
    gfx_result: Option<
        nv_rs_core::gpu_nice::ChannelModeWriteResult<nv_rs_core::gpu_nice::GfxPreemptMode>,
    >,
    compute_result: Option<
        nv_rs_core::gpu_nice::ChannelModeWriteResult<nv_rs_core::gpu_nice::ComputePreemptMode>,
    >,
) {
    unsafe {
        let ptr = RMAPI_NODE_PTR;
        if !ptr.is_null() {
            (&mut *ptr).gpu_nice.record_channel_preempt_result(
                gpu,
                client,
                channel_handle,
                gfx_result,
                compute_result,
            );
        }
    }
}

/// Records observed preemption modes from a successful userspace `0x2080_1210` ioctl.
///
/// # Safety
/// Caller holds `nv_rs_rmapi_lock` and no `&mut Node` borrow is currently active.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn on_gsp_observe_channel_preempt_ioctl(
    gpu: u32,
    client: u32,
    channel_handle: u32,
    gfx: Option<nv_rs_core::gpu_nice::GfxPreemptMode>,
    compute: Option<nv_rs_core::gpu_nice::ComputePreemptMode>,
) {
    unsafe {
        let ptr = RMAPI_NODE_PTR;
        if !ptr.is_null() {
            (&mut *ptr).gpu_nice.observe_channel_preempt_ioctl(
                gpu,
                client,
                channel_handle,
                gfx,
                compute,
            );
        }
    }
}

/// Returns `true` if the current unprivileged caller is an admin-trusted desktop compositor
/// eligible for `HIGH` interleave under `gpu_desktop_boost`.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) fn on_can_unpriv_high_interleave(gpu_nice: &nv_rs_core::gpu_nice::GpuNiceTable) -> bool {
    let pid = unsafe { nv_rs_current_tgid() };
    let start_time = unsafe { nv_rs_current_start_time() };
    gpu_nice.can_unpriv_high_interleave(pid, start_time)
}

/// Returns `true` if the current unprivileged caller is an admin-trusted desktop compositor
/// eligible for `HIGH` interleave under `gpu_desktop_boost`.
///
/// # Safety
/// Caller holds `nv_rs_rmapi_lock` and no `&mut Node` borrow is currently active.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) unsafe fn on_gsp_can_unpriv_high_interleave() -> bool {
    unsafe {
        let ptr = RMAPI_NODE_PTR;
        if ptr.is_null() {
            return false;
        }
        on_can_unpriv_high_interleave(&(&*ptr).gpu_nice)
    }
}

/// Evaluates a userspace `SET_INTERLEAVE_LEVEL` (`0xa06c0107`/`0xa06f0109`) request.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) fn on_interleave_request(
    gpu_nice: &mut nv_rs_core::gpu_nice::GpuNiceTable,
    client: u32,
    handle: u32,
    requested_level: u32,
    privileged: bool,
) -> Option<u32> {
    let lvl = nv_rs_core::gpu_nice::InterleaveLevel::from_u32(requested_level)?;
    let pid = unsafe { nv_rs_current_tgid() };
    let start_time = unsafe { nv_rs_current_start_time() };
    let uid = unsafe { nv_rs_current_uid() };
    let nice = unsafe { nv_rs_current_nice() };
    let has_desktop_cap = unsafe { nv_rs_current_has_desktop_cap() };
    let mut comm = [0u8; 16];
    unsafe { nv_rs_current_comm(comm.as_mut_ptr(), comm.len()) };
    let _ = gpu_nice.update_linux_nice_with_sample(
        pid,
        start_time,
        Some(uid),
        nice,
        Some(&comm),
        Some(has_desktop_cap),
    );
    let effective =
        gpu_nice.evaluate_interleave_request(pid, start_time, client, handle, lvl, privileged);
    Some(effective as u32)
}

/// Reconciles tracked TSG policy after a successful direct `SET_INTERLEAVE_LEVEL` GSP RPC.
///
/// # Safety
/// Caller holds `nv_rs_rmapi_lock` and no `&mut Node` borrow is currently active.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) unsafe fn on_gsp_direct_interleave_write(client: u32, handle: u32, written_level: u32) {
    let Some(lvl) = nv_rs_core::gpu_nice::InterleaveLevel::from_u32(written_level) else {
        return;
    };
    unsafe {
        let ptr = RMAPI_NODE_PTR;
        if !ptr.is_null() {
            (&mut *ptr)
                .gpu_nice
                .reconcile_direct_interleave_write(client, handle, lvl);
        }
    }
}

/// Invalidates tracked TSG policy after an ambiguous/timed-out direct `SET_INTERLEAVE_LEVEL` RPC.
///
/// # Safety
/// Caller holds `nv_rs_rmapi_lock` and no `&mut Node` borrow is currently active.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) unsafe fn on_gsp_direct_interleave_unknown(
    client: u32,
    handle: u32,
    attempted_level: u32,
) {
    let attempted = nv_rs_core::gpu_nice::InterleaveLevel::from_u32(attempted_level);
    unsafe {
        let ptr = RMAPI_NODE_PTR;
        if !ptr.is_null() {
            (&mut *ptr)
                .gpu_nice
                .invalidate_tsg_by_obj(client, handle, attempted);
        }
    }
}

/// Reconciles tracked TSG policy after a successful direct `SET_TIMESLICE` GSP RPC.
///
/// # Safety
/// Caller holds `nv_rs_rmapi_lock` and no `&mut Node` borrow is currently active.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) unsafe fn on_gsp_direct_timeslice_write(client: u32, handle: u32, written_us: u64) {
    unsafe {
        let ptr = RMAPI_NODE_PTR;
        if !ptr.is_null() {
            (&mut *ptr)
                .gpu_nice
                .reconcile_direct_timeslice_write(client, handle, written_us);
        }
    }
}

/// Invalidates tracked TSG policy after an ambiguous/timed-out direct `SET_TIMESLICE` RPC.
///
/// # Safety
/// Caller holds `nv_rs_rmapi_lock` and no `&mut Node` borrow is currently active.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) unsafe fn on_gsp_direct_timeslice_unknown(client: u32, handle: u32, attempted_us: u64) {
    unsafe {
        let ptr = RMAPI_NODE_PTR;
        if !ptr.is_null() {
            (&mut *ptr).gpu_nice.invalidate_tsg_timeslice_by_obj(
                client,
                handle,
                Some(attempted_us),
            );
        }
    }
}

/// Evaluates a userspace `SET_INTERLEAVE_LEVEL` (`0xa06c0107`/`0xa06f0109`) request on GSP-RM.
///
/// # Safety
/// Caller holds `nv_rs_rmapi_lock` and no `&mut Node` borrow is currently active.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) unsafe fn on_gsp_interleave_request(
    client: u32,
    handle: u32,
    requested_level: u32,
    privileged: bool,
) -> Option<u32> {
    unsafe {
        let ptr = RMAPI_NODE_PTR;
        if ptr.is_null() {
            return None;
        }
        on_interleave_request(
            &mut (&mut *ptr).gpu_nice,
            client,
            handle,
            requested_level,
            privileged,
        )
    }
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) unsafe fn on_gsp_legacy_object_alloc(
    gpu_id: u32,
    client: u32,
    parent: u32,
    object: u32,
    class: u32,
    h_client_share: u32,
) -> Result<bool, nv_rs_abi::NvStatus> {
    use nv_rs_core::rmapi::status;
    if client == 0 || object == 0 || object == client {
        return Err(status::INVALID_OBJECT_HANDLE);
    }
    unsafe {
        let node = RMAPI_NODE_PTR.as_mut().ok_or(status::INVALID_STATE)?;
        let classes = &mut node.classes;
        let kind = match class {
            0x0080 => nv_rs_core::rmapi::gpu::Kind::Device,
            0x2080 => nv_rs_core::rmapi::gpu::Kind::Subdevice,
            _ => nv_rs_core::rmapi::gpu::Kind::BinaryApi,
        };
        if let Some(entry) = classes.find(client, object) {
            if class == 0x0080 && (entry.kind != kind || entry.gpu_id != gpu_id) {
                return Err(status::INVALID_OBJECT_HANDLE);
            }
            return Ok(false);
        }
        let instance = if class == 0x0080 || class == 0x2080 {
            0
        } else {
            class
        };
        let (default_space_id, default_pdb) = if class == 0x0080 {
            if h_client_share != 0 && h_client_share != client {
                classes
                    .shared_device_default_space(h_client_share, gpu_id)
                    .unwrap_or_else(|| (classes.alloc_space_id(), None))
            } else {
                (classes.alloc_space_id(), None)
            }
        } else {
            (0, None)
        };
        classes.insert_entry(nv_rs_core::rmapi::gpu::Entry {
            client,
            handle: object,
            parent,
            kind,
            gpu_id,
            instance,
            cache_instance: None,
            watchdog: nv_rs_core::rmapi::providers::kernel_rc::Requests::default(),
            resource_locks: [0; 3],
            va_mode: 0,
            va_plain: false,
            default_va_geometry: false,
            dma_offset: 0,
            dma_limit: 0,
            default_pdb,
            default_space_id,
            ctxdma_flags: 0,
            ctxdma_offset: 0,
            ctxdma_limit: 0,
            ctxdma_memory_id: 0,
            is_notifier: false,
        })?;
        Ok(true)
    }
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn rollback_gsp_device_mirror(client: u32, object: u32) {
    unsafe {
        if let Some(node) = RMAPI_NODE_PTR.as_mut() {
            node.classes.remove_entry(client, object);
        }
    }
}

/// The caller holds the RM API node's lock, and `gpu_id`'s GA10x session has ended with GSP-RM confirmed stopped (every
/// path through `ga10x::end`: suspend, a runtime park, removal).
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn on_ga10x_dma_quiesced(gpu_id: u32) {
    unsafe {
        if let Some(node) = RMAPI_NODE_PTR.as_mut() {
            node.recover_mem_mapper_map_pins(
                &mut KernelOs,
                &mut *ptr::addr_of_mut!(LIVE_ENGINES),
                gpu_id,
                true,
            );
            // The client-heap chunks lent to its kernel-side area (#2489). After an unconfirmed stop they stay out of
            // the heap, since GSP-RM may still write a context buffer in them, until the GPU is removed.
            spill_return_all(node, gpu_id);
            // An eviction copy that did not end in time.
            node.classes.release_stopped_evictions(&mut KernelOs, &mut *ptr::addr_of_mut!(LIVE_ENGINES), gpu_id);
            node.classes.forget_stopped_spaces(gpu_id);
        }
    }
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn on_gsp_object_free(client: u32, object: u32) {
    unsafe {
        let ptr = RMAPI_NODE_PTR;
        if !ptr.is_null() {
            (&mut *ptr).free_native_subtree(
                &mut KernelOs,
                &mut *ptr::addr_of_mut!(LIVE_ENGINES),
                client,
                object,
            );
        }
    }
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn on_gsp_object_free_pending(client: u32, object: u32) {
    unsafe {
        let ptr = RMAPI_NODE_PTR;
        if !ptr.is_null() {
            (&mut *ptr)
                .gpu_nice
                .mark_object_free_pending(client, object);
        }
    }
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn on_gsp_client_free_pending(client: u32) {
    unsafe {
        let ptr = RMAPI_NODE_PTR;
        if !ptr.is_null() {
            (&mut *ptr).gpu_nice.mark_client_free_pending(client);
        }
    }
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn on_gsp_client_free(client: u32) {
    unsafe {
        let ptr = RMAPI_NODE_PTR;
        if !ptr.is_null() {
            let _ = (&mut *ptr).close_client_full(
                &mut KernelOs,
                &mut *ptr::addr_of_mut!(LIVE_ENGINES),
                client,
            );
            (&mut *ptr).classes.remove_client(&mut KernelOs, client);
            #[cfg(not(feature = "host"))]
            crate::uvm_interface_ffi::notify_backing_retirement();
        }
    }
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn on_gsp_gpu_teardown(gpu_id: u32, dma_quiesced: bool) {
    // SAFETY: the caller holds the node lock throughout GPU and retained client teardown.
    unsafe {
        if ga10x_scrub_armed(gpu_id) {
            ga10x_disarm_scrub(gpu_id);
        }
        let ptr = RMAPI_NODE_PTR;
        if !ptr.is_null() {
            (&mut *ptr).gpu_nice.clear_gpu_scheduling(gpu_id);
            let node = &mut *ptr;
            crate::gsp_route::end_rm_semsurf_callbacks(node, gpu_id, &mut KernelOs);
            let server = &node.server;
            node.classes.remove_gpu_except(gpu_id, |client| {
                client_device_pinned(gpu_id, client, server.client_owner(client))
            });
            if dma_quiesced {
                reconcile_gsp_clients(node, RETAINED_GSP_CLOSE_OWNER);
            }
        }
    }
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) unsafe fn drain_pending_gpu_nice_sync() {
    unsafe {
        let ptr = RMAPI_NODE_PTR;
        if !ptr.is_null() {
            drain_gpu_nice_sync(ptr);
        }
    }
}

#[cfg(not(nv_rs_edu_guest))]
fn sync_gpu_nice_interleave_fallbacks(node: &mut Node) {
    let channels = &node.classes.channels;
    node.gpu_nice
        .sync_interleave_fallbacks(|client, handle, gpu| {
            !crate::ga10x::is_ga10x(gpu)
                && !crate::gsp_bringup::has_session_for(gpu)
                && channels.group(client, handle).is_some_and(|g| {
                    g.in_use && channels.runlist_interleave_fallback(gpu, g.runlist)
                })
        });
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) fn drain_gpu_nice_sync_node(node: &mut Node) {
    use nv_rs_core::gpu_nice::{PreemptSyncOutcome, SchedSyncOutcome};
    let mut cursor = node.gpu_nice.drain_cursor();
    let mut remaining = nv_rs_core::gpu_nice::MAX_TRACKED_TSGS;
    let mut timed_out_gpus = [0u32; nv_rs_core::rmapi::client::MAX_GPUS];
    let mut timed_out_count = 0usize;
    let mut next_cursor: Option<usize> = None;
    while let Some((slot, mut action)) =
        node.gpu_nice
            .pop_next_sync_circular(&mut cursor, &mut remaining, |gid| {
                !timed_out_gpus[..timed_out_count].contains(&gid)
            })
    {
        let subdev_live = action.subdevice_handle != 0
            && (node
                .classes
                .find(action.client, action.subdevice_handle)
                .is_some_and(|e| {
                    e.kind == nv_rs_core::rmapi::gpu::Kind::Subdevice && e.gpu_id == action.gpu_id
                })
                || crate::gsp_route::is_live_subdevice(
                    action.client,
                    action.gpu_id,
                    action.subdevice_handle,
                )
                || crate::gsp_bringup::is_live_subdevice(
                    action.client,
                    action.gpu_id,
                    action.subdevice_handle,
                ));
        if !subdev_live {
            let resolved = node
                .classes
                .first_subdevice_for_gpu(action.client, Some(action.gpu_id))
                .or_else(|| crate::gsp_route::subdevice_of_for_gpu(action.client, action.gpu_id))
                .or_else(|| crate::gsp_bringup::subdevice_of_for_gpu(action.client, action.gpu_id))
                .filter(|&s| s != 0)
                .unwrap_or(0);
            action.subdevice_handle = resolved;
            node.gpu_nice
                .set_tsg_subdevice(action.client, action.handle, resolved);
        }
        let (sched_outcome, preempt_outcome, channels_ok, timed_out) =
            if crate::ga10x::is_ga10x(action.gpu_id) {
                crate::gsp_route::apply_gpu_nice_sync(&action)
            } else if crate::gsp_bringup::has_session_for(action.gpu_id) {
                crate::gsp_bringup::apply_gpu_nice_sync(&mut node.gpu_nice, &action)
            } else {
                let mut local_timed_out = false;
                let sched_outcome = if action.sched_now {
                    let classes = &mut node.classes;
                    let mut os = KernelOs;
                    let (st_sched, il_mode) = unsafe {
                        classes.channels.set_scheduling_report_with_memory(
                            &mut *ptr::addr_of_mut!(LIVE_ENGINES),
                            &mut classes.memory,
                            &mut os,
                            action.client,
                            action.handle,
                            action.policy.timeslice_us,
                            action.policy.interleave as u8,
                        )
                    };
                    if st_sched == nv_rs_core::rmapi::status::OK {
                        if il_mode
                            == nv_rs_core::rmapi::channel::RunlistInterleaveMode::UniformFallback
                        {
                            SchedSyncOutcome::AppliedUnweightedFallback
                        } else {
                            SchedSyncOutcome::Applied
                        }
                    } else if st_sched == nv_rs_abi::NvStatus(0x65) {
                        local_timed_out = true;
                        SchedSyncOutcome::PartialUnknown
                    } else {
                        SchedSyncOutcome::UnchangedFailed
                    }
                } else {
                    SchedSyncOutcome::Applied
                };
                let preempt_outcome = if action.preempt_now {
                    if !matches!(
                        sched_outcome,
                        SchedSyncOutcome::Applied | SchedSyncOutcome::AppliedUnweightedFallback
                    ) {
                        PreemptSyncOutcome::Rejected
                    } else {
                        let mut pr = [0u8; 8];
                        if action.preempt_wait {
                            pr[0] = 1; // bWait = NV_TRUE
                            pr[1] = 1; // bManualTimeout = NV_TRUE
                            let t = 5_000u32.to_le_bytes();
                            pr[4] = t[0];
                            pr[5] = t[1];
                            pr[6] = t[2];
                            pr[7] = t[3];
                        }
                        let st_pre = unsafe {
                            node.classes.channels.preempt(
                                &mut *ptr::addr_of_mut!(LIVE_ENGINES),
                                action.client,
                                action.handle,
                                &pr,
                            )
                        };
                        if st_pre == nv_rs_core::rmapi::status::OK {
                            PreemptSyncOutcome::Applied
                        } else if st_pre == nv_rs_abi::NvStatus(0x65) {
                            local_timed_out = true;
                            PreemptSyncOutcome::AmbiguousTimeout
                        } else {
                            PreemptSyncOutcome::Rejected
                        }
                    }
                } else {
                    PreemptSyncOutcome::Applied
                };
                (sched_outcome, preempt_outcome, true, local_timed_out)
            };
        node.gpu_nice
            .finish_tsg_sync_result(&action, sched_outcome, preempt_outcome, channels_ok);
        if timed_out {
            if next_cursor.is_none() {
                next_cursor = Some((slot + 1) % nv_rs_core::gpu_nice::MAX_TRACKED_TSGS);
            }
            if timed_out_count < timed_out_gpus.len()
                && !timed_out_gpus[..timed_out_count].contains(&action.gpu_id)
            {
                timed_out_gpus[timed_out_count] = action.gpu_id;
                timed_out_count += 1;
            }
        }
    }
    node.gpu_nice.set_drain_cursor(next_cursor.unwrap_or(0));
    sync_gpu_nice_interleave_fallbacks(node);
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
unsafe fn drain_gpu_nice_sync(node: *mut Node) {
    unsafe {
        if !valid(node) {
            return;
        }
        drain_gpu_nice_sync_node(&mut *node);
    }
}
/// Commits or revokes the UVM page directory on an externally owned `0x90f1` VA space.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn set_vaspace_page_directory(
    client: u32,
    handle: u32,
    root_phys: Option<u64>,
    require_gsp_unset: bool,
) -> nv_rs_abi::NvStatus {
    unsafe {
        set_vaspace_page_directory_staged(client, handle, root_phys, 512, true, require_gsp_unset)
    }
    .status()
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn vaspace_page_directory(
    client: u32,
    handle: u32,
) -> Option<nv_rs_core::rmapi::channel::PageDir> {
    unsafe { RMAPI_NODE_PTR.as_ref() }?
        .classes
        .page_directory(client, handle)
}

#[cfg(not(nv_rs_edu_guest))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PageDirectoryUpdate {
    Confirmed(NvStatus),
    Unconfirmed,
}

#[cfg(not(nv_rs_edu_guest))]
impl PageDirectoryUpdate {
    pub(crate) fn from_gsp(reply: Result<u32, (i32, bool)>) -> Self {
        match reply {
            Ok(status) => Self::Confirmed(NvStatus(status)),
            Err((_, false)) => Self::Confirmed(nv_rs_core::rmapi::status::INVALID_STATE),
            Err((_, true)) => Self::Unconfirmed,
        }
    }

    pub(crate) fn status(self) -> NvStatus {
        match self {
            Self::Confirmed(status) => status,
            Self::Unconfirmed => nv_rs_core::rmapi::status::INVALID_STATE,
        }
    }
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn set_vaspace_page_directory_full(
    client: u32,
    handle: u32,
    root_phys: Option<u64>,
    entries: u32,
    sysmem: bool,
) -> NvStatus {
    unsafe { set_vaspace_page_directory_staged(client, handle, root_phys, entries, sysmem, false) }
        .status()
}

/// Commits or revokes an externally owned `0x90f1` VA space page directory with explicit
/// entry count and aperture (`sysmem = true` for coherent system memory, `false` for vidmem).
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn set_vaspace_page_directory_staged(
    client: u32,
    handle: u32,
    root_phys: Option<u64>,
    entries: u32,
    sysmem: bool,
    require_gsp_unset: bool,
) -> PageDirectoryUpdate {
    unsafe {
        let ptr = RMAPI_NODE_PTR;
        if ptr.is_null() {
            return PageDirectoryUpdate::Confirmed(nv_rs_core::rmapi::status::INVALID_STATE);
        }
        let dir = root_phys.map(|address| nv_rs_core::rmapi::channel::PageDir {
            address,
            entries,
            sysmem,
        });
        if dir.is_none() {
            match crate::gsp_route::ga10x_page_directory(client, handle, None, sysmem) {
                Some(reply) => {
                    let update = PageDirectoryUpdate::from_gsp(reply);
                    if update.status() != NvStatus::OK {
                        return update;
                    }
                }
                None if require_gsp_unset => {
                    return PageDirectoryUpdate::Confirmed(nv_rs_core::rmapi::status::BUSY_RETRY);
                }
                None => {}
            }
        }
        let previous = (&*ptr).classes.page_directory(client, handle);
        let st = (&mut *ptr).classes.set_page_directory(client, handle, dir);
        if st == NvStatus::OK && dir.is_some() {
            if let Some(reply) =
                crate::gsp_route::ga10x_page_directory(client, handle, root_phys, sysmem)
            {
                let update = PageDirectoryUpdate::from_gsp(reply);
                if update.status() != NvStatus::OK {
                    let _ = (&mut *ptr)
                        .classes
                        .set_page_directory(client, handle, previous);
                }
                return update;
            }
        }
        PageDirectoryUpdate::Confirmed(st)
    }
}

#[cfg(nv_rs_edu_guest)]
pub(crate) unsafe fn set_vaspace_page_directory_full(
    _client: u32,
    _handle: u32,
    _root_phys: Option<u64>,
    _entries: u32,
    _sysmem: bool,
) -> nv_rs_abi::NvStatus {
    nv_rs_core::rmapi::status::OK
}

/// Cross-node lookup of a `0xc36f` channel object for `/dev/nvidia-rs-uvm`.
/// Returns `Ok((runlist_id, group_id, chid, inst_addr, gr_ctx_vram, gr_ctx_size))` or an
/// RM error status (e.g. `INVALID_CHANNEL`, `NV_ERR_TIMEOUT` on pending CE retirement).
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn lookup_channel(
    client: u32,
    handle: u32,
) -> Result<(u32, u32, u32, u64, u64, u64), nv_rs_abi::NvStatus> {
    unsafe {
        let ptr = RMAPI_NODE_PTR;
        if ptr.is_null() {
            return Err(nv_rs_core::rmapi::status::INVALID_STATE);
        }
        let node = &*ptr;
        let Some(info) = node.classes.channels.channel_info(client, handle) else {
            return Err(nv_rs_core::rmapi::status::INVALID_CHANNEL);
        };
        let (ctx_vram, ctx_size) = if info.runlist == 0 {
            match (&mut *ptr::addr_of_mut!(LIVE_ENGINES)).by_gpu_mut(info.gpu) {
                Some(eng) => {
                    eng.gr_context_buffer_for_group(info.group_id, &node.classes.channels)?
                }
                None => (0, 0),
            }
        } else {
            (0, 0)
        };
        Ok((
            info.runlist,
            info.group_id,
            info.id,
            info.instance.address,
            ctx_vram,
            ctx_size,
        ))
    }
}

/// The work-submit token RM publishes for a `0xc36f` channel, as the
/// `GET_WORK_SUBMIT_TOKEN` ctrl returns it: the HAL encoder
/// (`kfifoGenerateWorkSubmitTokenHal_*`) over the channel's runlist and
/// hardware chid, with bit 30 set on Blackwell2 boots. Legacy (non-GSP)
/// arch modes keep the plain chid token.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn channel_work_submit_token(client: u32, handle: u32) -> Option<u32> {
    unsafe {
        let ptr = RMAPI_NODE_PTR;
        if ptr.is_null() {
            return None;
        }
        let node = &*ptr;
        let info = node.classes.channels.channel_info(client, handle)?;
        let mode = (*ptr::addr_of!(LIVE_ENGINES))
            .by_gpu(info.gpu)
            .map(|e| e.arch_mode);
        match mode {
            Some(
                crate::rmapi_engine::EngineArchMode::Maxwell(_)
                | crate::rmapi_engine::EngineArchMode::Pascal(_)
                | crate::rmapi_engine::EngineArchMode::VoltaGv100,
            ) => Some(info.id & 0xfff),
            _ => {
                let gb20x = matches!(
                    mode,
                    Some(crate::rmapi_engine::EngineArchMode::GspRm(
                        nv_rs_core::gpu::chip_arch::ArchFamily::Blackwell2
                    ))
                );
                Some(
                    nv_rs_core::gpu::kchan::work_submit_token(info.runlist, info.id, 0, gb20x)
                        .0,
                )
            }
        }
    }
}

/// BAR0 offset of the usermode doorbell for the channel's GPU
/// (`kfifoGetUsermodeMapInfo`: `0xbb0000` base on GSP-RM GPUs, `0x810000`
/// on Volta), plus the `0x90` doorbell register. Other arch modes keep
/// the Volta offset the bridge published before.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn channel_doorbell_offset(client: u32, handle: u32) -> Option<u32> {
    unsafe {
        let ptr = RMAPI_NODE_PTR;
        if ptr.is_null() {
            return None;
        }
        let node = &*ptr;
        let info = node.classes.channels.channel_info(client, handle)?;
        let mode = (*ptr::addr_of!(LIVE_ENGINES))
            .by_gpu(info.gpu)
            .map(|e| e.arch_mode);
        Some(match mode {
            Some(crate::rmapi_engine::EngineArchMode::GspRm(_)) => 0xbb0090,
            _ => 0x810090,
        })
    }
}

/// Submission values for a GSP-hosted (`0xc96f`) channel, which has no
/// RMAPI channel-table record: its token, identity and whether it runs on
/// GR from the GSP object table, with the token encoded exactly as the
/// `GET_WORK_SUBMIT_TOKEN` ctrl computes it. Pinning `retained` defers
/// the channel's instance/ChID recycling until the matching unpin, so
/// the returned instance stays valid while retained. The caller holds
/// the RM API node's lock, as `ga10x::get` requires.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn gsp_channel_submission(
    gpu_id: u32,
    retained: u64,
    client: u32,
    handle: u32,
) -> Option<(u32, nv_rs_core::uvm::r620_faults::InstanceEntry, bool)> {
    let g = crate::ga10x::get(gpu_id)?;
    crate::ga10x_objects::pin_retained_channel(g, retained, gpu_id, client, handle)
}

/// Pins the channel's instance block while nvidia-uvm retains the channel, so RM
/// free does not hand it to another channel (decision in `channel::Table::uvm_pin`).
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn uvm_pin_channel(
    retained: u64,
    client: u32,
    handle: u32,
) -> nv_rs_abi::NvStatus {
    unsafe {
        let ptr = RMAPI_NODE_PTR;
        if ptr.is_null() {
            return nv_rs_core::rmapi::status::OK;
        }
        (&mut *ptr)
            .classes
            .channels
            .uvm_pin(retained, client, handle)
    }
}

/// Drops the pin of UVM retain `retained` and returns any deferred channel instance
/// block to the engine pool once its final retain ends.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn uvm_unpin_channel(retained: u64) {
    unsafe {
        let ptr = RMAPI_NODE_PTR;
        if !ptr.is_null() {
            let engines = &mut *ptr::addr_of_mut!(LIVE_ENGINES);
            (&mut *ptr)
                .classes
                .channels
                .uvm_unpin_with_engine(engines, retained);
        }
        // GSP-hosted retains pin through the GSP object table instead;
        // dropping that pin here completes any deferred channel release.
        #[cfg(not(nv_rs_edu_guest))]
        crate::ga10x_objects::unpin_gsp_retained(retained);
    }
}

/// Returns `(va, phys, size)` triples for the 3 global GR circular buffers
/// (`BUNDLE_CB`, `PAGEPOOL`, `ATTRIBUTE_CB`) referenced by the saved golden context.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn global_ctx_buffers_phys(gpu_id: u32) -> [(u64, u64, u64); 3] {
    unsafe {
        (&*ptr::addr_of!(LIVE_ENGINES))
            .by_gpu(gpu_id)
            .map_or([(0, 0, 0); 3], |eng| eng.global_ctx_buffers_phys())
    }
}

/// Resolves the GPU id of a channel object without mutating its context-bound state.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn channel_gpu_id(client: u32, handle: u32) -> Result<u32, nv_rs_abi::NvStatus> {
    unsafe {
        let ptr = RMAPI_NODE_PTR;
        if ptr.is_null() {
            return Err(nv_rs_core::rmapi::status::INVALID_STATE);
        }
        let Some(info) = (&*ptr).classes.channels.channel_info(client, handle) else {
            return Err(nv_rs_core::rmapi::status::INVALID_CHANNEL);
        };
        Ok(info.gpu)
    }
}

/// Marks a channel context-bound (`bIsContextBound`) and promotes its virtual context
/// buffers (`0x210`/`0x214` in the instance block) when the GPU's `LiveEngine` is active.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) unsafe fn bind_channel_context(
    client: u32,
    handle: u32,
    resources: &[(u32, u64)],
) -> nv_rs_abi::NvStatus {
    unsafe {
        let ptr = RMAPI_NODE_PTR;
        if ptr.is_null() {
            return nv_rs_core::rmapi::status::INVALID_STATE;
        }
        let node = &mut *ptr;
        let Some(info) = node.classes.channels.channel_info(client, handle) else {
            return nv_rs_core::rmapi::status::INVALID_CHANNEL;
        };
        node.classes
            .channels
            .set_context_bound(client, handle, true);
        if let Some(eng) = (&mut *ptr::addr_of_mut!(LIVE_ENGINES)).by_gpu_mut(info.gpu) {
            if eng.active && !resources.is_empty() {
                use nv_rs_core::rmapi::channel::{Engine, PromoteEntry};
                let mut entries = [PromoteEntry {
                    gpu_phys_addr: 0,
                    gpu_virt_addr: 0,
                    size: 0,
                    phys_attr: 0,
                    buffer_id: 0,
                    initialize: false,
                    nonmapped: false,
                }; 4];
                let count = resources.len().min(entries.len());
                for i in 0..count {
                    entries[i].buffer_id = resources[i].0 as u16;
                    entries[i].gpu_virt_addr = resources[i].1;
                    entries[i].initialize = true;
                }
                return eng.promote_ctx(
                    info.gpu,
                    info.group_id,
                    info.id,
                    info.instance,
                    &entries[..count],
                );
            }
        }
        nv_rs_core::rmapi::status::OK
    }
}

/// Whether the live engine's checked evict leaves a channel stop unconfirmed: a failed register
/// access does, a TSG preempt that timed out (0x65) does not (see [`stop_channel_context`]).
#[cfg(not(nv_rs_edu_guest))]
fn live_stop_unconfirmed(evict: NvStatus) -> bool {
    evict != nv_rs_core::rmapi::status::OK && evict != NvStatus(0x65)
}

/// Clears `bIsContextBound` and evicts the channel context on `UVM_UNREGISTER_CHANNEL`. `immediate` is UVM's
/// `bImmediate` for STOP_CHANNEL (`nvUvmInterfaceStopChannel`), sent only for a channel in GSP-RM. `Unconfirmed`
/// for a GSP-RM channel whose STOP_CHANNEL and EVICT_CTX both went unanswered (`ga10x_objects::stop_channel`), and for
/// a channel of the live engine whose disable or TSG preempt could not be done (a register access failed,
/// `LiveEngine::evict_ctx_checked`). A TSG preempt that timed out (a kernel that does not end) is a stop, as in
/// stock, whose UVM unmaps whatever RM answered: unmapping makes a channel that still runs fault, and RC stops it.
/// Keeping its mappings instead let such a kernel run on into the preempt-timeout recovery, which lost a GV100
/// (#2107: a killed kernel storing to memory).
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn stop_channel_context(
    client: u32,
    handle: u32,
    immediate: bool,
) -> nv_rs_core::uvm::channel_stop::ChannelStop {
    use nv_rs_core::uvm::channel_stop::ChannelStop;
    unsafe {
        // a GA10x channel lives in GSP-RM; it is stopped and its context evicted there
        if let Some(stop) = crate::gsp_route::ga10x_stop_channel(client, handle, immediate) {
            return stop;
        }
        let ptr = RMAPI_NODE_PTR;
        if ptr.is_null() {
            return ChannelStop::Stopped;
        }
        let node = &mut *ptr;
        let engines = &mut *ptr::addr_of_mut!(LIVE_ENGINES);
        let evict = stop_live_channel(&mut node.classes.channels, engines, client, handle);
        // Only a stop that could not be made is unconfirmed; a preempt timeout is a stop.
        if evict.is_some_and(live_stop_unconfirmed) {
            return ChannelStop::Unconfirmed;
        }
        ChannelStop::Stopped
    }
}

/// Stops channel `(client, handle)` on its live engine and evicts its context: the first failed
/// disable in its group, else the status of `LiveEngine::evict_ctx_checked`, or `None` when RM
/// knows no such channel or its GPU has no active engine.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn stop_live_channel(
    channels: &mut nv_rs_core::rmapi::channel::Table<kernel_alloc::KernelAlloc>,
    engines: &mut LiveEnginePool,
    client: u32,
    handle: u32,
) -> Option<NvStatus> {
    let info = channels.channel_info(client, handle)?;
    let _ = channels.mark_stopped(client, handle);
    let group = channels.channel(client, handle)?.group;
    let eng = engines.by_gpu_mut(info.gpu).filter(|eng| eng.active)?;
    // `mark_stopped` keeps the channel itself off. A sibling that could not be enabled again does
    // not change that this channel is stopped: the table owes that enable and tries it again.
    let (stopped, _) = channels.with_group_disabled(eng, client, group, |eng| {
        eng.evict_ctx_checked(info.gpu, info.group_id, info.id, info.instance)
    });
    Some(stopped)
}

#[cfg(not(nv_rs_edu_guest))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rmapi_defer_pci_dma_unmap(pci: *mut core::ffi::c_void) -> bool {
    // SAFETY: Caller passes a live PCI handle during removal; node lock serializes LIVE_ENGINES.
    let _guard = unsafe { RmapiNodeLockGuard::acquire() };
    let deferred_by_engine = if let Some(generation) = crate::gpu_registry::generation_for_pci(pci)
    {
        // SAFETY: `pci` is valid while `nv_rs_rmapi_defer_pci_dma_unmap` runs.
        let gpu_id = unsafe { nv_rs_pci_gpu_id(pci) };
        // SAFETY: `RmapiNodeLockGuard` serializes `LIVE_ENGINES` access.
        let engines = unsafe { &mut *ptr::addr_of_mut!(LIVE_ENGINES) };
        engines.defer_pci_removal(gpu_id, generation, pci)
    } else {
        false
    };
    if deferred_by_engine {
        if crate::irq::has_deferred_cold_irq_closes_for_pci(pci) {
            #[cfg(not(feature = "host"))]
            crate::uvm_interface_ffi::queue_backing_reclaim();
        }
        // SAFETY: `pci` stays retained until `retire_removed_pci_engine` drains and puts it.
        unsafe { nv_rs_pci_retain_removed_dma(pci) };
        return true;
    }
    if crate::irq::defer_removed_pci_for_cold_irq(pci, || {
        // SAFETY: `pci` stays retained until `retire_deferred_irq_removed_pcis` drains and puts it.
        unsafe { nv_rs_pci_retain_removed_dma(pci) };
    }) {
        #[cfg(not(feature = "host"))]
        crate::uvm_interface_ffi::queue_backing_reclaim();
        return true;
    }
    false
}

/// Retires any removed PCI handles whose DMA unmap was deferred solely due to a
/// pending deferred cold IRQ close (after `retry_all_deferred_cold_irq_closes`
/// has closed that PCI's IRQ owners). Returns `true` if any remain pending.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) fn retire_deferred_irq_removed_pcis() -> bool {
    crate::irq::retire_removed_pcis_for_closed_irqs(|pci| {
        // SAFETY: `pci` was retained by `nv_rs_pci_retain_removed_dma` before publication.
        if unsafe { nv_rs_pci_drain_removed_dma(pci) } != 0 {
            return false;
        }
        // SAFETY: `pci` is removed and drained; unmap remaining DMA and drop our ref.
        unsafe {
            nv_rs_rmapi_retire_pci_dma(pci);
            nv_rs_pci_put(pci);
        }
        true
    })
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) fn retire_removed_pci_engine(gpu_id: u32) -> bool {
    let engines = unsafe { &mut *ptr::addr_of_mut!(LIVE_ENGINES) };
    engines.retire_removed_pci(gpu_id, |pci| {
        if crate::irq::has_deferred_cold_irq_closes_for_pci(pci) {
            return false;
        }
        if unsafe { nv_rs_pci_drain_removed_dma(pci) } != 0 {
            return false;
        }
        unsafe { nv_rs_rmapi_retire_pci_dma(pci) };
        if let Some(node) = unsafe { RMAPI_NODE_PTR.as_mut() } {
            node.recover_mem_mapper_map_pins(
                &mut KernelOs,
                &mut nv_rs_core::rmapi::channel::NoEngine,
                gpu_id,
                true,
            );
            // An eviction copy that did not end in time.
            node.classes.release_stopped_evictions(&mut KernelOs, &mut nv_rs_core::rmapi::channel::NoEngine, gpu_id);
        }
        #[cfg(not(feature = "host"))]
        crate::uvm_interface_ffi::queue_backing_reclaim();
        unsafe { nv_rs_pci_put(pci) };
        true
    })
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn pci_dma_retained_on_exit(gpu_id: u32) -> bool {
    unsafe { (&*ptr::addr_of!(LIVE_ENGINES)).has_removed_pci(gpu_id) }
}

/// Activates the live GV100 engine and exposes the usable VRAM heap (`usable - 512 MiB`) when
/// `runtime_engines=1` reaches Level 9 + BAR1 ready.
/// Shared scratch buffer for BAR0 PROM InfoROM scans during GPU activation (protected by
/// the RM API lock, keeping the scan buffers and `LiveInfoRom` completely off the kernel stack).
#[cfg(not(nv_rs_edu_guest))]
static mut INFOROM_SCAN_SCRATCH: nv_rs_core::gpu::inforom_spi::InfoRomScanScratch =
    nv_rs_core::gpu::inforom_spi::InfoRomScanScratch::new();

/// Pascal or GV100 InfoROM per GPU (`gp100_inforom`), referenced from `GpuFacts`. A slot belongs
/// to the `(gpu_id, PCI function)` pair in the parallel owner tables (`gpu_id == 0` means free).
/// The function distinguishes admitted functions whose PCI-derived GPU ids alias. Kept out
/// of `GpuFacts` itself, which only holds a reference, so the 300-byte object is not copied
/// with the facts. A failed first mount keeps no slot. A published Pascal mount stays cached across
/// runtime activations; a GV100 one is read again by each. GPU removal releases the slot after it
/// has stopped the runtime worker.
#[cfg(not(nv_rs_edu_guest))]
const GP100_INFOROM_SLOTS: usize = nv_rs_core::rmapi::client::MAX_GPUS;
#[cfg(not(nv_rs_edu_guest))]
static mut GP100_INFOROM: [nv_rs_core::gpu::gp100_inforom::Gp100InfoRom; GP100_INFOROM_SLOTS] =
    [nv_rs_core::gpu::gp100_inforom::Gp100InfoRom::EMPTY; GP100_INFOROM_SLOTS];
#[cfg(not(nv_rs_edu_guest))]
static mut GP100_INFOROM_OWNER: [u32; GP100_INFOROM_SLOTS] = [0; GP100_INFOROM_SLOTS];
/// Tesla P40 and P4 VBIOS clock tables (`GpuFacts::vbios_tesla_clocks`), indexed like `GP100_INFOROM`.
#[cfg(not(nv_rs_edu_guest))]
static mut TESLA_CLOCKS: [nv_rs_core::rmapi::nvml_ctrl::VbiosTeslaClocks; GP100_INFOROM_SLOTS] =
    [nv_rs_core::rmapi::nvml_ctrl::VbiosTeslaClocks::EMPTY; GP100_INFOROM_SLOTS];

/// Per-GPU decoded VBIOS Thermal Device Table slots, guarded by `nv_rs_rmapi_node_lock`
/// across activation publication (`publish_vbios_thermal_device`), RM control reads, and GPU
/// removal (`reset_vbios_thermal_device_slot_locked`).
#[cfg(not(nv_rs_edu_guest))]
static mut VBIOS_THERMAL_DEVICE: [nv_rs_core::rmapi::nvml_ctrl::VbiosThermalDevice;
    GP100_INFOROM_SLOTS] =
    [nv_rs_core::rmapi::nvml_ctrl::VbiosThermalDevice::EMPTY; GP100_INFOROM_SLOTS];
#[cfg(not(nv_rs_edu_guest))]
static mut VBIOS_THERMAL_DEVICE_OWNER: [u32; GP100_INFOROM_SLOTS] = [0; GP100_INFOROM_SLOTS];

/// Decodes a GPU's VBIOS Thermal Device Table into heap scratch before publication.
#[cfg(not(nv_rs_edu_guest))]
fn decode_vbios_thermal_device(
    mut try_rd: impl FnMut(u64) -> Option<u32>,
) -> Option<crate::nvdec_bringup::Storage> {
    use nv_rs_core::rmapi::nvml_ctrl::{
        read_prom_vbios_thermal_device_into, reset_vbios_thermal_device, VbiosThermalDevice,
    };
    let scratch = crate::nvdec_bringup::Storage::zeroed(core::mem::size_of::<VbiosThermalDevice>())
        .filter(|storage| storage.aligned_for::<VbiosThermalDevice>())?;
    // SAFETY: `scratch` is exclusively owned, sized, and aligned for `VbiosThermalDevice`.
    let tmp = unsafe { scratch.pointer.cast::<VbiosThermalDevice>().as_mut() };
    reset_vbios_thermal_device(tmp);
    let mut read_failed = false;
    let decoded = read_prom_vbios_thermal_device_into(
        |off| match try_rd(off) {
            Some(v) => v,
            None => {
                read_failed = true;
                0
            }
        },
        tmp,
    );
    (!read_failed && decoded).then_some(scratch)
}

/// Releases a GPU's VBIOS thermal device slot while `nv_rs_rmapi_node_lock` is held and after
/// any referencing `GpuFacts::vbios_thermal_device` has been cleared or retired.
#[cfg(not(nv_rs_edu_guest))]
fn reset_vbios_thermal_device_slot_locked(gpu_id: u32) {
    if gpu_id == 0 {
        return;
    }
    // SAFETY: caller holds `nv_rs_rmapi_node_lock`; slot contents are cleared before releasing
    // ownership so no concurrent activator can claim a partially reset slot.
    unsafe {
        let owners = &mut *ptr::addr_of_mut!(VBIOS_THERMAL_DEVICE_OWNER);
        let slots = &mut *ptr::addr_of_mut!(VBIOS_THERMAL_DEVICE);
        for (owner, slot) in owners.iter_mut().zip(slots.iter_mut()) {
            if *owner == gpu_id {
                nv_rs_core::rmapi::nvml_ctrl::reset_vbios_thermal_device(slot);
                *owner = 0;
            }
        }
    }
}

/// Publishes (or clears) `GpuFacts::vbios_thermal_device` and the shared slot table atomically
/// under `nv_rs_rmapi_node_lock` (`nv_rs_rm_api_lock` -> `nv_rs_rmapi_node_lock`).
#[cfg(not(nv_rs_edu_guest))]
unsafe fn publish_vbios_thermal_device(
    node: *mut Node,
    gpu_id: u32,
    decoded: Option<&nv_rs_core::rmapi::nvml_ctrl::VbiosThermalDevice>,
) {
    let _node_guard = unsafe { RmapiNodeLockGuard::acquire() };
    if gpu_id == 0 || node.is_null() {
        return;
    }
    let Some(facts) = (unsafe { (*node).gpus.facts_mut(gpu_id) }) else {
        // GPU was removed concurrently: never claim a slot for a departed GPU.
        return;
    };
    match decoded {
        Some(src) => {
            let owners = unsafe { &mut *ptr::addr_of_mut!(VBIOS_THERMAL_DEVICE_OWNER) };
            let Some(idx) = owners
                .iter()
                .position(|&o| o == gpu_id)
                .or_else(|| owners.iter().position(|&o| o == 0))
            else {
                facts.vbios_thermal_device = None;
                return;
            };
            let slot = unsafe { &mut (*ptr::addr_of_mut!(VBIOS_THERMAL_DEVICE))[idx] };
            nv_rs_core::rmapi::nvml_ctrl::copy_vbios_thermal_device(slot, src);
            owners[idx] = gpu_id;
            facts.vbios_thermal_device = Some(slot);
        }
        None => {
            facts.vbios_thermal_device = None;
            reset_vbios_thermal_device_slot_locked(gpu_id);
        }
    }
}

/// Per-GPU decoded VBIOS Thermal Channel Table slots, mutex-synchronized internally and updated
/// under `nv_rs_rmapi_node_lock`.
#[cfg(not(nv_rs_edu_guest))]
static VBIOS_THERMAL_CHANNEL: SyncVbiosPool<
    nv_rs_core::rmapi::nvml_ctrl::VbiosThermalChannel,
    GP100_INFOROM_SLOTS,
> = SyncVbiosPool::from_slots([const {
    core::cell::UnsafeCell::new(nv_rs_core::rmapi::nvml_ctrl::VbiosThermalChannel::EMPTY)
}; GP100_INFOROM_SLOTS]);

#[cfg(not(nv_rs_edu_guest))]
fn with_live_vbios_thermal_channel(
    gpu_id: u32,
    generation: u64,
    cb: &mut dyn FnMut(Option<&nv_rs_core::rmapi::nvml_ctrl::VbiosThermalChannel>),
) {
    VBIOS_THERMAL_CHANNEL.with_gpu(gpu_id, generation, cb);
}

/// Returns `true` when `(dev_storage, ch_storage)` hold a coherent decoded
/// `VbiosThermalDevice` + `VbiosThermalChannel` pair: both tables have non-zero masks,
/// `ch.channel_mask` has no out-of-range bits, and every active channel in `ch.channel_mask`
/// references an active thermal device in `dev_storage`.
///
/// # Safety
/// `dev_storage` must point to an initialized `VbiosThermalDevice` allocation and `ch_storage`
/// must point to an initialized `VbiosThermalChannel` allocation (as returned by
/// `decode_vbios_thermal_device` / `decode_vbios_thermal_channel`).
#[cfg(not(nv_rs_edu_guest))]
unsafe fn storage_has_coherent_thermal_pair(
    dev_storage: &crate::nvdec_bringup::Storage,
    ch_storage: &crate::nvdec_bringup::Storage,
) -> bool {
    use nv_rs_core::rmapi::nvml_ctrl::{
        MAX_VBIOS_THERMAL_CHANNELS, MAX_VBIOS_THERMAL_DEVICES, VbiosThermalChannel,
        VbiosThermalDevice,
    };
    if !dev_storage.aligned_for::<VbiosThermalDevice>()
        || !ch_storage.aligned_for::<VbiosThermalChannel>()
    {
        return false;
    }
    // SAFETY: Caller guarantees `dev_storage` and `ch_storage` point to initialized
    // `VbiosThermalDevice` / `VbiosThermalChannel` allocations; alignment is verified above.
    let (dev, ch) = unsafe {
        (
            dev_storage.pointer.cast::<VbiosThermalDevice>().as_ref(),
            ch_storage.pointer.cast::<VbiosThermalChannel>().as_ref(),
        )
    };
    if dev.device_mask == 0 || ch.channel_mask == 0 {
        return false;
    }
    let valid_channel_bits = if MAX_VBIOS_THERMAL_CHANNELS >= 32 {
        u32::MAX
    } else {
        (1u32 << MAX_VBIOS_THERMAL_CHANNELS) - 1
    };
    if (ch.channel_mask & !valid_channel_bits) != 0 {
        return false;
    }
    let mut c = 0usize;
    while c < MAX_VBIOS_THERMAL_CHANNELS {
        if (ch.channel_mask & (1u32 << c)) != 0 {
            let dev_idx = ch.entries[c].therm_dev_idx as usize;
            if dev_idx >= MAX_VBIOS_THERMAL_DEVICES || (dev.device_mask & (1u32 << dev_idx)) == 0 {
                return false;
            }
        }
        c += 1;
    }
    true
}

/// Decodes only the VBIOS Thermal Device table (preferring `primary`, falling back to `fallback`),
/// used when the caller does not decode a VBIOS Thermal Channel table (e.g. GP100).
#[cfg(not(nv_rs_edu_guest))]
fn select_vbios_thermal_device_only(
    primary: impl FnMut(u64) -> Option<u32>,
    fallback: impl FnMut(u64) -> Option<u32>,
) -> Option<crate::nvdec_bringup::Storage> {
    decode_vbios_thermal_device(primary).or_else(|| decode_vbios_thermal_device(fallback))
}

/// Selects a coherent VBIOS Thermal Device + Thermal Channel pair across a primary ROM source
/// (e.g. ACPI `_ROM`) and a fallback ROM source (BAR0 PROM):
/// - Prefer a complete `(Some(dev), Some(ch))` pair whose channel table has at least one active
///   channel referencing an active device in `dev` from primary, then from fallback (so a primary
///   image with BIT perf slot `0x48 == 0` or a decoded-but-empty device table does not suppress a
///   coherent fallback pair).
/// - If neither source yields a coherent populated pair, preserve a device-only reply from primary
///   then fallback and return `None` for the channel table so the caller publishes an empty
///   fail-closed channel table instead of falling back to static GV100 channels.
#[cfg(not(nv_rs_edu_guest))]
fn select_vbios_thermal_pair(
    primary: impl FnMut(u64) -> Option<u32>,
    fallback: impl FnMut(u64) -> Option<u32>,
) -> (
    Option<crate::nvdec_bringup::Storage>,
    Option<crate::nvdec_bringup::Storage>,
) {
    let (p_dev, p_ch) = decode_vbios_thermal_pair(primary);
    if let (Some(d), Some(c)) = (p_dev.as_ref(), p_ch.as_ref()) {
        // SAFETY: `decode_vbios_thermal_pair` initializes `d` as `VbiosThermalDevice` and `c` as `VbiosThermalChannel`.
        if unsafe { storage_has_coherent_thermal_pair(d, c) } {
            return (p_dev, p_ch);
        }
    }
    let (f_dev, f_ch) = decode_vbios_thermal_pair(fallback);
    if let (Some(d), Some(c)) = (f_dev.as_ref(), f_ch.as_ref()) {
        // SAFETY: `decode_vbios_thermal_pair` initializes `d` as `VbiosThermalDevice` and `c` as `VbiosThermalChannel`.
        if unsafe { storage_has_coherent_thermal_pair(d, c) } {
            return (f_dev, f_ch);
        }
    }
    (p_dev.or(f_dev), None)
}

/// Decodes the thermal device table and, when requested, the coherent thermal channel table
/// from the same ROM reader into the caller's output slots.
#[cfg(not(nv_rs_edu_guest))]
fn decode_vbios_thermal_slots(
    dev_slot: &mut Option<crate::nvdec_bringup::Storage>,
    thermal_channel: &mut Option<&mut Option<crate::nvdec_bringup::Storage>>,
    try_rd: impl FnMut(u64) -> Option<u32>,
) {
    if let Some(ch_slot) = thermal_channel.as_deref_mut() {
        let (dev, ch) = decode_vbios_thermal_pair(try_rd);
        let coherent_ch = match (dev.as_ref(), ch) {
            // SAFETY: `decode_vbios_thermal_pair` initializes `d` as `VbiosThermalDevice` and `c` as `VbiosThermalChannel`.
            (Some(d), Some(c)) if unsafe { storage_has_coherent_thermal_pair(d, &c) } => Some(c),
            _ => None,
        };
        *dev_slot = dev;
        *ch_slot = coherent_ch;
    } else {
        *dev_slot = decode_vbios_thermal_device(try_rd);
    }
}

/// Decodes a coherent VBIOS Thermal Device + Thermal Channel pair from the same ROM source.
/// When the thermal device table is absent or fails to decode, the channel table is omitted too.
#[cfg(not(nv_rs_edu_guest))]
fn decode_vbios_thermal_pair(
    mut try_rd: impl FnMut(u64) -> Option<u32>,
) -> (
    Option<crate::nvdec_bringup::Storage>,
    Option<crate::nvdec_bringup::Storage>,
) {
    let dev = decode_vbios_thermal_device(&mut try_rd);
    let ch = if dev.is_some() {
        decode_vbios_thermal_channel(&mut try_rd)
    } else {
        None
    };
    (dev, ch)
}

/// Decodes a GPU's VBIOS Thermal Channel Table into heap scratch outside `nv_rs_rmapi_node_lock`.
#[cfg(not(nv_rs_edu_guest))]
fn decode_vbios_thermal_channel(
    mut try_rd: impl FnMut(u64) -> Option<u32>,
) -> Option<crate::nvdec_bringup::Storage> {
    use nv_rs_core::rmapi::nvml_ctrl::{
        VbiosThermalChannel, read_prom_vbios_thermal_channel_into, reset_vbios_thermal_channel,
    };
    let scratch = crate::nvdec_bringup::Storage::zeroed(core::mem::size_of::<VbiosThermalChannel>())
        .filter(|storage| storage.aligned_for::<VbiosThermalChannel>())?;
    // SAFETY: `scratch` is exclusively owned, sized, and aligned for `VbiosThermalChannel`.
    let tmp = unsafe { scratch.pointer.cast::<VbiosThermalChannel>().as_mut() };
    reset_vbios_thermal_channel(tmp);
    let mut read_failed = false;
    let decoded = read_prom_vbios_thermal_channel_into(
        |off| match try_rd(off) {
            Some(v) => v,
            None => {
                read_failed = true;
                0
            }
        },
        tmp,
    );
    (!read_failed && decoded).then_some(scratch)
}

/// Releases a GPU's VBIOS thermal channel slot while `nv_rs_rmapi_node_lock` is held and after
/// any referencing `GpuFacts::vbios_thermal_channel` has been cleared or retired.
#[cfg(not(nv_rs_edu_guest))]
fn reset_vbios_thermal_channel_slot_locked(gpu_id: u32) {
    if gpu_id == 0 {
        return;
    }
    VBIOS_THERMAL_CHANNEL.reset_gpu(
        gpu_id,
        nv_rs_core::rmapi::nvml_ctrl::reset_vbios_thermal_channel,
    );
}

/// Publishes (or clears) `GpuFacts::vbios_thermal_channel` and the shared slot table atomically
/// under `nv_rs_rmapi_node_lock` (`nv_rs_rm_api_lock` -> `nv_rs_rmapi_node_lock`).
///
/// When `fail_closed_on_none` is true (non-GP100 legacy Maxwell/Pascal activation), a `None`
/// decode or exhausted pool publishes `VbiosTableRef::Static(&VbiosThermalChannel::EMPTY)` so
/// `0x2080853a`/`0x2080853b` fail closed instead of falling back to the GV100 static table.
#[cfg(not(nv_rs_edu_guest))]
unsafe fn publish_vbios_thermal_channel(
    node: *mut Node,
    gpu_id: u32,
    decoded: Option<&nv_rs_core::rmapi::nvml_ctrl::VbiosThermalChannel>,
    fail_closed_on_none: bool,
) {
    // SAFETY: `nv_rs_rmapi_node_lock` is held by `_node_guard` for `facts_mut` and owner publication.
    let _node_guard = unsafe { RmapiNodeLockGuard::acquire() };
    if gpu_id == 0 || node.is_null() {
        return;
    }
    // SAFETY: caller guarantees `node` points to a valid `Node` guarded by `RmapiNodeLockGuard`.
    let Some(facts) = (unsafe { (*node).gpus.facts_mut(gpu_id) }) else {
        // GPU was removed concurrently: never claim a slot for a departed GPU.
        return;
    };
    let fallback = fail_closed_on_none.then_some(
        nv_rs_core::rmapi::nvml_ctrl::VbiosTableRef::Static(
            &nv_rs_core::rmapi::nvml_ctrl::VbiosThermalChannel::EMPTY,
        ),
    );
    facts.vbios_thermal_channel = fallback;
    match decoded {
        Some(src) => {
            if let Some(generation) = VBIOS_THERMAL_CHANNEL.publish(
                gpu_id,
                src,
                nv_rs_core::rmapi::nvml_ctrl::copy_vbios_thermal_channel,
            ) {
                facts.vbios_thermal_channel =
                    Some(nv_rs_core::rmapi::nvml_ctrl::VbiosTableRef::Live {
                        gpu_id,
                        generation,
                        with_table: with_live_vbios_thermal_channel,
                    });
            }
        }
        None => {
            reset_vbios_thermal_channel_slot_locked(gpu_id);
        }
    }
}

/// Reads the InfoROM flash file system of a GV100 into its slot and publishes it in `facts`;
/// without a file system `facts` holds none, the slot is released and the older answers stay.
/// `function` is the PCI function of the GPU's registration. Pascal boards use
/// [`read_legacy_inforom`].
///
/// # Safety
/// The caller holds the RM API lock and the node lock, as every reader of the slot does.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
unsafe fn refresh_flash_inforom(
    facts: &mut nv_rs_core::rmapi::gpu::GpuFacts,
    gpu_id: u32,
    function: Option<u8>,
    try_rd: impl Fn(u64) -> Option<u32>,
) {
    if !facts.is_gv100() {
        return;
    }
    facts.vbios_tesla_clocks = None;
    facts.gp100_inforom = None;
    facts.ecc_modes = None;
    let Some(function) = function else {
        return;
    };
    // SAFETY: the locks of the caller serialize the owner table.
    let Some(slot) = (unsafe { gp100_inforom_slot(gpu_id, function) }) else {
        return;
    };
    // SAFETY: the slot belongs to this registration; the one reference to it, in that GPU's
    // facts, was dropped above under the caller's locks.
    let ir = unsafe { &mut (*ptr::addr_of_mut!(GP100_INFOROM))[slot] };
    if nv_rs_core::gpu::gp100_inforom::read_into(try_rd, ir) {
        facts.gp100_inforom = Some(&*ir);
    } else {
        // SAFETY: the caller's node lock protects the slot, and no facts row refers to it.
        unsafe { gp100_inforom_release_slot(gpu_id, slot) };
    }
}

/// Stores the answer to `0x20800133` once the InfoROM of this activation is published. GV100 always answers from it, a
/// Pascal board only if it is mounted: a refused mount can be this driver's own rule (stock divergence SD-97).
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn refresh_ecc_modes(facts: &mut nv_rs_core::rmapi::gpu::GpuFacts, disabled: bool, rd: impl Fn(u64) -> Option<u32>) {
    let inforom = facts.flash_inforom();
    let skip = disabled || facts.props.is_virtual || (inforom.is_none() && !facts.is_gv100());
    facts.ecc_modes = (!skip).then(|| nv_rs_core::rmapi::nvml_ctrl::read_ecc_modes(inforom, rd));
}

/// Kernel-mutex-synchronized static slot pool for `rmapi_node` per-GPU VBIOS tables,
/// binding each live publication to a monotonic generation so copied
/// [`nv_rs_core::rmapi::nvml_ctrl::VbiosTableRef`] handles stay race-free across
/// concurrent updates and never resolve to a re-registered GPU at the same `gpu_id`.
#[cfg(not(nv_rs_edu_guest))]
struct SyncVbiosPool<T, const N: usize> {
    next_gen: core::sync::atomic::AtomicU64,
    owners: core::cell::UnsafeCell<[(u32, u64); N]>,
    slots: [core::cell::UnsafeCell<T>; N],
}

// SAFETY: Every read and write to `owners`/`slots` acquires `nv_rs_vbios_pool_mtx`;
// `T: Send + Sync` permits `&mut T` access across threads through `&self`.
#[cfg(not(nv_rs_edu_guest))]
unsafe impl<T: Send + Sync, const N: usize> Sync for SyncVbiosPool<T, N> {}

#[cfg(not(nv_rs_edu_guest))]
struct VbiosPoolLockGuard(core::marker::PhantomData<*mut ()>);

#[cfg(not(nv_rs_edu_guest))]
impl VbiosPoolLockGuard {
    fn acquire() -> Self {
        // SAFETY: `nv_rs_vbios_pool_lock` is a leaf C mutex (`nv_rs_vbios_pool_mtx`)
        // paired with `nv_rs_vbios_pool_unlock` in `Drop` and never acquired recursively.
        unsafe { nv_rs_vbios_pool_lock() };
        Self(core::marker::PhantomData)
    }
}

#[cfg(not(nv_rs_edu_guest))]
impl Drop for VbiosPoolLockGuard {
    fn drop(&mut self) {
        // SAFETY: Matches `nv_rs_vbios_pool_lock()` in `VbiosPoolLockGuard::acquire` on this task.
        unsafe { nv_rs_vbios_pool_unlock() };
    }
}

#[cfg(not(nv_rs_edu_guest))]
impl<T, const N: usize> SyncVbiosPool<T, N> {
    const fn from_slots(slots: [core::cell::UnsafeCell<T>; N]) -> Self {
        Self {
            next_gen: core::sync::atomic::AtomicU64::new(1),
            owners: core::cell::UnsafeCell::new([(0, 0); N]),
            slots,
        }
    }

    fn alloc_generation(&self) -> u64 {
        loop {
            let generation = self
                .next_gen
                .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            if generation != 0 {
                return generation;
            }
        }
    }

    fn with_gpu(&self, gpu_id: u32, generation: u64, cb: &mut dyn FnMut(Option<&T>)) {
        let _guard = VbiosPoolLockGuard::acquire();
        // SAFETY: `VbiosPoolLockGuard` serializes all `owners` and `slots` access.
        unsafe {
            let owners = &*self.owners.get();
            let found = if gpu_id == 0 || generation == 0 {
                None
            } else {
                owners
                    .iter()
                    .zip(self.slots.iter())
                    .find(|&(&(owner, slot_gen), _)| owner == gpu_id && slot_gen == generation)
                    .map(|(_, slot)| &*slot.get())
            };
            cb(found);
        }
    }

    fn reset_gpu(&self, gpu_id: u32, reset_slot: impl Fn(&mut T)) {
        let _guard = VbiosPoolLockGuard::acquire();
        // SAFETY: `VbiosPoolLockGuard` guarantees exclusive access to `owners` and `slots`.
        unsafe {
            let owners = &mut *self.owners.get();
            for (owner, slot) in owners.iter_mut().zip(self.slots.iter()) {
                if owner.0 == gpu_id {
                    reset_slot(&mut *slot.get());
                    *owner = (0, 0);
                }
            }
        }
    }

    fn publish(&self, gpu_id: u32, src: &T, copy_slot: impl FnOnce(&mut T, &T)) -> Option<u64> {
        let _guard = VbiosPoolLockGuard::acquire();
        // SAFETY: `VbiosPoolLockGuard` guarantees exclusive access to `owners` and `slots`.
        unsafe {
            let owners = &mut *self.owners.get();
            let idx = owners
                .iter()
                .position(|&(o, _)| o == gpu_id)
                .or_else(|| owners.iter().position(|&(o, _)| o == 0))?;
            copy_slot(&mut *self.slots[idx].get(), src);
            let generation = self.alloc_generation();
            owners[idx] = (gpu_id, generation);
            Some(generation)
        }
    }

    #[cfg(all(test, feature = "host"))]
    fn contains_owner(&self, gpu_id: u32) -> bool {
        let _guard = VbiosPoolLockGuard::acquire();
        // SAFETY: `VbiosPoolLockGuard` serializes all `owners` access.
        unsafe { (&*self.owners.get()).iter().any(|&(o, _)| o == gpu_id) }
    }

    #[cfg(all(test, feature = "host"))]
    fn all_owners_empty(&self) -> bool {
        let _guard = VbiosPoolLockGuard::acquire();
        // SAFETY: `VbiosPoolLockGuard` serializes all `owners` access.
        unsafe { (&*self.owners.get()).iter().all(|&(o, g)| o == 0 && g == 0) }
    }

    #[cfg(all(test, feature = "host"))]
    fn clear_all(&self, reset_slot: impl Fn(&mut T)) {
        let _guard = VbiosPoolLockGuard::acquire();
        // SAFETY: `VbiosPoolLockGuard` guarantees exclusive access to `owners` and `slots`.
        unsafe {
            let owners = &mut *self.owners.get();
            for (owner, slot) in owners.iter_mut().zip(self.slots.iter()) {
                reset_slot(&mut *slot.get());
                *owner = (0, 0);
            }
        }
    }
}

/// Per-GPU decoded VBIOS Thermal Policy Table slots, mutex-synchronized internally and updated
/// under `nv_rs_rmapi_node_lock`.
#[cfg(not(nv_rs_edu_guest))]
static VBIOS_THERMAL_POLICY: SyncVbiosPool<
    nv_rs_core::rmapi::nvml_ctrl::VbiosThermalPolicy,
    GP100_INFOROM_SLOTS,
> = SyncVbiosPool::from_slots(
    [const { core::cell::UnsafeCell::new(nv_rs_core::rmapi::nvml_ctrl::VbiosThermalPolicy::EMPTY) };
        GP100_INFOROM_SLOTS],
);

#[cfg(not(nv_rs_edu_guest))]
fn with_live_vbios_thermal_policy(
    gpu_id: u32,
    generation: u64,
    cb: &mut dyn FnMut(Option<&nv_rs_core::rmapi::nvml_ctrl::VbiosThermalPolicy>),
) {
    VBIOS_THERMAL_POLICY.with_gpu(gpu_id, generation, cb);
}

#[cfg(not(nv_rs_edu_guest))]
struct VbiosThermalPolicyStorage(crate::nvdec_bringup::Storage);
#[cfg(not(nv_rs_edu_guest))]
impl VbiosThermalPolicyStorage {
    fn as_ref(&self) -> &nv_rs_core::rmapi::nvml_ctrl::VbiosThermalPolicy {
        // SAFETY: constructed only by `decode_vbios_thermal_policy_for` after zero/align/init.
        unsafe { self.0.pointer.cast().as_ref() }
    }
}
/// Decodes a GPU's VBIOS Thermal Policy Table into heap scratch outside `nv_rs_rmapi_node_lock`.
#[cfg(not(nv_rs_edu_guest))]
fn decode_vbios_thermal_policy(try_rd: impl FnMut(u64) -> Option<u32>) -> Option<VbiosThermalPolicyStorage> {
    decode_vbios_thermal_policy_for(false, false, try_rd)
}
/// [`decode_vbios_thermal_policy`] with GV100 board rules (`SD-218`) and BAR0 PRI checking.
#[cfg(not(nv_rs_edu_guest))]
fn decode_vbios_thermal_policy_for(gv100: bool, bar0: bool, try_rd: impl FnMut(u64) -> Option<u32>) -> Option<VbiosThermalPolicyStorage> {
    use nv_rs_core::rmapi::nvml_ctrl::{reset_vbios_thermal_policy, try_read_prom_vbios_thermal_policy_into, VbiosThermalPolicy};
    let scratch = crate::nvdec_bringup::Storage::zeroed(core::mem::size_of::<VbiosThermalPolicy>())
        .filter(|storage| storage.aligned_for::<VbiosThermalPolicy>())?;
    // SAFETY: `scratch` is exclusively owned, sized, and aligned for `VbiosThermalPolicy`.
    let tmp = unsafe { scratch.pointer.cast::<VbiosThermalPolicy>().as_mut() };
    reset_vbios_thermal_policy(tmp);
    try_read_prom_vbios_thermal_policy_into(gv100, gv100 && bar0, try_rd, tmp).then_some(VbiosThermalPolicyStorage(scratch))
}

/// The temperature limit of the memory in the captured `rom`, if it lowers the power limit.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn vbios_memory_power_policy(
    rom: &[u8],
) -> Option<nv_rs_core::gpu::thermal_power::ThermalPowerPolicy> {
    let storage = decode_vbios_thermal_policy(|at| {
        let at = usize::try_from(at.checked_sub(nv_rs_core::gpu::rom::PROM_BASE.into())?).ok()?;
        Some(nv_rs_core::le::idx::u32(rom.get(at..at.checked_add(4)?)?, 0))
    })?;
    storage.as_ref().memory_power_policy()
}

/// Releases a GPU's VBIOS thermal policy slot while `nv_rs_rmapi_node_lock` is held and after
/// any referencing `GpuFacts::vbios_thermal_policy` has been cleared or retired.
#[cfg(not(nv_rs_edu_guest))]
fn reset_vbios_thermal_policy_slot_locked(gpu_id: u32) {
    if gpu_id == 0 {
        return;
    }
    VBIOS_THERMAL_POLICY.reset_gpu(
        gpu_id,
        nv_rs_core::rmapi::nvml_ctrl::reset_vbios_thermal_policy,
    );
}

/// Publishes (or clears) `GpuFacts::vbios_thermal_policy` and the shared slot table atomically
/// under `nv_rs_rmapi_node_lock` (`nv_rs_rm_api_lock` -> `nv_rs_rmapi_node_lock`).
#[cfg(not(nv_rs_edu_guest))]
unsafe fn publish_vbios_thermal_policy(
    node: *mut Node,
    gpu_id: u32,
    decoded: Option<&nv_rs_core::rmapi::nvml_ctrl::VbiosThermalPolicy>,
) {
    // SAFETY: `nv_rs_rmapi_node_lock` is held by `_node_guard` for `facts_mut` and owner publication.
    let _node_guard = unsafe { RmapiNodeLockGuard::acquire() };
    if gpu_id == 0 || node.is_null() {
        return;
    }
    // SAFETY: caller guarantees `node` points to a valid `Node` guarded by `RmapiNodeLockGuard`.
    let Some(facts) = (unsafe { (*node).gpus.facts_mut(gpu_id) }) else {
        // GPU was removed concurrently: never claim a slot for a departed GPU.
        return;
    };
    facts.vbios_thermal_policy = None;
    match decoded {
        Some(src) => {
            if let Some(generation) = VBIOS_THERMAL_POLICY.publish(
                gpu_id,
                src,
                nv_rs_core::rmapi::nvml_ctrl::copy_vbios_thermal_policy,
            ) {
                facts.vbios_thermal_policy =
                    Some(nv_rs_core::rmapi::nvml_ctrl::VbiosTableRef::Live {
                        gpu_id,
                        generation,
                        with_table: with_live_vbios_thermal_policy,
                    });
            }
        }
        None => {
            reset_vbios_thermal_policy_slot_locked(gpu_id);
        }
    }
}

/// Per-GPU InfoROM `ECC` v4.1 per-partition aggregate counters (`16 × 8 u32`), mutex-synchronized
/// and generation-checked via `SyncVbiosPool` (using `gpu_id.wrapping_add(1)` so `gpu_id == 0`
/// is a valid key while `u32::MAX` remains rejected).
#[cfg(not(nv_rs_edu_guest))]
static INFOROM_ECC_V41: SyncVbiosPool<[[u32; 8]; 16], GP100_INFOROM_SLOTS> =
    SyncVbiosPool::from_slots([const { core::cell::UnsafeCell::new([[0u32; 8]; 16]) };
        GP100_INFOROM_SLOTS]);

#[cfg(not(nv_rs_edu_guest))]
fn inforom_ecc_v41_slot_key(gpu_id: u32) -> Option<u32> {
    (gpu_id != u32::MAX).then_some(gpu_id.wrapping_add(1))
}

#[cfg(not(nv_rs_edu_guest))]
fn copy_inforom_ecc_v41(dst: &mut [[u32; 8]; 16], src: &[[u32; 8]; 16]) {
    let mut p = 0usize;
    while p < 16 {
        let mut k = 0usize;
        while k < 8 {
            // SAFETY: `&mut dst[p][k]` is a valid, aligned, exclusively-owned `u32` slot;
            // volatile store prevents LLVM loop-idiom lowering to `memcpy` in kernel objects.
            unsafe { core::ptr::write_volatile(&mut dst[p][k], src[p][k]) };
            k += 1;
        }
        p += 1;
    }
}

#[cfg(not(nv_rs_edu_guest))]
fn reset_inforom_ecc_v41(dst: &mut [[u32; 8]; 16]) {
    let mut p = 0usize;
    while p < 16 {
        let mut k = 0usize;
        while k < 8 {
            // SAFETY: `&mut dst[p][k]` is a valid, aligned, exclusively-owned `u32` slot;
            // volatile store prevents LLVM loop-idiom lowering to `memset` in kernel objects.
            unsafe { core::ptr::write_volatile(&mut dst[p][k], 0) };
            k += 1;
        }
        p += 1;
    }
}

#[cfg(not(nv_rs_edu_guest))]
fn with_live_inforom_ecc_v41(
    slot_key: u32,
    generation: u64,
    cb: &mut dyn FnMut(Option<&[[u32; 8]; 16]>),
) {
    INFOROM_ECC_V41.with_gpu(slot_key, generation, cb);
}

#[cfg(not(nv_rs_edu_guest))]
fn publish_inforom_ecc_v41(
    gpu_id: u32,
    entries: &[[u32; 8]; 16],
) -> Option<nv_rs_core::rmapi::nvml_ctrl::VbiosTableRef<[[u32; 8]; 16]>> {
    let slot_key = inforom_ecc_v41_slot_key(gpu_id)?;
    let generation = INFOROM_ECC_V41.publish(slot_key, entries, copy_inforom_ecc_v41)?;
    Some(nv_rs_core::rmapi::nvml_ctrl::VbiosTableRef::Live {
        gpu_id: slot_key,
        generation,
        with_table: with_live_inforom_ecc_v41,
    })
}

/// Returns `slot` owned by `gpu_id` inside `(occupied, owners)`, claiming a free slot when
/// `claim` is true (`gpu_id == u32::MAX` is reserved as invalid).
#[cfg(not(nv_rs_edu_guest))]
fn occupied_slot_for(
    occupied: &mut [bool],
    owners: &mut [u32],
    gpu_id: u32,
    claim: bool,
) -> Option<usize> {
    if gpu_id == u32::MAX {
        return None;
    }
    let len = occupied.len().min(owners.len());
    let mut i = 0usize;
    while i < len {
        if occupied[i] && owners[i] == gpu_id {
            return Some(i);
        }
        i += 1;
    }
    if !claim {
        return None;
    }
    let slot = occupied[..len].iter().position(|&used| !used)?;
    occupied[slot] = true;
    owners[slot] = gpu_id;
    Some(slot)
}

/// Releases any InfoROM ECC v4.1 slot owned by `gpu_id` after `gpus.remove(gpu_id)` has removed
/// its `GpuFacts` (so no surviving reference can observe cleared data). Runs under the RM API lock.
/// Flash `GP100_INFOROM` slots are retired under the node lock after facts removal by
/// `nv_rs_rmapi_gpu_inforom_remove`.
#[cfg(not(nv_rs_edu_guest))]
unsafe fn release_inforom_slots(gpu_id: u32) {
    if let Some(slot_key) = inforom_ecc_v41_slot_key(gpu_id) {
        INFOROM_ECC_V41.reset_gpu(slot_key, reset_inforom_ecc_v41);
    }
}

#[cfg(not(nv_rs_edu_guest))]
struct PciPromRegs {
    pci: *mut core::ffi::c_void,
}

#[cfg(not(nv_rs_edu_guest))]
impl nv_rs_core::gpu::registers::RegisterIo for PciPromRegs {
    fn read32(&mut self, offset: u32) -> Result<u32, nv_rs_abi::NvStatus> {
        let mut v = 0u32;
        if unsafe { nv_rs_pci_read32(self.pci, u64::from(offset), &mut v) } != 0 {
            return Err(nv_rs_abi::NvStatus(0x25));
        }
        Ok(v)
    }

    fn write32(&mut self, _offset: u32, _value: u32) -> Result<(), nv_rs_abi::NvStatus> {
        Err(nv_rs_abi::NvStatus(0x56))
    }
}

#[cfg(not(nv_rs_edu_guest))]
unsafe fn pci_dev_and_bar0_vaddr(pci: *mut core::ffi::c_void) -> (usize, usize) {
    let mut bar0_mapped = 0u64;
    let mut bar0_phys = 0u64;
    let mut bar0_bytes = 0u64;
    let _ = unsafe { nv_rs_pci_bar0_info(pci, &mut bar0_mapped, &mut bar0_phys, &mut bar0_bytes) };
    (
        unsafe { nv_rs_pci_pdev(pci) } as usize,
        bar0_mapped as usize,
    )
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
unsafe fn populate_live_inforom(
    gpu_id: u32,
    pci: *mut core::ffi::c_void,
    props: &mut nv_rs_core::rmapi::gpu::GpuProps,
) {
    let mut regs = PciPromRegs { pci };
    let scratch = unsafe { &mut *ptr::addr_of_mut!(INFOROM_SCAN_SCRATCH) };
    props.populate_inforom_from_prom(&mut regs, scratch);
    if !scratch.ecc_v41_valid {
        let jffs_rd = |off: u64| {
            use nv_rs_core::gpu::registers::RegisterIo;
            regs.read32(off as u32).ok()
        };
        if let Some(len) = nv_rs_core::gpu::gp100_inforom::read_object_into(
            jffs_rd,
            b"ECC",
            &mut scratch.obj_buf,
        ) {
            scratch.ecc_v41_valid =
                nv_rs_core::gpu::vbios_devinit::parse_inforom_ecc_v41_into_with_checksum(
                    &scratch.obj_buf[..len],
                    false,
                    &mut scratch.ecc_v41_entries,
                );
        }
    }
    if scratch.ecc_v41_valid {
        props.inforom_ecc_v41 = publish_inforom_ecc_v41(gpu_id, &scratch.ecc_v41_entries);
    } else if let Some(slot_key) = inforom_ecc_v41_slot_key(gpu_id) {
        INFOROM_ECC_V41.reset_gpu(slot_key, reset_inforom_ecc_v41);
    }
}

/// Applies any InfoROM `PBL` retired physical VRAM pages captured by the most recent
/// `populate_live_inforom` scan (or, with `try_gp100_block_fs`, by the flash file system read) to
/// `node.classes.memory` for `gpu_id` (#1683), unless a list with pages is already in force.
/// Returns `-ENOMEM` (`-12`) if the retired-page ledger cannot be updated so activation fails
/// closed rather than admitting allocations over known-bad VRAM pages.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
unsafe fn apply_live_inforom_retired_pages(
    node: &mut Node,
    gpu_id: u32,
    ecc_enabled: Option<bool>,
    pci: *mut core::ffi::c_void,
    try_gp100_block_fs: bool,
) -> Result<(), i32> {
    let scratch = unsafe { &mut *ptr::addr_of_mut!(INFOROM_SCAN_SCRATCH) };
    if scratch.pbl.count == 0 && try_gp100_block_fs {
        let mut regs = PciPromRegs { pci };
        let rd32 = |addr: u64| {
            use nv_rs_core::gpu::registers::RegisterIo;
            regs.read32(addr as u32).ok()
        };
        // Stock reads the list only from this file system, so this result is the one to report
        // (stock divergence SD-104).
        scratch.pbl.clear();
        if let Ok(pbl_buf) = <&mut [u8; 1536]>::try_from(&mut scratch.obj_buf[..1536])
            && let Some(len) = nv_rs_core::gpu::gp100_inforom::read_pbl_into(rd32, pbl_buf)
            && let Err(refused) =
                nv_rs_core::gpu::vbios_devinit::parse_inforom_pbl_entries_with_checksum(
                    &scratch.obj_buf[..len],
                    false,
                    &mut scratch.pbl,
                )
        {
            scratch.pbl.status = refused;
        }
    }
    // The first list with pages stays in force until the GPU is removed; one without pages gives way
    // only to another list, not to a failed read (stock divergence SD-111).
    if node.gpus.pbl_status(gpu_id) == nv_rs_abi::NvStatus::OK
        && (node.gpus.pbl_entries(gpu_id).is_some()
            || scratch.pbl.status != nv_rs_abi::NvStatus::OK)
    {
        return Ok(());
    }
    let count = scratch
        .pbl
        .count
        .min(nv_rs_core::gpu::vbios_devinit::INFOROM_PBL_MAX_ENTRIES);
    let excluded = if count == 0 {
        Ok(())
    } else {
        let res = match ecc_enabled {
            Some(true) => node
                .classes
                .memory
                .set_retired_pfns(gpu_id, &scratch.pbl.ecc_on[..count]),
            Some(false) => node
                .classes
                .memory
                .set_retired_pfns(gpu_id, &scratch.pbl.ecc_off[..count]),
            // stock divergence SD-237: when ECC mode is still unknown on a first
            // activation, exclude both ECC-on and ECC-off PFNs of every entry.
            None => node.classes.memory.set_retired_pfn_lists(
                gpu_id,
                &[&scratch.pbl.ecc_on[..count], &scratch.pbl.ecc_off[..count]],
            ),
        };
        res.map_err(|_| nv_rs_core::rmapi::system::ENOMEM)
    };
    // The same entries answer FB_GET_OFFLINED_PAGES (0x20801322) for this GPU, but only pages
    // that the allocator now excludes (stock divergence SD-104).
    if excluded.is_err() {
        scratch.pbl.clear();
    }
    node.gpus.set_pbl_entries(gpu_id, &scratch.pbl);
    excluded
}

/// Reads `NV_PFB_FBPA_ECC_CONTROL` (`0x9a_050c`), retrying once if the first read fails or
/// returns a PRI-fault word. If both reads fail, keeps the previously known state, or leaves
/// the mode unknown on a first activation (stock divergence SD-237).
#[cfg(not(nv_rs_edu_guest))]
fn refresh_ecc_enabled_with(
    facts: &mut GpuFacts,
    mut read: impl FnMut(u64) -> Result<u32, nv_rs_abi::NvStatus>,
) {
    for _ in 0..2 {
        if let Ok(ecc_ctl) = read(0x9a_050c)
            && !nv_rs_core::gpu::bar0_poll::is_pri_fault_word(ecc_ctl)
        {
            facts.update_ecc_enabled(ecc_ctl);
            return;
        }
    }
}

/// Refreshes `facts.ecc_enabled` from `NV_PFB_FBPA_ECC_CONTROL` (`0x9a_050c`, same register as
/// attach slot 22).
#[cfg(not(nv_rs_edu_guest))]
fn refresh_ecc_enabled(facts: &mut GpuFacts, pci: *mut core::ffi::c_void) {
    refresh_ecc_enabled_with(facts, |off| crate::rmapi_engine::pci_read32_checked(pci, off));
}

/// Gives the retired pages of a GV100 to the client heap, before `LiveEnginePool::activate` takes
/// them for its own window. Stock reserves them while it builds its heap (`_nv043851rm`, `4d07b8`).
///
/// # Safety
/// The caller holds the RM API lock and the node lock and passes a live PCI handle.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
unsafe fn apply_gv100_retired_pages(
    node: &mut Node,
    gpu_id: u32,
    pci: *mut core::ffi::c_void,
) -> Result<(), i32> {
    let Some(f) = node.gpus.facts_mut(gpu_id) else { return Ok(()) };
    // SAFETY: the caller's locks serialize the scan scratch, and `pci` is live.
    unsafe {
        populate_live_inforom(gpu_id, pci, &mut f.props);
        // Read NV_PFB_FBPA_ECC_CONTROL (0x9a_050c, same register as attach slot 22)
        // before selecting ECC-on vs ECC-off InfoROM PBL retired PFNs (#1683).
        refresh_ecc_enabled(f, pci);
        let ecc_enabled = f.known_ecc_enabled();
        apply_live_inforom_retired_pages(node, gpu_id, ecc_enabled, pci, true)
    }
}

/// A V100 publishes its InfoROM only while the flash holds the file system and can be read, and holds
/// a slot only while it is published and the GPU is there. A Pascal board is left alone.
#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn flash_inforom_is_published_only_for_a_file_system_that_was_read() {
    use inforom::{gp100_inforom_owned_slot, nv_rs_rmapi_gpu_inforom_remove};

    let _pool = lock_test_engine_pool();
    let test_node = test_rmapi_node();
    let v100 = add_test_gpu(test_node.node, 0x5e, 0x1db5, 0x1400_00a1);
    let p100_sxm2 = add_test_gpu(test_node.node, 0x5f, 0x15f9, 0x1300_00a1);
    // An area without objects at a window offset seen on GV100; the rest of the flash is erased.
    let area = |off: u64| match off {
        0x34_0600 => Some(u32::from_le_bytes(*b"JFFS")),
        0x34_0604 => Some(2),
        0x34_0608 => Some(0xb000),
        _ => Some(u32::MAX),
    };
    let failing = |off: u64| area(off).filter(|_| off < 0x34_1000);
    let refresh = |gpu_id: u32, rd: &dyn Fn(u64) -> Option<u32>| {
        // SAFETY: the test owns the node and, with the engine pool lock, the InfoROM slots.
        unsafe {
            let facts = (*test_node.node).gpus.facts_mut(gpu_id).unwrap();
            refresh_flash_inforom(facts, gpu_id, Some(0), rd);
            facts.gp100_inforom.map(|ir| (ir.area, ir.area_size))
        }
    };
    // SAFETY: as above.
    let owns_slot = |gpu_id: u32| unsafe { gp100_inforom_owned_slot(gpu_id, 0) }.is_some();
    assert_eq!(refresh(v100, &area), Some((0x4_0600, 0xb000)));
    assert!(owns_slot(v100));
    // A later activation that finds no file system, or fails to read it, withdraws the first one.
    assert_eq!(refresh(v100, &|_| Some(u32::MAX)), None);
    assert!(!owns_slot(v100));
    assert_eq!(refresh(v100, &area), Some((0x4_0600, 0xb000)));
    assert_eq!(refresh(v100, &failing), None);
    assert!(!owns_slot(v100));
    assert_eq!(refresh(p100_sxm2, &area), None);
    assert!(!owns_slot(p100_sxm2));
    // GPU removal releases the slot of a V100 as it does that of a Pascal board.
    assert_eq!(refresh(v100, &area), Some((0x4_0600, 0xb000)));
    // SAFETY: the test owns the node and the slots; no reference into the row is held.
    unsafe {
        assert_eq!(nv_rs_rmapi_gpu_remove(test_node.node, 0, 0x5e, 0), 0);
        nv_rs_rmapi_gpu_inforom_remove(v100, 0);
    }
    assert!(!owns_slot(v100));
}

/// `0x20800133` follows the activation's InfoROM. A Pascal board without a mounted one and a virtual GPU store none.
#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn an_activation_stores_the_ecc_modes_of_its_inforom() {
    use nv_rs_core::{gpu::gp100_inforom::read_into, le::idx::copy};
    let _pool = lock_test_engine_pool();
    let test = test_rmapi_node();
    // `EEN` asks for ECC. BIT token `'i'`: version 2, 0x60 bytes at 0x400, default off, gate open.
    let mut prom = flash_image_with_pbl(&[0; 0x70]);
    copy(&mut prom[0x1080..], b"\x0eEEN");
    copy(&mut prom[0x1090..], b"EEN\x01\0\x70\0\0\x01");
    copy(&mut prom[0x1b0..], b"\xff\xb8BIT\0\0\0\x0c\x06\x01\0i\x02\x60\0\0\x04");
    prom[0x443] = 1;
    let blank = &(|_: u64| Some(u32::MAX)) as &dyn Fn(u64) -> _;
    let (on, refused) = (Some(Ok((true, Some(false)))), Some(Err(NvStatus::NOT_SUPPORTED)));
    for (bus, device, boot0, virtual_gpu, disabled, want) in [
        (0x6a, 0x1db5, 0x1400_00a1, false, false, [refused, refused, refused, refused, on, refused]),
        (0x6e, 0x1db5, 0x1400_00a1, false, true, [None; 6]),
        (0x6b, 0x15f8, 0x1300_00a1, false, false, [None, refused, refused, refused, on, refused]),
        (0x6c, 0x1b38, 0x1320_00a1, false, false, [None, refused, refused, refused, on, refused]),
        (0x6d, 0x1b38, 0x1320_00a1, true, false, [None; 6]),
    ] {
        let gpu_id = add_test_gpu(test.node, bus, device, boot0);
        // The versions are read first, then `EEN` from the same block. After a failure its subversion (0x1094) is 1.
        let (seen, failed) = (core::cell::Cell::new(false), core::cell::Cell::new(false));
        let word = |off: u64| nv_rs_core::le::idx::u32(&prom, (off - 0x30_0000) as usize);
        let read = |off: u64| Some(word(off) | u32::from(failed.get() && off == 0x30_1094));
        let fails = |off: u64| read(off).filter(|_| off != 0x30_1090 || !seen.replace(true));
        // SAFETY: the test owns the node and, with the engine pool lock, the InfoROM slots; the last call ends that.
        unsafe {
            let activate = |rd: &dyn Fn(u64) -> Option<u32>| {
                inforom::activate_gp100_inforom(test.node, gpu_id, 0, false, || true, |_| false, |i| read_into(rd, i));
                let facts = (*test.node).gpus.facts_mut(gpu_id).unwrap();
                facts.props.is_virtual = virtual_gpu;
                refresh_flash_inforom(facts, gpu_id, Some(0), rd);
                assert!(!facts.is_gv100() || facts.ecc_modes.is_none(), "kept without its InfoROM");
                let version = facts.gp100_inforom.and_then(|ir| ir.object_version(b"EEN"));
                assert!(facts.is_gv100() || version.is_none_or(|it| it == (1, 0)), "only `EEN` is taken again");
                failed.set(failed.get() || seen.replace(false));
                refresh_ecc_modes(facts, disabled, rd);
                facts.ecc_modes
            };
            assert_eq!([blank, &fails, blank, &fails, &read, blank].map(activate), want, "{device:#x}");
            inforom::nv_rs_rmapi_gpu_inforom_remove(gpu_id, 0);
        }
    }
}

/// A PROM image whose flash file system, with its area at 0x1000, holds `list` as its `PBL` object
/// in blocks from 0x1080 on, or no object for an empty slice. The length is a multiple of 0x70.
#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
fn flash_image_with_pbl(list: &[u8]) -> std::vec::Vec<u8> {
    let mut prom = std::vec![0u8; 0x1800];
    prom[0x1000..0x100c].copy_from_slice(b"JFFS\x02\0\0\0\0\x08\0\0");
    for (index, chunk) in list.chunks(0x70).enumerate() {
        let block = &mut prom[0x1080 + index * 0x80..][..0x80];
        block[..8].copy_from_slice(&[6, b'P', b'B', b'L', 0, 0, 0x70, 1]);
        block[4..6].copy_from_slice(&(index as u16 * 0x70).to_le_bytes());
        block[16..].copy_from_slice(chunk);
        block[8] = block.iter().fold(0u8, |sum, &b| sum.wrapping_sub(b));
    }
    prom
}

/// The retired-page list of the flash file system reaches the GPU also when flash words look like
/// register errors. A read that ends without a list gives none and leaves the status that stock
/// returns for it. A size word that is not the size of the list's version counts as such, whether
/// the block checksum covers it or state bit 3 waives it. The first list with pages then stays, in
/// the allocator and in the reply, until the GPU is removed.
#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn retired_pages_are_read_from_flash_words_that_look_like_register_errors() {
    const ERROR_WORD: [u8; 4] = 0xbadb_9f99u32.to_le_bytes();
    let _pool = lock_test_engine_pool();
    let test_node = test_rmapi_node();
    let add_gpu = || add_test_gpu(test_node.node, 0x5d, 0x1db5, 0x1400_00a1);
    let gpu_id = add_gpu();
    // PBL v2.01 with one page (ECC-on 0x12345, ECC-off 0x23456).
    let mut list = [0u8; 336];
    list[..11].copy_from_slice(&[b'P', b'B', b'L', 2, 1, 0x50, 1, 0, 12, 1, 0]);
    list[11..15].copy_from_slice(&0x1_2345u32.to_le_bytes());
    list[171..175].copy_from_slice(&0x2_3456u32.to_le_bytes());
    list[176..180].copy_from_slice(&ERROR_WORD);
    // One such word is in the list, one where the search looks for the area at 0x1000.
    let flash = |list: &[u8]| {
        let mut prom = flash_image_with_pbl(list);
        prom[0x80..0x84].copy_from_slice(&ERROR_WORD);
        prom
    };
    let changed = |bytes: &[(usize, u8)]| {
        let mut list = list;
        for &(at, value) in bytes {
            list[at] = value;
        }
        flash(&list)
    };
    let prom = flash(&list);
    let mut unchecked = prom.clone();
    unchecked[0x1095] -= 1;
    unchecked[0x1080] |= 8;
    let mut damaged = [prom.clone(), prom.clone()];
    damaged[0][0x10a0] ^= 1;
    damaged[1][0x1120] ^= 1;
    let mut missing_block = prom.clone();
    missing_block[0x1100..0x1180].fill(0xff);
    let other_page = changed(&[(11, 0x46)]);
    // Status and list of the reply, and the pages that the allocator excludes.
    let page = (0, Some((1, 0x1_2345, 0x2_3456)), [true, false]);
    let not_read = (0x56, None, [false; 2]);
    let invalid = (0x25, None, [false; 2]);
    let images = [
        ("no file system", std::vec![0xff; 0x1800], not_read),
        ("no list", flash(&[]), not_read),
        ("damaged first block", damaged[0].clone(), not_read),
        ("damaged later block", damaged[1].clone(), not_read),
        ("missing later block", missing_block, not_read),
        ("unknown version", changed(&[(4, 2)]), not_read),
        ("size 0", changed(&[(5, 0), (6, 0)]), not_read),
        ("size past the blocks", changed(&[(6, 2)]), not_read),
        ("size of 335", changed(&[(5, 0x4f)]), invalid),
        ("size of 335, unchecked", unchecked, invalid),
        ("size of 7", changed(&[(5, 7), (6, 0)]), invalid),
        ("size of 8", changed(&[(5, 8), (6, 0)]), invalid),
        ("wrong tag", changed(&[(0, b'X')]), invalid),
        ("empty list", changed(&[(9, 0)]), (0, None, [false; 2])),
    ];
    // SAFETY: the test owns the node and, with the engine pool lock, the scan scratch; the images
    // outlive their use by the fixture.
    unsafe {
        let pci = fixture_pci_create();
        fixture_mmio_enable();
        fixture_mmio_set(0x9a_050c, 1);
        fixture_prom_set(prom.as_ptr(), prom.len());
        // The InfoROM steps of an activation with this flash, then the state that it leaves.
        let apply = |image: &[u8]| {
            fixture_prom_set(image.as_ptr(), image.len());
            let node = &mut *test_node.node;
            populate_live_inforom(gpu_id, pci, &mut node.gpus.facts_mut(gpu_id).unwrap().props);
            assert_eq!(apply_gv100_retired_pages(node, gpu_id, pci), Ok(()));
            let excluded = [0x1_2345u64, 0x1_2346].map(|page| {
                let (base, last) = (page << 12, (page << 12) + 0xfff);
                let page = nv_rs_core::rmapi::memory::Extent { base, last };
                node.classes.memory.video_heap_stats(gpu_id, page).unwrap().0 != 0
            });
            let list = node.gpus.pbl_entries(gpu_id);
            (
                node.gpus.pbl_status(gpu_id).0,
                list.map(|list| (list.count, list.ecc_on[0], list.ecc_off[0])),
                excluded,
            )
        };
        let replace_gpu = || {
            assert_eq!(nv_rs_rmapi_gpu_remove(test_node.node, 0, 0x5d, 0), 0);
            assert_eq!(add_gpu(), gpu_id);
        };
        // For each image on a new GPU: the image, a list with one page, the image again.
        let mut results = std::vec::Vec::new();
        for (_, image, _) in &images {
            results.push([apply(image), apply(&prom), apply(image)]);
            replace_gpu();
        }
        fixture_mmio_set(0x9a_050c, 0);
        apply(&prom);
        let ecc_off = (*test_node.node).classes.memory.retired_pages().to_vec();
        fixture_mmio_set(0x9a_050c, 1);
        replace_gpu();
        let empty = &images.last().unwrap().1;
        let empty_then_unread = [apply(empty), apply(&images[0].1)];
        // Fresh GPU whose first ECC-control read fails or hits a PRI fault keeps both PFNs out.
        let mut unknown_first = std::vec::Vec::new();
        for fault in [None, Some(0xbadf_0001u32), Some(u32::MAX)] {
            replace_gpu();
            fixture_mmio_disable();
            fixture_mmio_enable();
            match fault {
                None => fixture_mmio_fail_read(0x9a_050c),
                Some(word) => fixture_mmio_set(0x9a_050c, word),
            }
            let first = apply(&prom);
            let pages = (*test_node.node).classes.memory.retired_pages().to_vec();
            fixture_mmio_disable();
            fixture_mmio_enable();
            fixture_mmio_set(0x9a_050c, 1);
            let later = apply(&prom);
            let pages_later = (*test_node.node).classes.memory.retired_pages().to_vec();
            unknown_first.push((fault, first, pages, later, pages_later));
        }
        replace_gpu();
        fixture_mmio_set(0x9a_050c, 1);
        let _ = apply(empty);
        fixture_mmio_fail_read(0x9a_050c);
        let first_of_two = [apply(&prom), apply(&other_page)];
        let failed_ecc_read = (*test_node.node).classes.memory.retired_pages().to_vec();
        assert!((*test_node.node).gpus.facts_mut(gpu_id).unwrap().ecc_enabled);
        fixture_mmio_fail_read(0x30_0000);
        let failed_later = apply(&prom);
        replace_gpu();
        let failed_first = apply(&prom);
        // An empty list of the flat scan does not stand in for the list that could not be read.
        (*ptr::addr_of_mut!(INFOROM_SCAN_SCRATCH)).pbl.status = nv_rs_abi::NvStatus::OK;
        let node = &mut *test_node.node;
        assert_eq!(
            apply_live_inforom_retired_pages(node, gpu_id, Some(true), pci, true),
            Ok(())
        );
        let flat_only = node.gpus.pbl_status(gpu_id).0;
        fixture_prom_set(ptr::null(), 0);
        fixture_mmio_disable();
        fixture_pci_close(pci);
        for (result, (name, _, expected)) in results.iter().zip(&images) {
            assert_eq!(result, &[*expected, page, page], "{name}");
        }
        assert_eq!(ecc_off, [(gpu_id, 0x2345_6000)]);
        for (fault, first, pages, later, pages_later) in unknown_first {
            assert_eq!(first, page, "{fault:x?}");
            assert_eq!(later, page, "{fault:x?}");
            assert_eq!(pages, [(gpu_id, 0x1234_5000), (gpu_id, 0x2345_6000)], "{fault:x?}");
            assert_eq!(pages_later, [(gpu_id, 0x1234_5000), (gpu_id, 0x2345_6000)], "{fault:x?}");
        }
        assert_eq!(failed_ecc_read, [(gpu_id, 0x1234_5000)]);
        assert_eq!(empty_then_unread, [(0, None, [false; 2]); 2]);
        assert_eq!((first_of_two, failed_later), ([page; 2], page));
        assert_eq!((failed_first, flat_only), (not_read, 0x56));
    }
}

/// Every Pascal board and GV100 keep the pages of their flash list out of use, as stock's reader has
/// no chip test. The list is that of a Tesla P40 with stock 580.196.11 (spamferkel, #1771 comment
/// 7834856768), in a file system made here. A list that is missing, damaged or cannot be read gives
/// no page, and the activation goes on.
#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn every_pascal_board_keeps_the_pages_of_its_flash_list_out_of_use() {
    const P40: u32 = 0x132;
    let _pool = lock_test_engine_pool();
    let test_node = test_rmapi_node();
    // PBL v3.00, 1,292 bytes in 12 blocks: one page with its ECC-on and its ECC-off number.
    let mut list = [0u8; 12 * 0x70];
    list[..11].copy_from_slice(&[b'P', b'B', b'L', 3, 0, 0x0c, 5, 0, 12, 1, 64]);
    list[11..15].copy_from_slice(&0x27_a4ddu32.to_le_bytes());
    list[523..527].copy_from_slice(&(0x2a_4971u32 | 4 << 29).to_le_bytes());
    let prom = flash_image_with_pbl(&list);
    let mut wrong_tag = list;
    wrong_tag[0] = b'X';
    let mut damaged = prom.clone();
    damaged[0x1600] ^= 1;
    // SAFETY: the test owns the node and, with the engine pool lock, the scan scratch; the images
    // outlive their use by the fixture.
    unsafe {
        let pci = fixture_pci_create();
        fixture_mmio_enable();
        // On a new GPU: the InfoROM steps of an activation, then the status of the list and whether
        // the allocator keeps back the ECC-on page, the ECC-off page and the page after the first.
        let apply = |chip: u32, ecc: bool, image: &[u8]| {
            fixture_prom_set(image.as_ptr(), image.len());
            let gpu_id = add_test_gpu(test_node.node, 0x5d, 0x1b38, chip << 20 | 0xa1);
            let node = &mut *test_node.node;
            let facts = node.gpus.facts_mut(gpu_id).unwrap();
            let flash_list = facts.has_flash_page_list();
            populate_live_inforom(gpu_id, pci, &mut facts.props);
            let applied = apply_live_inforom_retired_pages(node, gpu_id, Some(ecc), pci, flash_list);
            assert_eq!(applied, Ok(()));
            let kept_back = [0x27_a4ddu64, 0x2a_4971, 0x27_a4de].map(|page| {
                let (base, last) = (page << 12, (page << 12) + 0xfff);
                let page = nv_rs_core::rmapi::memory::Extent { base, last };
                node.classes.memory.video_heap_stats(gpu_id, page).unwrap().0 != 0
            });
            let status = node.gpus.pbl_status(gpu_id).0;
            assert_eq!(nv_rs_rmapi_gpu_remove(test_node.node, 0, 0x5d, 0), 0);
            (status, kept_back)
        };
        let chips = [0x130u32, 0x132, 0x134, 0x136, 0x137, 0x138, 0x140, 0x117, 0x120, 0x124, 0x162]
            .map(|chip| (chip, apply(chip, true, &prom)));
        let ecc_off = apply(P40, false, &prom);
        let without_page = [
            ("no list", apply(P40, true, &flash_image_with_pbl(&[])), 0x56),
            ("damaged block", apply(P40, true, &damaged), 0x56),
            ("wrong tag", apply(P40, true, &flash_image_with_pbl(&wrong_tag)), 0x25),
            ("no file system", apply(P40, true, &[0xff; 0x1800]), 0x56),
        ];
        fixture_mmio_fail_read(0x30_1600);
        let failed_read = apply(P40, true, &prom);
        // A failed or PRI-fault read of 0x9a_050c keeps the known ECC state on Pascal and Maxwell,
        // and keeps the ECC-on retired page when the first nonempty list is installed.
        let mut legacy_ecc_checks = std::vec::Vec::new();
        for chip in [P40, 0x120u32] {
            let gpu_id = add_test_gpu(test_node.node, 0x5d, 0x1b38, chip << 20 | 0xa1);
            let node = &mut *test_node.node;
            fixture_mmio_disable();
            fixture_mmio_enable();
            fixture_mmio_fail_read(0x9a_050c);
            refresh_ecc_enabled(node.gpus.facts_mut(gpu_id).unwrap(), pci);
            let init_fail = node.gpus.facts(gpu_id).unwrap().ecc_enabled;
            fixture_mmio_disable();
            fixture_mmio_enable();
            fixture_mmio_set(0x9a_050c, 0xbadf_0001);
            refresh_ecc_enabled(node.gpus.facts_mut(gpu_id).unwrap(), pci);
            let init_pri = node.gpus.facts(gpu_id).unwrap().ecc_enabled;
            fixture_mmio_set(0x9a_050c, 1);
            refresh_ecc_enabled(node.gpus.facts_mut(gpu_id).unwrap(), pci);
            let read_one = node.gpus.facts(gpu_id).unwrap().ecc_enabled;
            fixture_mmio_set(0x9a_050c, u32::MAX);
            refresh_ecc_enabled(node.gpus.facts_mut(gpu_id).unwrap(), pci);
            let kept_ff = node.gpus.facts(gpu_id).unwrap().ecc_enabled;
            fixture_mmio_set(0x9a_050c, 0xbad0_0000);
            refresh_ecc_enabled(node.gpus.facts_mut(gpu_id).unwrap(), pci);
            let kept_bad = node.gpus.facts(gpu_id).unwrap().ecc_enabled;
            refresh_ecc_enabled(node.gpus.facts_mut(gpu_id).unwrap(), ptr::null_mut());
            let kept_null = node.gpus.facts(gpu_id).unwrap().ecc_enabled;
            fixture_mmio_fail_read(0x9a_050c);
            refresh_ecc_enabled(node.gpus.facts_mut(gpu_id).unwrap(), pci);
            let kept_fail = node.gpus.facts(gpu_id).unwrap().ecc_enabled;
            let retired_after_fail = if chip == P40 {
                fixture_prom_set(prom.as_ptr(), prom.len());
                let facts = node.gpus.facts_mut(gpu_id).unwrap();
                let (ecc, flash_list) = (facts.known_ecc_enabled(), facts.has_flash_page_list());
                populate_live_inforom(gpu_id, pci, &mut facts.props);
                assert_eq!(apply_live_inforom_retired_pages(node, gpu_id, ecc, pci, flash_list), Ok(()));
                node.classes.memory.retired_pages().to_vec()
            } else {
                std::vec::Vec::new()
            };
            fixture_mmio_disable();
            fixture_mmio_enable();
            fixture_mmio_set(0x9a_050c, 0);
            refresh_ecc_enabled(node.gpus.facts_mut(gpu_id).unwrap(), pci);
            let read_zero = node.gpus.facts(gpu_id).unwrap().ecc_enabled;
            assert_eq!(nv_rs_rmapi_gpu_remove(test_node.node, 0, 0x5d, 0), 0);
            legacy_ecc_checks.push((
                chip,
                gpu_id,
                [init_fail, init_pri, read_one, kept_ff, kept_bad, kept_null, kept_fail, read_zero],
                retired_after_fail,
            ));
        }
        fixture_prom_set(ptr::null(), 0);
        fixture_mmio_disable();
        fixture_pci_close(pci);
        for (chip, result) in chips {
            let expected = match chip {
                0x130..=0x140 => (0, [true, false, false]),
                _ => (0x56, [false; 3]),
            };
            assert_eq!(result, expected, "{chip:#x}");
        }
        assert_eq!(ecc_off, (0, [false, true, false]));
        for (name, result, status) in without_page {
            assert_eq!(result, (status, [false; 3]), "{name}");
        }
        assert_eq!(failed_read, (0x56, [false; 3]));
        for (chip, gpu_id, states, retired) in legacy_ecc_checks {
            assert_eq!(states, [false, false, true, true, true, true, true, false], "{chip:#x}");
            let expected = if chip == P40 { std::vec![(gpu_id, 0x27a4_dd000)] } else { std::vec![] };
            assert_eq!(retired, expected, "{chip:#x}");
        }
    }
}

/// The pages that `FB_GET_OFFLINED_PAGES` lists are the pages that the allocator excludes: a list
/// that the allocator refuses fails the activation and is not published. Once a list with pages is
/// in force, no later one is given to the allocator.
#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn retired_pages_that_the_allocator_refuses_are_not_published() {
    let _pool = lock_test_engine_pool();
    let test_node = test_rmapi_node();
    let gpu_id = add_test_gpu(test_node.node, 0x5d, 0x1b38, 0x1320_00a1);
    let apply = |count: usize, fails: bool| {
        // SAFETY: the test owns the node and, with the engine pool lock, the scan scratch. No
        // PCI handle is used without the GP100 fallback.
        unsafe {
            let scratch = &mut *ptr::addr_of_mut!(INFOROM_SCAN_SCRATCH);
            scratch.pbl = nv_rs_core::gpu::vbios_devinit::PblEntries::EMPTY;
            scratch.pbl.status = nv_rs_abi::NvStatus::OK;
            scratch.pbl.count = count;
            for index in 0..count {
                scratch.pbl.ecc_on[index] = 0x1000 + index as u32;
                scratch.pbl.ecc_off[index] = 0x2000 + index as u32;
            }
            let node = &mut *test_node.node;
            nv_rs_test_rmapi_alloc_fails(fails);
            let result =
                apply_live_inforom_retired_pages(node, gpu_id, Some(true), ptr::null_mut(), false);
            nv_rs_test_rmapi_alloc_fails(false);
            let listed = node.gpus.pbl_entries(gpu_id).map(|entries| entries.count);
            assert_eq!(node.gpus.pbl_status(gpu_id).0 == 0, result.is_ok());
            (result, listed)
        }
    };
    const MAX: usize = nv_rs_core::gpu::vbios_devinit::INFOROM_PBL_MAX_ENTRIES;

    assert_eq!(apply(2, true), (Err(nv_rs_core::rmapi::system::ENOMEM), None));
    assert_eq!(apply(0, false), (Ok(()), None));
    assert_eq!(apply(MAX, true), (Err(nv_rs_core::rmapi::system::ENOMEM), None));
    assert_eq!(apply(MAX, false), (Ok(()), Some(MAX)));
    assert_eq!(apply(2, true), (Ok(()), Some(MAX)));
    assert_eq!(apply(0, false), (Ok(()), Some(MAX)));
}

#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn unknown_ecc_mode_retries_once_and_excludes_both_pfns_up_to_128_pages() {
    use nv_rs_abi::NvStatus;
    const MAX: usize = nv_rs_core::gpu::vbios_devinit::INFOROM_PBL_MAX_ENTRIES;
    let _pool = lock_test_engine_pool();
    let test_node = test_rmapi_node();

    // 1) Retry behavior of `refresh_ecc_enabled_with` on first-read errors/PRI faults.
    for (seq, want_reads, want_mode) in [
        ([Ok(1u32), Ok(0)], 1, Some(true)),
        ([Err(NvStatus(0x40)), Ok(1)], 2, Some(true)),
        ([Ok(0xbadf_0001), Ok(0)], 2, Some(false)),
        ([Err(NvStatus(0x40)), Ok(u32::MAX)], 2, None),
    ] {
        let gpu_id = add_test_gpu(test_node.node, 0x5c, 0x1db5, 0x1400_00a1);
        // SAFETY: the test owns the node under the engine pool lock.
        unsafe {
            let facts = (*test_node.node).gpus.facts_mut(gpu_id).unwrap();
            assert_eq!(facts.known_ecc_enabled(), None);
            let mut reads = 0usize;
            refresh_ecc_enabled_with(facts, |off| {
                assert_eq!(off, 0x9a_050c);
                let out = seq[reads];
                reads += 1;
                out
            });
            assert_eq!((reads, facts.known_ecc_enabled()), (want_reads, want_mode), "{seq:x?}");
            assert_eq!(nv_rs_rmapi_gpu_remove(test_node.node, 0, 0x5c, 0), 0);
        }
    }

    // 2) Full 64-entry PBL with 128 distinct PFNs on unknown ECC mode excludes all 128 pages
    //    in both the client heap and the GV100 runtime VRAM window (`RetiredPages`).
    let gpu_id = add_test_gpu(test_node.node, 0x5c, 0x1db5, 0x1400_00a1);
    // SAFETY: the test owns the node and scan scratch under the engine pool lock; each mutable
    // borrow of `INFOROM_SCAN_SCRATCH` ends before calling `apply_live_inforom_retired_pages`.
    unsafe {
        {
            let pbl = &mut (*ptr::addr_of_mut!(INFOROM_SCAN_SCRATCH)).pbl;
            *pbl = nv_rs_core::gpu::vbios_devinit::PblEntries::EMPTY;
            pbl.status = NvStatus::OK;
            pbl.count = MAX;
            for index in 0..MAX {
                (pbl.ecc_on[index], pbl.ecc_off[index]) = (0x1000 + index as u32, 0x2000 + index as u32);
            }
        }
        let node = &mut *test_node.node;
        assert_eq!(
            apply_live_inforom_retired_pages(node, gpu_id, None, ptr::null_mut(), false),
            Ok(())
        );
        // The list that a client can ask for still has one row per entry.
        assert_eq!(node.gpus.pbl_status(gpu_id), NvStatus::OK);
        assert_eq!(node.gpus.pbl_entries(gpu_id).map(|entries| entries.count), Some(MAX));
        let list = node.classes.memory.retired_pages();
        assert_eq!(list.len(), MAX * 2);
        assert!(list.contains(&(gpu_id, 0x1000 << 12)));
        assert!(list.contains(&(gpu_id, 0x2000 << 12)));
        assert!(list.contains(&(gpu_id, (0x2000 + (MAX as u64 - 1)) << 12)));
        let mut window = nv_rs_core::mmu::vram::RetiredPages::EMPTY;
        window.load(gpu_id, list);
        let page65 = 0x2000u64 << 12;
        assert_eq!(window.block_below(page65 + 0x1000, 0x1000, 0x1000, 0), Some(page65 - 0x1000));
        let page128 = (0x2000 + (MAX as u64 - 1)) << 12;
        assert_eq!(window.block_below(page128 + 0x1000, 0x1000, 0x1000, 0), Some(0x1fff << 12));
        // Duplicate ECC-on/off PFNs deduplicate cleanly on a fresh GPU.
        assert_eq!(nv_rs_rmapi_gpu_remove(test_node.node, 0, 0x5c, 0), 0);
        let gpu2 = add_test_gpu(test_node.node, 0x5c, 0x1b38, 0x1320_00a1);
        {
            let pbl = &mut (*ptr::addr_of_mut!(INFOROM_SCAN_SCRATCH)).pbl;
            *pbl = nv_rs_core::gpu::vbios_devinit::PblEntries::EMPTY;
            (pbl.status, pbl.count) = (NvStatus::OK, 4);
            (pbl.ecc_on[0], pbl.ecc_off[0]) = (0x3000, 0x3000);
            (pbl.ecc_on[1], pbl.ecc_off[1]) = (0x3001, 0x3002);
            // One page twice, once the bits above the 28-bit PFN are masked off, and a repeated entry.
            (pbl.ecc_on[2], pbl.ecc_off[2]) = (0x1000_3003, 0x2000_3003);
            (pbl.ecc_on[3], pbl.ecc_off[3]) = (0x3001, 0x3002);
        }
        assert_eq!(
            apply_live_inforom_retired_pages(&mut *test_node.node, gpu2, None, ptr::null_mut(), false),
            Ok(())
        );
        assert_eq!(
            (*test_node.node).classes.memory.retired_pages(),
            [0x3000, 0x3001, 0x3003, 0x3002].map(|pfn: u64| (gpu2, pfn << 12))
        );
    }
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn check_pci_runtime_recovery(pci: *mut core::ffi::c_void) -> Result<(), i32> {
    crate::irq::retry_deferred_cold_irq_closes_for_pci(pci)?;
    let gpu_id = unsafe { nv_rs_pci_gpu_id(pci) };
    let generation = crate::gpu_registry::generation_for_pci(pci).unwrap_or(0);
    // SAFETY: the guard's lock serialises every use of the live engines and of the RMAPI node.
    let recovered = unsafe {
        let _node_guard = RmapiNodeLockGuard::acquire();
        prepare_runtime_start(
            RMAPI_NODE_PTR.as_mut(),
            &mut KernelOs,
            &mut *ptr::addr_of_mut!(LIVE_ENGINES),
            gpu_id,
            pci,
            generation,
        )?
    };
    if recovered {
        unsafe { crate::uvm_interface_ffi::reclaim_retired_engine_backings() };
        #[cfg(not(feature = "host"))]
        crate::uvm_interface_ffi::notify_backing_retirement();
    }
    Ok(())
}

/// [`check_runtime_recovery`], then drops the channels an earlier runtime of the GPU left waiting
/// for their stop. That runtime is retired by now and the next one starts with empty VRAM, so their
/// blocks must not come back to it as free.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn prepare_runtime_start(
    node: Option<&mut Node>,
    os: &mut dyn nv_rs_core::rmapi::memory::OsMemory,
    engines: &mut LiveEnginePool,
    gpu_id: u32,
    pci: *mut core::ffi::c_void,
    generation: u64,
) -> Result<bool, i32> {
    let recovered = check_runtime_recovery(engines, gpu_id, pci, generation)?;
    if let Some(node) = node
        && engines.by_gpu(gpu_id).is_none()
    {
        let classes = &mut node.classes;
        classes
            .channels
            .forget_retired(engines, &mut classes.memory, os, gpu_id);
        // A forgotten retirable channel can be the last hardware reference to a deferred
        // native space root of this GPU.
        classes.retry_pending_native_root_releases(engines);
    }
    Ok(recovered)
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn check_runtime_recovery(
    engines: &mut LiveEnginePool,
    gpu_id: u32,
    pci: *mut core::ffi::c_void,
    generation: u64,
) -> Result<bool, i32> {
    if !engines.has_retained_recovery(gpu_id) {
        return Ok(false);
    }
    if !engines.retry_retained_recovery(gpu_id, pci, generation) {
        return Err(-16);
    }
    Ok(true)
}

#[cfg(all(test, not(nv_rs_edu_guest)))]
mod recovery_tests {
    use super::{
        check_runtime_recovery, deactivate_runtime_gpu, live_stop_unconfirmed, LegacyActivationFailure,
        LiveEnginePool,
    };

    /// #2107: a TSG preempt that timed out is a channel stop (UVM then unmaps, the channel
    /// faults and RC stops it, as on master and in stock); only a failed access holds memory.
    #[test]
    fn a_preempt_timeout_is_a_stop_a_failed_access_is_not() {
        use nv_rs_abi::NvStatus;
        use nv_rs_core::rmapi::status;
        assert!(!live_stop_unconfirmed(status::OK));
        assert!(!live_stop_unconfirmed(NvStatus(0x65)));
        assert!(live_stop_unconfirmed(status::INVALID_STATE));
    }

    #[test]
    fn runtime_recovery_blocks_only_the_gpu_with_retained_state() {
        let mut engines = LiveEnginePool::new();
        let gpu = 7;

        let pci = core::ptr::null_mut();
        assert_eq!(check_runtime_recovery(&mut engines, gpu, pci, 0), Ok(false));
        engines.with_test_unmap_recovery(gpu, |engines| {
            assert_eq!(check_runtime_recovery(engines, gpu, pci, 0), Err(-16));
            assert_eq!(check_runtime_recovery(engines, gpu + 1, pci, 0), Ok(false));
        });
        assert_eq!(check_runtime_recovery(&mut engines, gpu, pci, 0), Ok(false));
    }

    #[cfg(feature = "host")]
    fn empty_bit_p_rom() -> ([u8; 0x300], [u32; 0xc0]) {
        let mut rom = [0u32; 0xc0];
        let mut hdr = [0u8; 0x300];
        nv_rs_core::le::idx::copy(&mut hdr[0x100..0x106], &[0xff, 0xb8, b'B', b'I', b'T', 0x00]);
        hdr[0x108] = 12;
        hdr[0x109] = 6;
        hdr[0x10a] = 1;
        nv_rs_core::le::idx::copy(&mut hdr[0x10c..0x112], &[b'P', 0x02, 0x4c, 0x00, 0x80, 0x01]);
        let mut csum = 0u8;
        for b in &hdr[0x100..0x10c] {
            csum = csum.wrapping_add(*b);
        }
        hdr[0x10b] = csum.wrapping_neg();
        for (i, w) in rom.iter_mut().enumerate() {
            *w = nv_rs_core::le::idx::u32(&hdr, i * 4);
        }
        (hdr, rom)
    }

    #[cfg(feature = "host")]
    #[test]
    fn vbios_thermal_device_slot_rejects_failed_reads_and_zero_gpu() {
        use super::{
            add_test_gpu, decode_vbios_thermal_device, nv_rs_rmapi_gpu_remove,
            publish_vbios_thermal_device, reset_vbios_thermal_device_slot_locked,
            test_after_next_node_lock, test_node_locks, test_rmapi_node, VBIOS_THERMAL_DEVICE,
            VBIOS_THERMAL_DEVICE_OWNER,
        };
        use nv_rs_core::rmapi::nvml_ctrl::VbiosThermalDevice;

        assert!(decode_vbios_thermal_device(|_| None).is_none());
        let node = test_rmapi_node();
        let raw = node.node;

        let (_hdr, rom) = empty_bit_p_rom();
        let rd_empty = |addr: u64| -> Option<u32> {
            let off = addr.checked_sub(0x0030_0000)? as usize;
            Some(rom.get(off / 4).copied().unwrap_or(0))
        };
        let storage = decode_vbios_thermal_device(rd_empty).expect("valid empty table");
        let decoded = unsafe { &*storage.pointer.cast::<VbiosThermalDevice>().as_ptr() };

        // gpu_id=0 and absent/removed GPUs never claim a slot; publication takes the node lock.
        let locks_before = test_node_locks();
        unsafe { publish_vbios_thermal_device(raw, 0, Some(decoded)) };
        assert_eq!(test_node_locks(), locks_before + 1);
        unsafe { publish_vbios_thermal_device(raw, 0x4242, Some(decoded)) };
        assert_eq!(test_node_locks(), locks_before + 2);
        unsafe {
            assert!(!(&*core::ptr::addr_of!(VBIOS_THERMAL_DEVICE_OWNER)).contains(&0x4242));
            let _ = &*core::ptr::addr_of!(VBIOS_THERMAL_DEVICE);
        }

        // Simulate concurrent removal during decode: `publish_vbios_thermal_device` takes the
        // node lock and observes the removed GPU is gone before claiming a slot.
        let race_id = add_test_gpu(raw, 40, 0x1bb3, 0x1340_00a1);
        static mut RACE_NODE: *mut super::Node = core::ptr::null_mut();
        unsafe { RACE_NODE = raw };
        test_after_next_node_lock(|| unsafe {
            let _ = (*RACE_NODE).gpus.remove(40u32 << 8);
        });
        unsafe { publish_vbios_thermal_device(raw, race_id, Some(decoded)) };
        unsafe {
            assert!(!(&*core::ptr::addr_of!(VBIOS_THERMAL_DEVICE_OWNER)).contains(&race_id));
        }

        // Fill all 32 slots, verify a 33rd GPU fails before slot release, then verify reuse via
        // `nv_rs_rmapi_gpu_remove` succeeds.
        let n = super::GP100_INFOROM_SLOTS as u8;
        for bus in 1..=n {
            let gid = add_test_gpu(raw, bus, 0x1bb3, 0x1340_00a1);
            unsafe { publish_vbios_thermal_device(raw, gid, Some(decoded)) };
            assert!(unsafe { (*raw).gpus.facts(gid) }
                .and_then(|f| f.vbios_thermal_device)
                .is_some());
        }
        assert_eq!(unsafe { (*raw).gpus.remove(1u32 << 8) }, Ok(()));
        let extra = add_test_gpu(raw, n + 1, 0x1bb3, 0x1340_00a1);
        unsafe { publish_vbios_thermal_device(raw, extra, Some(decoded)) };
        assert!(unsafe { (*raw).gpus.facts(extra) }
            .and_then(|f| f.vbios_thermal_device)
            .is_none());

        reset_vbios_thermal_device_slot_locked(1u32 << 8);
        unsafe { publish_vbios_thermal_device(raw, extra, Some(decoded)) };
        assert!(unsafe { (*raw).gpus.facts(extra) }
            .and_then(|f| f.vbios_thermal_device)
            .is_some());

        assert_eq!(unsafe { nv_rs_rmapi_gpu_remove(raw, 0, 2, 0) }, 0);
        unsafe {
            assert!(!(&*core::ptr::addr_of!(VBIOS_THERMAL_DEVICE_OWNER)).contains(&(2u32 << 8)));
        }
        let extra2 = add_test_gpu(raw, n + 2, 0x1bb3, 0x1340_00a1);
        unsafe { publish_vbios_thermal_device(raw, extra2, Some(decoded)) };
        assert!(unsafe { (*raw).gpus.facts(extra2) }
            .and_then(|f| f.vbios_thermal_device)
            .is_some());

        unsafe { publish_vbios_thermal_device(raw, extra2, None) };
        assert!(unsafe { (*raw).gpus.facts(extra2) }
            .and_then(|f| f.vbios_thermal_device)
            .is_none());

        for bus in 3..=n + 2 {
            assert_eq!(unsafe { nv_rs_rmapi_gpu_remove(raw, 0, bus, 0) }, 0);
        }
        unsafe {
            assert!((&*core::ptr::addr_of!(VBIOS_THERMAL_DEVICE_OWNER))
                .iter()
                .all(|&o| o == 0));
        }
    }

    #[cfg(feature = "host")]
    #[test]
    fn vbios_thermal_channel_slot_rejects_failed_reads_and_zero_gpu() {
        use super::{
            add_test_gpu, decode_vbios_thermal_channel, nv_rs_rmapi_gpu_remove,
            publish_vbios_thermal_channel, reset_vbios_thermal_channel_slot_locked,
            test_after_next_node_lock, test_node_locks, test_rmapi_node, VBIOS_THERMAL_CHANNEL,
        };
        use nv_rs_core::rmapi::nvml_ctrl::VbiosThermalChannel;

        assert!(decode_vbios_thermal_channel(|_| None).is_none());
        let node = test_rmapi_node();
        let raw = node.node;

        let (hdr, rom) = empty_bit_p_rom();
        let rd_empty = |addr: u64| -> Option<u32> {
            let off = addr.checked_sub(0x0030_0000)? as usize;
            Some(rom.get(off / 4).copied().unwrap_or(0))
        };
        let storage = decode_vbios_thermal_channel(rd_empty).expect("valid empty table");
        // SAFETY: test helper `storage` is initialized and exclusively owned.
        let decoded = unsafe { &*storage.pointer.cast::<VbiosThermalChannel>().as_ptr() };

        // gpu_id=0 and absent/removed GPUs never claim a slot; publication takes the node lock.
        let locks_before = test_node_locks();
        // SAFETY: test harness `raw` node pointer is valid and single-threaded under test lock.
        unsafe { publish_vbios_thermal_channel(raw, 0, Some(decoded), false) };
        assert_eq!(test_node_locks(), locks_before + 1);
        // SAFETY: `raw` is a valid test `Node` pointer.
        unsafe { publish_vbios_thermal_channel(raw, 0x4141, Some(decoded), false) };
        assert_eq!(test_node_locks(), locks_before + 2);
        assert!(!VBIOS_THERMAL_CHANNEL.contains_owner(0x4141));

        // Simulate concurrent removal during decode: `publish_vbios_thermal_channel` takes the
        // node lock and observes the removed GPU is gone before claiming a slot.
        let race_id = add_test_gpu(raw, 40, 0x1bb3, 0x1340_00a1);
        static mut RACE_NODE: *mut super::Node = core::ptr::null_mut();
        // SAFETY: single-threaded unit test stores `raw` before arming hook below.
        unsafe { RACE_NODE = raw };
        // SAFETY: hook runs while test holds exclusive access to `RACE_NODE`.
        test_after_next_node_lock(|| unsafe {
            let _ = (*RACE_NODE).gpus.remove(40u32 << 8);
        });
        // SAFETY: `raw` is a valid test `Node` pointer.
        unsafe { publish_vbios_thermal_channel(raw, race_id, Some(decoded), false) };
        assert!(!VBIOS_THERMAL_CHANNEL.contains_owner(race_id));

        // Fill all 32 slots, verify a 33rd GPU fails before slot release, then verify reuse via
        // `nv_rs_rmapi_gpu_remove` succeeds.
        let n = super::GP100_INFOROM_SLOTS as u8;
        for bus in 1..=n {
            let gid = add_test_gpu(raw, bus, 0x1bb3, 0x1340_00a1);
            // SAFETY: `raw` and `decoded` remain valid for the duration of this test.
            unsafe { publish_vbios_thermal_channel(raw, gid, Some(decoded), false) };
            // SAFETY: `raw` is a valid test `Node` pointer.
            assert!(unsafe { (*raw).gpus.facts(gid) }
                .and_then(|f| f.vbios_thermal_channel)
                .is_some());
        }
        // Remove bus 1 from `node.gpus` without releasing its thermal slot to test pool exhaustion.
        // SAFETY: `raw` is a valid test `Node` pointer.
        assert_eq!(unsafe { (*raw).gpus.remove(1u32 << 8) }, Ok(()));
        let extra = add_test_gpu(raw, n + 1, 0x1bb3, 0x1340_00a1);
        // SAFETY: `raw` is a valid test `Node` pointer.
        unsafe { publish_vbios_thermal_channel(raw, extra, Some(decoded), false) };
        // SAFETY: `raw` is a valid test `Node` pointer.
        assert!(unsafe { (*raw).gpus.facts(extra) }
            .and_then(|f| f.vbios_thermal_channel)
            .is_none());

        reset_vbios_thermal_channel_slot_locked(1u32 << 8);
        // Live table lookup must never re-acquire `nv_rs_rmapi_node_lock` (RM ioctl already holds it).
        let locks_before_read = test_node_locks();
        // SAFETY: `raw` is a valid test `Node` pointer.
        let bus2_ref = unsafe { (*raw).gpus.facts(2u32 << 8) }
            .and_then(|f| f.vbios_thermal_channel)
            .unwrap();
        bus2_ref.with_table(|ch| assert!(ch.is_some()));
        assert_eq!(test_node_locks(), locks_before_read);
        // SAFETY: `raw` is a valid test `Node` pointer.
        unsafe { publish_vbios_thermal_channel(raw, extra, Some(decoded), false) };
        // SAFETY: `raw` is a valid test `Node` pointer.
        assert!(unsafe { (*raw).gpus.facts(extra) }
            .and_then(|f| f.vbios_thermal_channel)
            .is_some());

        // Real `nv_rs_rmapi_gpu_remove` retires `GpuFacts` and frees the thermal slot.
        // SAFETY: `raw` is a valid test `Node` pointer and no other thread touches `raw`.
        assert_eq!(unsafe { nv_rs_rmapi_gpu_remove(raw, 0, 2, 0) }, 0);
        assert!(!VBIOS_THERMAL_CHANNEL.contains_owner(2u32 << 8));
        let extra2 = add_test_gpu(raw, n + 2, 0x1bb3, 0x1340_00a1);
        // SAFETY: `raw` is a valid test `Node` pointer.
        unsafe { publish_vbios_thermal_channel(raw, extra2, Some(decoded), false) };
        // SAFETY: `raw` is a valid test `Node` pointer.
        assert!(unsafe { (*raw).gpus.facts(extra2) }
            .and_then(|f| f.vbios_thermal_channel)
            .is_some());

        // Clearing (`None`, `fail_closed_on_none = false`) clears facts and frees its slot.
        // SAFETY: `raw` is a valid test `Node` pointer.
        unsafe { publish_vbios_thermal_channel(raw, extra2, None, false) };
        // SAFETY: `raw` is a valid test `Node` pointer.
        assert!(unsafe { (*raw).gpus.facts(extra2) }
            .and_then(|f| f.vbios_thermal_channel)
            .is_none());

        // Failed decode on non-GP100 legacy GPU (`fail_closed_on_none = true`) publishes EMPTY
        // instead of `None`, so GET_INFO does not advertise GV100 memory channel 28 and
        // GET_STATUS reports zero sampled temperatures.
        // SAFETY: `raw` is a valid test `Node` pointer.
        unsafe { publish_vbios_thermal_channel(raw, extra2, None, true) };
        // SAFETY: `raw` is a valid test `Node` pointer.
        let fail_closed_facts = unsafe { (*raw).gpus.facts_mut(extra2) }.unwrap();
        fail_closed_facts.temp_celsius = 45;
        let mut info_buf = [0u8; 1456];
        assert_eq!(
            nv_rs_core::rmapi::nvml_ctrl::thermal_channel_info_for_gpu(
                fail_closed_facts,
                &mut info_buf
            ),
            nv_rs_core::rmapi::status::OK
        );
        assert_eq!(nv_rs_core::le::idx::u32(&info_buf, 0x004), 0);
        let mut status_buf = [0u8; 1832];
        nv_rs_core::le::idx::put_u32(&mut status_buf, 4, 0x1000_0003);
        assert_eq!(
            nv_rs_core::rmapi::nvml_ctrl::thermal_channel_status_for_gpu(
                fail_closed_facts,
                &mut status_buf
            ),
            nv_rs_core::rmapi::status::OK
        );
        assert_eq!(nv_rs_core::le::idx::u32(&status_buf, 4), 0);

        for bus in 3..=n + 2 {
            // SAFETY: `raw` is a valid test `Node` pointer.
            assert_eq!(unsafe { nv_rs_rmapi_gpu_remove(raw, 0, bus, 0) }, 0);
        }
        assert!(VBIOS_THERMAL_CHANNEL.all_owners_empty());

        // Regression (`gpt-6.3-astra`): copied `VbiosTableRef::Live` handle read/formatted from
        // another thread during rapid publication of two distinct populated tables and reset stays
        // race-free without torn reads.
        let mut ch_a = nv_rs_core::rmapi::nvml_ctrl::VbiosThermalChannel::EMPTY;
        ch_a.channel_mask = 0x1;
        ch_a.entries[0].therm_dev_idx = 0;
        let mut ch_b = nv_rs_core::rmapi::nvml_ctrl::VbiosThermalChannel::EMPTY;
        ch_b.channel_mask = 0x3;
        ch_b.entries[0].therm_dev_idx = 1;
        ch_b.entries[1].therm_dev_idx = 2;

        let copy_gid = add_test_gpu(raw, 1, 0x1bb3, 0x1340_00a1);
        // SAFETY: `raw` is a valid test `Node` pointer.
        unsafe { publish_vbios_thermal_channel(raw, copy_gid, Some(&ch_a), true) };
        let read_live_gen = || -> u64 {
            // SAFETY: `raw` is a valid test `Node` pointer; acquire node lock for facts read.
            let _g = unsafe { super::RmapiNodeLockGuard::acquire() };
            // SAFETY: `raw` is a valid test `Node` pointer guarded by `_g`.
            match unsafe { (*raw).gpus.facts(copy_gid) }.and_then(|f| f.vbios_thermal_channel) {
                Some(nv_rs_core::rmapi::nvml_ctrl::VbiosTableRef::Live { generation, .. }) => {
                    generation
                }
                _ => 0,
            }
        };
        let live_copy =
            // SAFETY: `raw` is a valid test `Node` pointer.
            unsafe { (*raw).gpus.facts(copy_gid) }
                .and_then(|f| f.vbios_thermal_channel)
                .unwrap();
        let latest_gen = core::sync::atomic::AtomicU64::new(read_live_gen());
        let writes_started = core::sync::atomic::AtomicBool::new(false);
        let stop = core::sync::atomic::AtomicBool::new(false);
        let reader_iters = core::sync::atomic::AtomicUsize::new(0);
        let populated_during_writes = core::sync::atomic::AtomicUsize::new(0);
        struct StopOnDrop<'a>(&'a core::sync::atomic::AtomicBool);
        impl Drop for StopOnDrop<'_> {
            fn drop(&mut self) {
                self.0.store(true, core::sync::atomic::Ordering::Release);
            }
        }
        std::thread::scope(|s| {
            let reader = s.spawn(|| {
                while !stop.load(core::sync::atomic::Ordering::Acquire) {
                    live_copy.with_table(|ch| {
                        if let Some(c) = ch {
                            assert_eq!(c.channel_mask, 0x1);
                            assert_eq!(c.entries[0].therm_dev_idx, 0);
                        }
                    });
                    let current_gen = latest_gen.load(core::sync::atomic::Ordering::Acquire);
                    let fresh_live = nv_rs_core::rmapi::nvml_ctrl::VbiosTableRef::Live {
                        gpu_id: copy_gid,
                        generation: current_gen,
                        with_table: super::with_live_vbios_thermal_channel,
                    };
                    fresh_live.with_table(|ch| {
                        if let Some(c) = ch {
                            let is_a = c.channel_mask == 0x1 && c.entries[0].therm_dev_idx == 0;
                            let is_b = c.channel_mask == 0x3
                                && c.entries[0].therm_dev_idx == 1
                                && c.entries[1].therm_dev_idx == 2;
                            assert!(is_a || is_b, "unexpected thermal channel table: {c:?}");
                            if writes_started.load(core::sync::atomic::Ordering::Acquire) {
                                populated_during_writes
                                    .fetch_add(1, core::sync::atomic::Ordering::Release);
                            }
                        }
                    });
                    let _ = std::format!("{fresh_live:?}");
                    reader_iters.fetch_add(1, core::sync::atomic::Ordering::Release);
                }
            });
            let _stop_guard = StopOnDrop(&stop);
            let start = std::time::Instant::now();
            let timeout = std::time::Duration::from_secs(5);
            while reader_iters.load(core::sync::atomic::Ordering::Acquire) == 0 {
                assert!(
                    start.elapsed() < timeout,
                    "concurrent reader thread did not start within 5s"
                );
                std::thread::yield_now();
            }
            for _ in 0..64 {
                // SAFETY: `raw` is a valid test `Node` pointer.
                unsafe { publish_vbios_thermal_channel(raw, copy_gid, Some(&ch_b), true) };
                latest_gen.store(read_live_gen(), core::sync::atomic::Ordering::Release);
                writes_started.store(true, core::sync::atomic::Ordering::Release);
                // SAFETY: `raw` is a valid test `Node` pointer.
                unsafe { publish_vbios_thermal_channel(raw, copy_gid, Some(&ch_a), true) };
                latest_gen.store(read_live_gen(), core::sync::atomic::Ordering::Release);
                // SAFETY: `raw` is a valid test `Node` pointer.
                unsafe { publish_vbios_thermal_channel(raw, copy_gid, None, true) };
            }
            while populated_during_writes.load(core::sync::atomic::Ordering::Acquire) == 0 {
                assert!(
                    start.elapsed() < timeout,
                    "concurrent reader thread observed no populated table during publish/reset within 5s"
                );
                // SAFETY: `raw` is a valid test `Node` pointer.
                unsafe { publish_vbios_thermal_channel(raw, copy_gid, Some(&ch_b), true) };
                latest_gen.store(read_live_gen(), core::sync::atomic::Ordering::Release);
                std::thread::yield_now();
                // SAFETY: `raw` is a valid test `Node` pointer.
                unsafe { publish_vbios_thermal_channel(raw, copy_gid, None, true) };
                std::thread::yield_now();
            }
            assert!(populated_during_writes.load(core::sync::atomic::Ordering::Acquire) > 0);
            stop.store(true, core::sync::atomic::Ordering::Release);
            reader.join().unwrap();
        });
        // SAFETY: `raw` is a valid test `Node` pointer.
        assert_eq!(unsafe { nv_rs_rmapi_gpu_remove(raw, 0, 1, 0) }, 0);
        assert!(VBIOS_THERMAL_CHANNEL.all_owners_empty());

        // Regression (`gpt-6.3-astra`): removing GPU A and re-registering GPU B at the same
        // PCI address (reusing `gpu_id`) with distinct channel data must NOT let a copied handle
        // from GPU A observe GPU B's channel table.
        let gid_a = add_test_gpu(raw, 1, 0x1bb3, 0x1340_00a1);
        // SAFETY: `raw` is a valid test `Node` pointer.
        unsafe { publish_vbios_thermal_channel(raw, gid_a, Some(&ch_a), true) };
        let handle_a =
            // SAFETY: `raw` is a valid test `Node` pointer.
            unsafe { (*raw).gpus.facts(gid_a) }
                .and_then(|f| f.vbios_thermal_channel)
                .unwrap();
        handle_a.with_table(|ch| assert_eq!(ch.map(|c| c.channel_mask), Some(0x1)));
        // SAFETY: `raw` is a valid test `Node` pointer.
        assert_eq!(unsafe { nv_rs_rmapi_gpu_remove(raw, 0, 1, 0) }, 0);
        let gid_b = add_test_gpu(raw, 1, 0x1bb3, 0x1340_00a1);
        assert_eq!(gid_a, gid_b);
        // SAFETY: `raw` is a valid test `Node` pointer.
        unsafe { publish_vbios_thermal_channel(raw, gid_b, Some(&ch_b), true) };
        let handle_b =
            // SAFETY: `raw` is a valid test `Node` pointer.
            unsafe { (*raw).gpus.facts(gid_b) }
                .and_then(|f| f.vbios_thermal_channel)
                .unwrap();
        assert_ne!(handle_a, handle_b);
        handle_a.with_table(|ch| assert!(ch.is_none(), "stale handle resolved to rebound GPU"));
        handle_b.with_table(|ch| assert_eq!(ch.map(|c| c.channel_mask), Some(0x3)));
        // SAFETY: `raw` is a valid test `Node` pointer.
        assert_eq!(unsafe { nv_rs_rmapi_gpu_remove(raw, 0, 1, 0) }, 0);
        assert!(VBIOS_THERMAL_CHANNEL.all_owners_empty());

        // `select_vbios_thermal_pair` prefers a complete fallback pair when primary has only
        // a device table (malformed channel), and preserves device-only when neither is complete.
        let mut dev_only_rom = hdr;
        nv_rs_core::le::idx::put_u32(&mut dev_only_rom, 0x180 + 0x14, 0x0200);
        nv_rs_core::le::idx::copy(
            &mut dev_only_rom[0x200..0x208],
            &[0x10, 0x04, 0x04, 0x01, 0x01, 0x00, 0x00, 0x00],
        );
        // Malformed channel table at 0x240 (entry count 33 > 32).
        nv_rs_core::le::idx::put_u32(&mut dev_only_rom, 0x180 + 0x48, 0x0240);
        nv_rs_core::le::idx::copy(
            &mut dev_only_rom[0x240..0x249],
            &[0x10, 0x09, 0x05, 33, 0, 0xff, 0xff, 0xff, 0xff],
        );
        let mut complete_rom = dev_only_rom;
        nv_rs_core::le::idx::copy(
            &mut complete_rom[0x240..0x24e],
            &[
                0x10, 0x09, 0x05, 0x01, 0x00, 0xff, 0xff, 0xff, 0xff, 0x01, 0x00, 0x00, 0x00, 0x00,
            ],
        );
        let rd_bytes = |buf: &[u8]| {
            let mut words = [0u32; 0xc0];
            for (i, w) in words.iter_mut().enumerate() {
                *w = nv_rs_core::le::idx::u32(buf, i * 4);
            }
            move |addr: u64| -> Option<u32> {
                let off = addr.checked_sub(0x0030_0000)? as usize;
                Some(words.get(off / 4).copied().unwrap_or(0))
            }
        };
        let (sel_dev, sel_ch) = super::select_vbios_thermal_pair(
            rd_bytes(&dev_only_rom),
            rd_bytes(&complete_rom),
        );
        assert!(sel_dev.is_some() && sel_ch.is_some());
        let (only_dev, only_ch) = super::select_vbios_thermal_pair(
            rd_bytes(&dev_only_rom),
            |_| None,
        );
        assert!(only_dev.is_some() && only_ch.is_none());

        // Primary with valid device table and BIT perf slot 0x48 == 0 (empty channel table)
        // must not suppress a populated fallback channel table.
        let mut zero_ch_rom = dev_only_rom;
        nv_rs_core::le::idx::put_u32(&mut zero_ch_rom, 0x180 + 0x48, 0);
        let (fb_dev, fb_ch) = super::select_vbios_thermal_pair(
            rd_bytes(&zero_ch_rom),
            rd_bytes(&complete_rom),
        );
        assert!(fb_dev.is_some());
        assert!(
            fb_dev
                .as_ref()
                .zip(fb_ch.as_ref())
                // SAFETY: `select_vbios_thermal_pair` returns initialized thermal device/channel storage.
                .is_some_and(|(d, c)| unsafe { super::storage_has_coherent_thermal_pair(d, c) }),
            "raw == 0 primary channel slot must fall back to populated BAR0 PROM channel table"
        );
        let (zero_dev, zero_ch) = super::select_vbios_thermal_pair(
            rd_bytes(&zero_ch_rom),
            |_| None,
        );
        assert!(zero_dev.is_some() && zero_ch.is_none());

        // Primary with a decoded-but-empty device table (0 active devices) paired with a
        // populated channel table must not suppress a coherent fallback pair.
        let mut empty_dev_rom = complete_rom;
        nv_rs_core::le::idx::copy(
            &mut empty_dev_rom[0x200..0x208],
            &[0x10, 0x04, 0x04, 0x01, 0x00, 0x00, 0x00, 0x00],
        );
        let (coherent_dev, coherent_ch) = super::select_vbios_thermal_pair(
            rd_bytes(&empty_dev_rom),
            rd_bytes(&complete_rom),
        );
        assert!(
            coherent_dev
                .as_ref()
                .zip(coherent_ch.as_ref())
                // SAFETY: `select_vbios_thermal_pair` returns initialized thermal device/channel storage.
                .is_some_and(|(d, c)| unsafe { super::storage_has_coherent_thermal_pair(d, c) }),
            "empty primary thermal device table must fall back to coherent BAR0 PROM pair"
        );
        let (incoherent_dev, incoherent_ch) = super::select_vbios_thermal_pair(
            rd_bytes(&empty_dev_rom),
            |_| None,
        );
        assert!(incoherent_dev.is_some() && incoherent_ch.is_none());

        // Direct-PROM `decode_vbios_thermal_slots` must apply the same coherence guard,
        // dropping a populated channel table when the thermal device table is empty.
        let mut direct_dev = None;
        let mut direct_ch = None;
        let mut direct_ch_slot = Some(&mut direct_ch);
        super::decode_vbios_thermal_slots(
            &mut direct_dev,
            &mut direct_ch_slot,
            rd_bytes(&empty_dev_rom),
        );
        assert!(direct_dev.is_some() && direct_ch.is_none());

        // Mixed-validity channel table: device_mask = 0x1, channel 0 -> device 0 (valid),
        // channel 1 -> device 1 (absent). Must be treated as incoherent so GET_INFO cannot
        // advertise channel 1 while GET_STATUS drops it.
        let mut mixed_rom = complete_rom;
        // Channel table at 0x240 (hdr_sz=9, entry_sz=5, count=2): ch0 -> dev 0, ch1 -> dev 1.
        nv_rs_core::le::idx::copy(
            &mut mixed_rom[0x240..0x253],
            &[
                0x10, 0x09, 0x05, 0x02, 0x00, 0xff, 0xff, 0xff, 0xff, // hdr
                0x01, 0x00, 0x00, 0x00, 0x00, // ch0: GPU_AVG -> dev 0
                0x01, 0x01, 0x00, 0x00, 0x00, // ch1: GPU_AVG -> dev 1 (absent)
            ],
        );
        let (mixed_dev, mixed_ch) = super::select_vbios_thermal_pair(
            rd_bytes(&mixed_rom),
            |_| None,
        );
        assert!(
            mixed_dev.is_some() && mixed_ch.is_none(),
            "mixed-validity channel table (ch1 referencing absent dev1) must be rejected"
        );
        let (mixed_fb_dev, mixed_fb_ch) = super::select_vbios_thermal_pair(
            rd_bytes(&mixed_rom),
            rd_bytes(&complete_rom),
        );
        assert!(
            mixed_fb_dev
                .as_ref()
                .zip(mixed_fb_ch.as_ref())
                // SAFETY: `select_vbios_thermal_pair` returns initialized thermal device/channel storage.
                .is_some_and(|(d, c)| unsafe { super::storage_has_coherent_thermal_pair(d, c) }),
            "mixed-validity primary channel table must fall back to coherent BAR0 PROM pair"
        );
        let mut direct_mixed_dev = None;
        let mut direct_mixed_ch = None;
        let mut direct_mixed_ch_slot = Some(&mut direct_mixed_ch);
        super::decode_vbios_thermal_slots(
            &mut direct_mixed_dev,
            &mut direct_mixed_ch_slot,
            rd_bytes(&mixed_rom),
        );
        assert!(direct_mixed_dev.is_some() && direct_mixed_ch.is_none());

        // GP100 uses dedicated channel handlers and passes `thermal_channel = None` so a
        // device-only ACPI table is preserved even when PROM carries a different device table
        // plus channels.
        let mut prom_diff_dev_rom = complete_rom;
        // PROM device table has two active devices (dev0 + dev1 -> device_mask = 0x3).
        nv_rs_core::le::idx::copy(
            &mut prom_diff_dev_rom[0x200..0x20c],
            &[
                0x10, 0x04, 0x04, 0x02, // hdr: ver=0x10, hdr_sz=4, entry_sz=4, count=2
                0x01, 0x00, 0x00, 0x00, // dev0: GPU
                0x01, 0x00, 0x00, 0x00, // dev1: GPU
            ],
        );
        let gp100_dev = super::select_vbios_thermal_device_only(
            rd_bytes(&dev_only_rom),
            rd_bytes(&prom_diff_dev_rom),
        )
        .expect("GP100 device-only selection must decode ACPI device table");
        // SAFETY: `select_vbios_thermal_device_only` returns initialized `VbiosThermalDevice` storage.
        let gp100_dev_mask = unsafe {
            gp100_dev
                .pointer
                .cast::<nv_rs_core::rmapi::nvml_ctrl::VbiosThermalDevice>()
                .as_ref()
                .device_mask
        };
        assert_eq!(
            gp100_dev_mask, 0x1,
            "GP100 device-only selection must keep ACPI device_mask=0x1 rather than PROM device_mask=0x3"
        );
    }

    #[test]
    fn deactivate_runtime_combines_gsp_teardown_and_engine_retirement() {
        const GPU_GSP: u32 = 91;
        const GPU_ENG: u32 = 92;

        let _qguard = crate::gsp_quarantine::test_quarantine_lock();
        crate::gsp_bringup::reset_native_quarantine_for_test();
        let mut engines = LiveEnginePool::new();

        // Both native GSP and LIVE_ENGINES clean -> Ok/true.
        assert!(deactivate_runtime_gpu(GPU_GSP, &mut engines));

        // Persistent native GSP quarantine (even with no active session and no LIVE_ENGINES work)
        // must fail runtime deactivation.
        crate::gsp_bringup::mark_native_quarantine_for_test(GPU_GSP);
        assert!(!deactivate_runtime_gpu(GPU_GSP, &mut engines));
        assert!(deactivate_runtime_gpu(GPU_ENG, &mut engines));

        // Active engine recovery debt on GPU_ENG fails even when native GSP is clean,
        // and both paths are attempted without skipping either.
        engines.with_test_unmap_recovery(GPU_ENG, |engines| {
            assert!(!deactivate_runtime_gpu(GPU_ENG, engines));
        });
        crate::gsp_bringup::reset_native_quarantine_for_test();
    }

    /// A refused activation counts as retired only while no earlier session is left unconfirmed on
    /// that GPU: the caller resets PGRAPH on the strength of it.
    #[test]
    fn refused_legacy_activation_reports_an_unretired_engine() {
        const GPU: u32 = 93;
        const OTHER: u32 = 94;
        let profile = nv_rs_core::gpu::legacy_hal::chip::profile_for_chip(
            nv_rs_core::gpu::legacy_hal::chip::ChipId::Gm107,
        );
        let _qguard = crate::gsp_quarantine::test_quarantine_lock();
        crate::gsp_bringup::reset_native_quarantine_for_test();
        let mut engines = LiveEnginePool::new();
        assert_eq!(
            LegacyActivationFailure::from_engines(-28, &engines, GPU),
            LegacyActivationFailure {
                error: -28,
                retirement: Ok(()),
            }
        );
        engines.with_test_unmap_recovery(GPU, |engines| {
            // The earlier session's stop is not confirmed, so the pool refuses the next one.
            assert!(!deactivate_runtime_gpu(GPU, engines));
            let error = engines
                .activate_legacy(GPU, core::ptr::null_mut(), profile, 0, 8 << 30, false)
                .unwrap_err();
            assert_eq!(
                LegacyActivationFailure::from_engines(error, engines, GPU),
                LegacyActivationFailure {
                    error: -16,
                    retirement: Err(-16),
                }
            );
            // Another GPU's trouble is not this one's.
            assert_eq!(
                LegacyActivationFailure::from_engines(-28, engines, OTHER).retirement,
                Ok(())
            );
        });
        crate::gsp_bringup::reset_native_quarantine_for_test();
    }

    #[cfg(feature = "host")]
    #[test]
    fn vbios_thermal_policy_slot_not_claimed_on_decode_or_read_failure() {
        use super::{
            add_test_gpu, decode_vbios_thermal_policy, nv_rs_rmapi_gpu_remove,
            publish_vbios_thermal_policy, reset_vbios_thermal_policy_slot_locked,
            test_after_next_node_lock, test_node_locks, test_rmapi_node, VBIOS_THERMAL_POLICY,
        };
        use nv_rs_core::rmapi::nvml_ctrl::VbiosThermalPolicy;
        const PROM_BASE: u64 = 0x0030_0000;

        let mut rom = [0u8; 0x300];
        let bit_off = 0x100usize;
        rom[bit_off..bit_off + 6].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0x00]);
        rom[bit_off + 8] = 12;
        rom[bit_off + 9] = 6;
        rom[bit_off + 10] = 1;
        let mut sum = 0u8;
        for b in &rom[bit_off..bit_off + 12] {
            sum = sum.wrapping_add(*b);
        }
        rom[bit_off + 11] = 0u8.wrapping_sub(sum);
        let tok_off = bit_off + 12;
        rom[tok_off] = 0x50;
        rom[tok_off + 1] = 2;
        rom[tok_off + 2..tok_off + 4].copy_from_slice(&0x58u16.to_le_bytes());
        rom[tok_off + 4..tok_off + 6].copy_from_slice(&0x0200u16.to_le_bytes());

        let rd_rom = |off: u64| -> Option<u32> {
            let idx = usize::try_from(off.checked_sub(PROM_BASE)?).ok()?;
            let bytes = rom.get(idx..idx + 4)?;
            Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
        };

        VBIOS_THERMAL_POLICY.clear_all(nv_rs_core::rmapi::nvml_ctrl::reset_vbios_thermal_policy);

        // Failed decodes must not produce scratch or claim any owner slot.
        assert!(decode_vbios_thermal_policy(|_| None).is_none());
        let slot50_addr = PROM_BASE + 0x250;
        assert!(decode_vbios_thermal_policy(|addr| {
            if addr == slot50_addr {
                None
            } else {
                rd_rom(addr)
            }
        })
        .is_none());

        // Genuine zero at BIT 'P' + 0x50 decodes as EMPTY.
        let storage = decode_vbios_thermal_policy(rd_rom).expect("valid empty slot");
        let empty = storage.as_ref();
        assert_eq!(*empty, VbiosThermalPolicy::EMPTY);

        let node = test_rmapi_node();
        let raw = node.node;

        // gpu_id=0 and absent/removed GPUs never claim a slot; publication takes the node lock.
        let locks_before = test_node_locks();
        // SAFETY: `raw` is a valid test `Node` pointer.
        unsafe { publish_vbios_thermal_policy(raw, 0, Some(empty)) };
        assert_eq!(test_node_locks(), locks_before + 1);
        // SAFETY: `raw` is a valid test `Node` pointer.
        unsafe { publish_vbios_thermal_policy(raw, 50, Some(empty)) };
        assert_eq!(test_node_locks(), locks_before + 2);
        assert!(!VBIOS_THERMAL_POLICY.contains_owner(50));

        let race_id = add_test_gpu(raw, 40, 0x1bb3, 0x1340_00a1);
        static mut RACE_NODE: *mut super::Node = core::ptr::null_mut();
        // SAFETY: single-threaded unit test stores `raw` before arming hook below.
        unsafe { RACE_NODE = raw };
        // SAFETY: hook runs while test holds exclusive access to `RACE_NODE`.
        test_after_next_node_lock(|| unsafe {
            let _ = (*RACE_NODE).gpus.remove(40u32 << 8);
        });
        // SAFETY: `raw` is a valid test `Node` pointer.
        unsafe { publish_vbios_thermal_policy(raw, race_id, Some(empty)) };
        assert!(!VBIOS_THERMAL_POLICY.contains_owner(race_id));

        // Fill all 32 slots, verify 33rd fails before slot release, verify copied `GpuFacts`
        // remains sound across republish/reset, and verify reuse via `nv_rs_rmapi_gpu_remove`.
        let n = super::GP100_INFOROM_SLOTS as u8;
        for bus in 1..=n {
            let gid = add_test_gpu(raw, bus, 0x1bb3, 0x1340_00a1);
            // SAFETY: `raw` is a valid test `Node` pointer.
            unsafe { publish_vbios_thermal_policy(raw, gid, Some(empty)) };
            // SAFETY: `raw` is a valid test `Node` pointer.
            assert!(unsafe { (*raw).gpus.facts(gid) }
                .and_then(|f| f.vbios_thermal_policy)
                .is_some());
        }
        // SAFETY: `raw` is a valid test `Node` pointer.
        let stale_facts_copy = *unsafe { (*raw).gpus.facts(1u32 << 8) }.unwrap();
        // SAFETY: `raw` is a valid test `Node` pointer.
        assert_eq!(unsafe { (*raw).gpus.remove(1u32 << 8) }, Ok(()));
        let extra = add_test_gpu(raw, n + 1, 0x1bb3, 0x1340_00a1);
        // SAFETY: `raw` is a valid test `Node` pointer.
        unsafe { publish_vbios_thermal_policy(raw, extra, Some(empty)) };
        // SAFETY: `raw` is a valid test `Node` pointer.
        assert!(unsafe { (*raw).gpus.facts(extra) }
            .and_then(|f| f.vbios_thermal_policy)
            .is_none());

        reset_vbios_thermal_policy_slot_locked(1u32 << 8);
        // Live table lookup must never re-acquire `nv_rs_rmapi_node_lock` (RM ioctl already holds it),
        // and copied `GpuFacts` from retired GPU 1 must observe `None` rather than aliasing slot 0.
        let locks_before_read = test_node_locks();
        stale_facts_copy
            .vbios_thermal_policy
            .unwrap()
            .with_table(|tp| assert!(tp.is_none()));
        // SAFETY: `raw` is a valid test `Node` pointer.
        unsafe { (*raw).gpus.facts(2u32 << 8) }
            .and_then(|f| f.vbios_thermal_policy)
            .unwrap()
            .with_table(|tp| assert!(tp.is_some()));
        assert_eq!(test_node_locks(), locks_before_read);
        // SAFETY: `raw` is a valid test `Node` pointer.
        unsafe { publish_vbios_thermal_policy(raw, extra, Some(empty)) };
        // SAFETY: `raw` is a valid test `Node` pointer.
        assert!(unsafe { (*raw).gpus.facts(extra) }
            .and_then(|f| f.vbios_thermal_policy)
            .is_some());

        // SAFETY: `raw` is a valid test `Node` pointer.
        assert_eq!(unsafe { nv_rs_rmapi_gpu_remove(raw, 0, 2, 0) }, 0);
        assert!(!VBIOS_THERMAL_POLICY.contains_owner(2u32 << 8));
        let extra2 = add_test_gpu(raw, n + 2, 0x1bb3, 0x1340_00a1);
        // SAFETY: `raw` is a valid test `Node` pointer.
        unsafe { publish_vbios_thermal_policy(raw, extra2, Some(empty)) };
        // SAFETY: `raw` is a valid test `Node` pointer.
        assert!(unsafe { (*raw).gpus.facts(extra2) }
            .and_then(|f| f.vbios_thermal_policy)
            .is_some());

        // SAFETY: `raw` is a valid test `Node` pointer.
        unsafe { publish_vbios_thermal_policy(raw, extra2, None) };
        // SAFETY: `raw` is a valid test `Node` pointer.
        assert!(unsafe { (*raw).gpus.facts(extra2) }
            .and_then(|f| f.vbios_thermal_policy)
            .is_none());

        for bus in 3..=n + 2 {
            // SAFETY: `raw` is a valid test `Node` pointer.
            assert_eq!(unsafe { nv_rs_rmapi_gpu_remove(raw, 0, bus, 0) }, 0);
        }
        assert!(VBIOS_THERMAL_POLICY.all_owners_empty());

        // Regression (`gpt-6.3-astra`):
        // 1) A copied `VbiosTableRef::Live` handle read/formatted concurrently from another thread
        //    during rapid publication and reset stays race-free.
        let copy_gid = add_test_gpu(raw, 1, 0x1bb3, 0x1340_00a1);
        // SAFETY: `raw` is a valid test `Node` pointer.
        unsafe { publish_vbios_thermal_policy(raw, copy_gid, Some(empty)) };
        let live_copy =
            // SAFETY: `raw` is a valid test `Node` pointer.
            unsafe { (*raw).gpus.facts(copy_gid) }
                .and_then(|f| f.vbios_thermal_policy)
                .unwrap();
        let stop = core::sync::atomic::AtomicBool::new(false);
        let reader_iters = core::sync::atomic::AtomicUsize::new(0);
        struct StopOnDrop<'a>(&'a core::sync::atomic::AtomicBool);
        impl Drop for StopOnDrop<'_> {
            fn drop(&mut self) {
                self.0.store(true, core::sync::atomic::Ordering::Release);
            }
        }
        std::thread::scope(|s| {
            let reader = s.spawn(|| {
                while !stop.load(core::sync::atomic::Ordering::Acquire) {
                    live_copy.with_table(|tp| {
                        if let Some(t) = tp {
                            assert_eq!(t.policy_mask, 0);
                        }
                    });
                    let _ = std::format!("{live_copy:?}");
                    reader_iters.fetch_add(1, core::sync::atomic::Ordering::Release);
                }
            });
            let _stop_guard = StopOnDrop(&stop);
            let start = std::time::Instant::now();
            let timeout = std::time::Duration::from_secs(5);
            while reader_iters.load(core::sync::atomic::Ordering::Acquire) == 0 {
                assert!(
                    start.elapsed() < timeout,
                    "concurrent reader thread did not start within 5s"
                );
                std::thread::yield_now();
            }
            let iters_before_writes = reader_iters.load(core::sync::atomic::Ordering::Acquire);
            for _ in 0..64 {
                // SAFETY: `raw` is a valid test `Node` pointer.
                unsafe {
                    publish_vbios_thermal_policy(raw, copy_gid, Some(empty));
                    publish_vbios_thermal_policy(raw, copy_gid, None);
                }
            }
            while reader_iters.load(core::sync::atomic::Ordering::Acquire) == iters_before_writes {
                assert!(
                    start.elapsed() < timeout,
                    "concurrent reader thread made no progress during publish/reset within 5s"
                );
                // SAFETY: `raw` is a valid test `Node` pointer.
                unsafe {
                    publish_vbios_thermal_policy(raw, copy_gid, Some(empty));
                    publish_vbios_thermal_policy(raw, copy_gid, None);
                }
                std::thread::yield_now();
            }
            let iters_before_stop = reader_iters.load(core::sync::atomic::Ordering::Acquire);
            assert!(iters_before_stop > iters_before_writes);
            stop.store(true, core::sync::atomic::Ordering::Release);
            reader.join().unwrap();
        });
        // SAFETY: `raw` is a valid test `Node` pointer.
        assert_eq!(unsafe { nv_rs_rmapi_gpu_remove(raw, 0, 1, 0) }, 0);
        assert!(VBIOS_THERMAL_POLICY.all_owners_empty());

        // Regression (`gpt-6.3-astra`): removing GPU A and re-registering GPU B at the same
        // PCI address (reusing `gpu_id`) with distinct policy data must NOT let a copied handle
        // from GPU A observe GPU B's policy.
        let mut policy_a = nv_rs_core::rmapi::nvml_ctrl::VbiosThermalPolicy::EMPTY;
        policy_a.policy_mask = 0x1;
        policy_a.therm_channel_mask = 0x1;
        let mut policy_b = nv_rs_core::rmapi::nvml_ctrl::VbiosThermalPolicy::EMPTY;
        policy_b.policy_mask = 0x3;
        policy_b.therm_channel_mask = 0x3;
        let gid_a = add_test_gpu(raw, 1, 0x1bb3, 0x1340_00a1);
        // SAFETY: `raw` is a valid test `Node` pointer.
        unsafe { publish_vbios_thermal_policy(raw, gid_a, Some(&policy_a)) };
        let handle_a =
            // SAFETY: `raw` is a valid test `Node` pointer.
            unsafe { (*raw).gpus.facts(gid_a) }
                .and_then(|f| f.vbios_thermal_policy)
                .unwrap();
        handle_a.with_table(|tp| assert_eq!(tp.map(|t| t.policy_mask), Some(0x1)));
        // SAFETY: `raw` is a valid test `Node` pointer.
        assert_eq!(unsafe { nv_rs_rmapi_gpu_remove(raw, 0, 1, 0) }, 0);
        let gid_b = add_test_gpu(raw, 1, 0x1bb3, 0x1340_00a1);
        assert_eq!(gid_a, gid_b);
        // SAFETY: `raw` is a valid test `Node` pointer.
        unsafe { publish_vbios_thermal_policy(raw, gid_b, Some(&policy_b)) };
        let handle_b =
            // SAFETY: `raw` is a valid test `Node` pointer.
            unsafe { (*raw).gpus.facts(gid_b) }
                .and_then(|f| f.vbios_thermal_policy)
                .unwrap();
        assert_ne!(handle_a, handle_b);
        handle_a.with_table(|tp| assert!(tp.is_none(), "stale handle resolved to rebound GPU"));
        handle_b.with_table(|tp| assert_eq!(tp.map(|t| t.policy_mask), Some(0x3)));
        // SAFETY: `raw` is a valid test `Node` pointer.
        assert_eq!(unsafe { nv_rs_rmapi_gpu_remove(raw, 0, 1, 0) }, 0);
        assert!(VBIOS_THERMAL_POLICY.all_owners_empty());

        // 2) Pre-existing `acpi_cache` read failure from an unrelated reader must NOT discard a
        //    subsequent clean `decode_vbios_thermal_policy` via `read32_checked`.
        let mut acpi_page = [0u8; 4096];
        let mut acpi_cache = nv_rs_core::rmapi::nvml_ctrl::CachedPromPage::new(&mut acpi_page);
        assert_eq!(acpi_cache.read32(PROM_BASE + 0x1000, |_, _| false), 0);
        let decoded_after_stale_err = decode_vbios_thermal_policy(|addr| {
            acpi_cache.read32_checked(addr, |pg, dst| {
                if pg == 0 {
                    dst[..rom.len()].copy_from_slice(&rom);
                    true
                } else {
                    false
                }
            })
        });
        assert!(decoded_after_stale_err.is_some());
        assert!(acpi_cache.take_read_failure());
        // Draining `clear_failed_page` after a failed checked decode isolates subsequent readers
        // (such as Factory OC) even if they access the same 4 KiB ACPI `_ROM` page.
        assert!(!acpi_cache.take_read_failure());
        assert!(acpi_cache
            .read32_checked(PROM_BASE + 0x1000, |_, _| false)
            .is_none());
        acpi_cache.clear_failed_page();
        assert_eq!(
            acpi_cache.read32(PROM_BASE + 0x1000, |pg, dst| {
                if pg == 0x1000 {
                    dst[..4].copy_from_slice(&0x1234_5678u32.to_le_bytes());
                    true
                } else {
                    false
                }
            }),
            0x1234_5678
        );
        assert!(!acpi_cache.take_read_failure());

        // 3) Clearing failed-page state before `decode_vbios_thermal_policy` also allows a
        //    thermal-policy table placed on the previously failed 4 KiB page (0x2000) to decode.
        let mut rom_page2 = [0u8; 4096];
        rom_page2[..rom.len()].copy_from_slice(&rom);
        assert!(acpi_cache
            .read32_checked(PROM_BASE + 0x2000, |_, _| false)
            .is_none());
        assert!(acpi_cache.take_read_failure());
        acpi_cache.clear_failed_page();
        let decoded_same_failed_page = decode_vbios_thermal_policy(|addr| {
            acpi_cache.read32_checked(addr + 0x2000, |pg, dst| {
                if pg == 0x2000 {
                    dst.copy_from_slice(&rom_page2);
                    true
                } else {
                    false
                }
            })
        });
        assert!(decoded_same_failed_page.is_some());
        assert!(!acpi_cache.take_read_failure());
    }
}

/// # Safety
/// `pci` is a live PCI handle. Caller holds the RM API lock and may take the node lock.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn activate_runtime(
    pci: *mut core::ffi::c_void,
    main_ctx_size: u64,
    bar1_base: u64,
    bar1_bytes: u64,
    use_dynamic_bar1: bool,
    vram_usable: u64,
    nvlink_ready: bool,
    golden: &nv_rs_core::gpu::gr_golden::GoldenRegions<'_>,
    bar2_plan: &nv_rs_core::mmu::bar2_setup::Plan,
) -> Result<(), i32> {
    // SAFETY: Caller holds the RM API lock, which keeps the node and PCI registration live.
    // The guard serializes node and engine access and is dropped before BAR1 publication.
    unsafe {
        let node_guard = RmapiNodeLockGuard::acquire();
        let node_ptr = RMAPI_NODE_PTR;
        if node_ptr.is_null() {
            return Err(-19);
        }
        let node = &mut *node_ptr;
        let gpu_id = nv_rs_pci_gpu_id(pci);
        if gpu_id == u32::MAX {
            return Err(-19);
        }
        let clamped_vram = nv_rs_core::mmu::vram::clamp_vram_bytes(
            vram_usable,
            crate::adapter_start::effective_vram_limit_mb(pci),
        );
        apply_gv100_retired_pages(node, gpu_id, pci)?;
        let engines = &mut *ptr::addr_of_mut!(LIVE_ENGINES);
        engines.activate(
            gpu_id,
            pci,
            main_ctx_size,
            bar1_base,
            bar1_bytes,
            use_dynamic_bar1,
            clamped_vram,
            golden,
            bar2_plan,
            node.classes.memory.retired_pages(),
            &node.classes.channels,
        )?;
        let (_, vram_floor, video_last) = crate::rmapi_engine::gv100_vram_window_live(clamped_vram);
        // The RM user heap stops below the UVM bridge's PMA window, if the window is on.
        let (video_last, pma_base, pma_limit) = nv_rs_core::mmu::vram::uvm_pma_layout(
            nv_rs_uvm_pma_window_enabled(),
            vram_floor,
            video_last,
        );
        if let Some(facts) = node.gpus.facts_mut(gpu_id) {
            facts.vram_total_bytes = clamped_vram;
            facts.video = Some(nv_rs_core::rmapi::memory::VideoRegion {
                base: 0,
                last: video_last,
            });
        }
        let dynamic_bar1 = bar1_dynamic_active_in(engines, gpu_id);
        let static_end = if dynamic_bar1 {
            bar1_static_prefix_end(gpu_id)
        } else {
            bar1_bytes
        };
        drop(node_guard);
        if dynamic_bar1 {
            mark_dyn_bar1_ready(gpu_id, static_end);
        } else if static_end != 0 {
            mark_bar1_static_ready(gpu_id, static_end);
        }
        finish_runtime_activation(
            node_ptr,
            pci,
            gpu_id,
            clamped_vram,
            (pma_base, pma_limit),
            nvlink_ready,
        )
    }
}

/// Whether the module was loaded with `disable_ecc=1`.
fn ecc_report_disabled() -> bool {
    // SAFETY: it takes no argument and only reads a module parameter that is fixed at load.
    unsafe { nv_rs_disable_ecc() }
}

/// Caller holds the RM API lock and passes the live node and PCI handle.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
unsafe fn finish_runtime_activation(
    node_ptr: *mut Node,
    pci: *mut core::ffi::c_void,
    gpu_id: u32,
    clamped_vram: u64,
    pma_window: (u64, u64),
    nvlink_ready: bool,
) -> Result<(), i32> {
    // SAFETY: The RM API lock keeps node_ptr and pci live. The node guard serializes access to
    // the node, engines, CE state and InfoROM scratch until they are no longer borrowed.
    unsafe {
        let node_guard = RmapiNodeLockGuard::acquire();
        let node = &mut *node_ptr;
        if nvlink_ready {
            let engines = &mut *ptr::addr_of_mut!(LIVE_ENGINES);
            engines.set_nvlink_ready_and_train(gpu_id, &node.classes.channels);
            engines.for_each_nvlink_state(|gid, mask, links, ce_words| {
                if let Some(f) = node.gpus.facts_mut(gid) {
                    f.active_nvlink_mask = mask;
                    for (i, link) in links.iter().enumerate() {
                        f.nvlink_links[i] = *link;
                    }
                    // Restrict dynamic PCE2LCE register refreshes to Volta (GV100, arch 0x140)
                    // so legacy GPUs (such as P100 PCIe) retain their board-specific CE maps.
                    if f.arch()[0] == 0x140 {
                        if let Some((mapping, words)) = ce_words.and_then(|words| {
                            nv_rs_core::rmapi::providers::kernel_ce::CeMapping::from_registers_for_arch(
                                f.arch(),
                                &words,
                            )
                            .map(|mapping| (mapping, words))
                        }) {
                            f.publish_ce(mapping, &words);
                        } else {
                            // Post-switch snapshot failed: invalidate any stale pre-switch mapping
                            // and block topology-dependent CE queries / copy-class admission until
                            // a subsequent on-demand refresh publishes a verified mapping.
                            f.ce = nv_rs_core::rmapi::gpu::CeState::Invalidated;
                        }
                    }
                }
            });
            ANY_CE_INVALIDATED =
                node.gpus.any_ce_invalidated() || engines.any_ce_topology_pending();
        } else if node.gpus.invalidate_gv100_ce_from_earlier_runtime(gpu_id) {
            // Reactivated without `nvlink_ready`: a GV100 map published by an earlier runtime,
            // or one parked while `Invalidated`, is re-read from the live CE registers now that
            // the engine is active again; a failed read keeps it `Invalidated` (#500).
            refresh_invalidated_ce_states(node);
        }
        let mut bios = None;
        let mut thermal_policy = None;
        let mut vbios_power_limits: Option<nv_rs_core::rmapi::nvml_ctrl::PwrLimits> = None;
        let mut gv100_reg: Option<([u8; 16], u32)> = None;
        let function = gp100_inforom_pci_function(node, gpu_id);
        if let Some(f) = node.gpus.facts_mut(gpu_id) {
            f.gv100_gr_static_info_loaded =
                (&*ptr::addr_of!(LIVE_ENGINES)).by_gpu(gpu_id).is_some();
            let rd = |off: u64| -> u32 {
                let mut v = 0u32;
                let _ = nv_rs_pci_read32(pci, off, &mut v);
                v
            };
            let try_rd = |off: u64| -> Option<u32> {
                let mut v = 0u32;
                if nv_rs_pci_read32(pci, off, &mut v) != 0 {
                    return None;
                }
                Some(v)
            };
            let uuid =
                nv_rs_core::rmapi::gpu::try_compute_gpu_uuid_from_fuses(try_rd).unwrap_or(f.uuid);
            f.uuid = uuid;
            refresh_live_pdi_from_fuses(f, &try_rd);
            refresh_live_fb_geometry(f, &try_rd);
            let gen_id = crate::gpu_registry::generation_for_pci(pci).unwrap_or(0);
            set_live_ecc_expected_mask(gpu_id, gen_id, f.known_live_ecc_subp_mask());
            f.l2_layout = nv_rs_core::rmapi::l2_layout::L2Layout::read(f.arch()[0], try_rd);
            let policy_slot = f.is_gv100().then_some(&mut thermal_policy);
            let (vbios, power_limits) =
                read_vbios_facts(pci, f, rd, try_rd, true, None, policy_slot, None);
            bios = vbios;
            vbios_power_limits = power_limits;
            f.thermal_event_regs =
                nv_rs_core::rmapi::nvml_ctrl::ThermalEventRegs::read_with(try_rd);
            refresh_live_pcie_link_caps(f, pci);
            refresh_flash_inforom(f, gpu_id, function, try_rd);
            inforom::activate_tesla_clocks(f, gpu_id, function, try_rd);
            refresh_ecc_modes(f, ecc_report_disabled(), try_rd);
            // GR is loaded by now, so its FECS register can be read (plain read, no retry).
            // `disable_ecc=1` leaves the units unknown: stored bit 0 of `0x9a050c` decides (stock divergence SD-113).
            if f.is_gv100() {
                f.gv100_ecc_units = nv_rs_core::rmapi::nvml_ctrl::read_gv100_ecc_units(
                    ecc_report_disabled(),
                    try_rd,
                );
            }
            gv100_reg = Some((uuid, f.pci_device_id));
        }
        let registration = gv100_reg
            .map(|(uuid, pci_device_id)| {
                let (fault_ring_cpu, fault_ring_size) = (*ptr::addr_of!(LIVE_ENGINES))
                    .by_gpu(gpu_id)
                    .map_or((0usize, 0u32), |e| {
                        (e.fault_ring_cpu as usize, e.fault_ring_entries * 32)
                    });
                (uuid, pci_device_id, fault_ring_cpu, fault_ring_size)
            });
        if let Some(log) = node.gpus.clock_log_mut(gpu_id) {
            log.clear();
        }
        if let Some(log) = node.gpus.power_log_mut(gpu_id) {
            log.clear();
        }
        if let Some(log) = node.gpus.util_log_mut(gpu_id) {
            log.clear();
        }
        if let Some(facts) = node.gpus.facts_mut(gpu_id) {
            activate_live_fan_slot_locked(facts, gpu_id);
            // InfoROM retired-page installation is activation's last fallible step, so the
            // runtime will start from here: publish the VBIOS power-policy envelope only now.
            // A failed activation must not leave a changed power-limit slot or hwmon cap.
            // The write goes through the node's own borrow, so it stays inside the node lock
            // that serialises the procfs readers of these facts.
            let limits = runtime_power_limits(gpu_id, vbios_power_limits);
            apply_vbios_power_limits(facts, gpu_id, limits);
        }
        drop(node_guard);
        if let Some((uuid, pci_device_id, fault_ring_cpu, fault_ring_size)) = registration {
            let (pdev_cookie, bar0_vaddr) = pci_dev_and_bar0_vaddr(pci);
            crate::uvm_interface_ffi::register_live_gv100(
                gpu_id,
                uuid,
                pci_device_id,
                clamped_vram,
                pdev_cookie,
                bar0_vaddr,
                fault_ring_cpu,
                fault_ring_size,
                pma_window,
            );
            crate::modeset_ffi::register_live_gpu(gpu_id);
        }
        publish_bios_version(node_ptr, gpu_id, bios);
        if let Some(policy) = thermal_policy.as_ref() {
            publish_vbios_thermal_policy(node_ptr, gpu_id, Some(policy.as_ref()));
        }
        flush_gpu_cache(node_ptr, gpu_id);
    }
    Ok(())
}

/// Flushes cached RM responses after publication. Caller holds the RM API lock and passes the live node.
#[cfg(not(nv_rs_edu_guest))]
unsafe fn flush_gpu_cache(node: *mut Node, gpu_id: u32) {
    // SAFETY: Caller holds the RM API lock and has released the node lock. Acquiring it again
    // makes the mutable borrow of the live node exclusive.
    unsafe {
        let _node_guard = RmapiNodeLockGuard::acquire();
        let node = &mut *node;
        if let Some(instance) = node.gpus.instance_of(gpu_id) {
            node.cache.flush(instance as u8);
        }
    }
}

/// Reads VBIOS PROM facts into `facts`: BIOS version, P0 clocks, perf test spec, ECC gate,
/// factory OC, voltage/PWM table, `PWR_POLICY` limits, INA3221 configuration, chip SKU and the
/// auto boost flag.
/// Reads the chip's PROM first, then the ACPI `_ROM` fallback, and returns the BIOS version
/// tuple for `publish_bios_version` plus the `PWR_POLICY` limits for
/// [`apply_vbios_power_limits`]. The read does not change `facts.vbios_pwr_limits`, the
/// per-GPU power-limit slot or the published power cap: the caller publishes the limits, so
/// the runtime path does it only after activation has passed its last fallible step.
/// Both the GSP runtime and the pre-GSP legacy runtime call this so a GSP board carries the
/// same VBIOS-derived limits and board facts as a legacy one.
///
/// `perf_spec_without_bios_version` keeps the runtime path's unconditional PROM perf-test
/// spec read when the PROM has no readable `B` version token; the legacy path keeps its
/// version gate. When `thermal_policy` carries a slot, the VBIOS thermal policy is decoded
/// into it at the same points the inline legacy reads did, and `facts` keeps an earlier one until
/// the caller publishes. The runtime path does that for GV100 only, and only if one was read.
/// Fallback read of `vbios_nvenc_flags` from the ACPI `_ROM` image when BAR0 PROM
/// reading failed (including when the BAR0 BIOS version succeeded and skipped the
/// earlier ACPI fallback block).
///
/// # Safety
/// `pci` must be either null or the live owned PCI token for the activating GPU.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
unsafe fn read_acpi_nvenc_flags(
    pci: *mut core::ffi::c_void,
    facts: &mut nv_rs_core::rmapi::gpu::GpuFacts,
) {
    let Some(mut page) = crate::devinit_bringup::HeapBuf::alloc(4096) else {
        return;
    };
    let mut acpi_cache =
        nv_rs_core::rmapi::nvml_ctrl::CachedPromPage::new(page.as_mut_slice());
    let acpi_fetch = |pg: u32, dst: &mut [u8]| {
        // SAFETY: `pci` is either null or the live owned PCI token for this activation,
        // and `dst` is valid for its length.
        unsafe { crate::rom_acquire::read_acpi_rom_chunk(pci, pg, dst).is_ok() }
    };
    if let Some(Some(flags)) = nv_rs_core::rmapi::nvml_ctrl::read_prom_nvenc_flags(|addr| {
        acpi_cache.try_read32(addr, acpi_fetch)
    }) {
        facts.vbios_nvenc_flags = Some(flags);
        facts.vbios_nvenc_flags_failed = false;
    }
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
unsafe fn read_vbios_facts(
    pci: *mut core::ffi::c_void,
    facts: &mut nv_rs_core::rmapi::gpu::GpuFacts,
    rd: impl Fn(u64) -> u32 + Copy,
    try_rd: impl Fn(u64) -> Option<u32> + Copy,
    perf_spec_without_bios_version: bool,
    mut thermal_device: Option<&mut Option<crate::nvdec_bringup::Storage>>,
    mut thermal_policy: Option<&mut Option<VbiosThermalPolicyStorage>>,
    mut thermal_channel: Option<&mut Option<crate::nvdec_bringup::Storage>>,
) -> (
    Option<(u32, u8)>,
    Option<nv_rs_core::rmapi::nvml_ctrl::PwrLimits>,
) {
    // SAFETY: the caller gives the `nv_rs_pci` token of the GPU that it activates, or null, which
    // `read_acpi_rom_chunk` refuses. That call is the only unsafe one in this block.
    unsafe {
        // A record from an earlier activation must not survive a failed read below.
        facts.perf_test_spec = None;
        facts.vbios_fan_cooler_built = None;
        facts.volt_legacy_block = None;
        if thermal_channel.is_some() {
            facts.vbios_thermal_channel = None;
        }
        let mut vbios_pwr = None;
        // Chip SKU carried by the ACPI `_ROM` image, read in the fallback block below;
        // the final read imports it and keeps the BAR0 value only when `_ROM` had none.
        let mut acpi_chip_sku: Option<[u8; 4]> = None;
        let mut acpi_boost_caps = None;
        let mut acpi_nvenc_flags: Option<Option<u32>> = None;
        let mut acpi_max_clocks = None;
        let mut acpi_no_customer_boost = None;
        let mut acpi_perf_points = None;
        let mut acpi_no_pwr_limit = None;
        let [arch, implementation, _] = facts.arch();
        // Maxwell and Pascal only: the GV100 governor needs a limit, and it keeps the fallback.
        let no_pwr_limit_applies = matches!(arch, 0x110 | 0x120 | 0x130);
        // PROM, then ACPI `_ROM`; published after the block (`publish_bios_version`).
        let mut bios = nv_rs_core::rmapi::nvml_ctrl::read_prom_bios_version(&rd);
        if perf_spec_without_bios_version {
            facts.perf_test_spec = nv_rs_core::rmapi::nvml_ctrl::read_prom_perf_test_spec(&rd);
        }
        if bios.is_some() {
            facts.vbios_clocks = nv_rs_core::rmapi::nvml_ctrl::try_read_prom_vbios_clocks(try_rd);
            if !perf_spec_without_bios_version {
                facts.perf_test_spec = nv_rs_core::rmapi::nvml_ctrl::read_prom_perf_test_spec(&rd);
            }
            facts.vbios_ecc_capable =
                nv_rs_core::rmapi::nvml_ctrl::read_prom_vbios_ecc_capable(&rd);
            if let Some(dev_slot) = thermal_device.as_deref_mut() {
                decode_vbios_thermal_slots(dev_slot, &mut thermal_channel, try_rd);
            }
            if let Some(slot) = thermal_policy.as_deref_mut() {
                *slot = decode_vbios_thermal_policy_for(facts.is_gv100(), true, try_rd);
            }
            facts.vbios_volt_pwm = nv_rs_core::rmapi::nvml_ctrl::read_prom_vbios_volt_pwm_v50(&rd);
            facts.vbios_volt3x_built =
                nv_rs_core::rmapi::nvml_ctrl::read_prom_vbios_volt3x_built(&rd);
            facts.vbios_fan_cooler_built =
                nv_rs_core::rmapi::nvml_ctrl::try_read_prom_vbios_fan_cooler_built(try_rd);
            vbios_pwr = nv_rs_core::rmapi::nvml_ctrl::read_prom_vbios_pwr_policy(&rd);
            facts.vbios_ina3221 = nv_rs_core::rmapi::nvml_ctrl::read_prom_vbios_ina3221(&rd);
        } else {
            // Keep BAR0 P0 clock and ECC facts when `read_prom_bios_version(&rd)` fails
            // (their BIT tokens do not require the `0x42` version token) unless the ACPI
            // `_ROM` fallback succeeds and provides them.
            if let Some(mut page) = crate::devinit_bringup::HeapBuf::alloc(4096) {
                let mut acpi_cache =
                    nv_rs_core::rmapi::nvml_ctrl::CachedPromPage::new(page.as_mut_slice());
                let acpi_fetch = |pg: u32, dst: &mut [u8]| {
                    // SAFETY: `pci` is the live owned PCI token for this activation;
                    // `dst` is valid for its length.
                    crate::rom_acquire::read_acpi_rom_chunk(pci, pg, dst).is_ok()
                };
                let acpi_bver = nv_rs_core::rmapi::nvml_ctrl::read_prom_bios_version(|addr| {
                    acpi_cache.read32(addr, acpi_fetch)
                });
                if !acpi_cache.take_read_failure()
                    && let Some(acpi) = acpi_bver
                {
                    bios = Some(acpi);
                    let acpi_sku = nv_rs_core::rmapi::nvml_ctrl::read_prom_chip_sku(|addr| {
                        acpi_cache.read32(addr, acpi_fetch)
                    });
                    acpi_chip_sku = if acpi_cache.take_read_failure() {
                        None
                    } else {
                        acpi_sku
                    };
                    if facts.is_pre_gsp() {
                        // On its own, as the thermal policy below: a page that failed for another
                        // reader is fetched again here, and one that fails here is fetched again
                        // for the clocks.
                        acpi_cache.clear_failed_page();
                        acpi_boost_caps = nv_rs_core::rmapi::nvml_ctrl::read_prom_boost_caps(
                            [arch, implementation],
                            |addr| acpi_cache.read32_checked(addr, acpi_fetch),
                        );
                        acpi_cache.clear_failed_page();
                    }
                    if facts.has_nvdec_engine() {
                        acpi_cache.clear_failed_page();
                        acpi_nvenc_flags = nv_rs_core::rmapi::nvml_ctrl::read_prom_nvenc_flags(
                            |addr| acpi_cache.try_read32(addr, acpi_fetch),
                        );
                        acpi_cache.clear_failed_page();
                    }
                    let acpi_clocks =
                        nv_rs_core::rmapi::nvml_ctrl::read_prom_vbios_p0_clocks(|addr| {
                            acpi_cache.read32(addr, acpi_fetch)
                        });
                    let acpi_clocks = if acpi_cache.take_read_failure() {
                        None
                    } else {
                        acpi_clocks
                    };
                    facts.vbios_clocks = acpi_clocks
                        .or_else(|| nv_rs_core::rmapi::nvml_ctrl::try_read_prom_vbios_p0_clocks(try_rd));
                    let acpi_ecc =
                        nv_rs_core::rmapi::nvml_ctrl::read_prom_vbios_ecc_capable(|addr| {
                            acpi_cache.read32(addr, acpi_fetch)
                        });
                    let acpi_ecc = if acpi_cache.take_read_failure() {
                        None
                    } else {
                        acpi_ecc
                    };
                    facts.vbios_ecc_capable = acpi_ecc
                        .or_else(|| nv_rs_core::rmapi::nvml_ctrl::read_prom_vbios_ecc_capable(&rd));
                    // Last, and on its own: it may replace the cached page, and a failed fetch
                    // here must not cost the clocks or the ECC gate read above.
                    facts.vbios_clocks =
                        nv_rs_core::rmapi::nvml_ctrl::with_vpstate_v10_from_acpi_or_bar0(
                            facts.vbios_clocks,
                            nv_rs_core::rmapi::nvml_ctrl::VpstateV10Clock::Boost,
                            &mut acpi_cache,
                            acpi_fetch,
                            try_rd,
                        );
                    let acpi_volt =
                        nv_rs_core::rmapi::nvml_ctrl::read_prom_vbios_volt_pwm_v50(|addr| {
                            acpi_cache.read32(addr, acpi_fetch)
                        });
                    let acpi_volt = if acpi_cache.take_read_failure() {
                        None
                    } else {
                        acpi_volt
                    };
                    facts.vbios_volt_pwm = acpi_volt.or_else(|| {
                        nv_rs_core::rmapi::nvml_ctrl::read_prom_vbios_volt_pwm_v50(&rd)
                    });
                    let acpi_pwr =
                        nv_rs_core::rmapi::nvml_ctrl::read_prom_vbios_pwr_policy(|addr| {
                            acpi_cache.read32(addr, acpi_fetch)
                        });
                    let acpi_pwr = if acpi_cache.take_read_failure() {
                        None
                    } else {
                        acpi_pwr
                    };
                    vbios_pwr = acpi_pwr
                        .or_else(|| nv_rs_core::rmapi::nvml_ctrl::read_prom_vbios_pwr_policy(&rd));
                    let acpi_ina = nv_rs_core::rmapi::nvml_ctrl::read_prom_vbios_ina3221(|addr| {
                        acpi_cache.read32(addr, acpi_fetch)
                    });
                    let acpi_ina = if acpi_cache.take_read_failure() {
                        None
                    } else {
                        acpi_ina
                    };
                    facts.vbios_ina3221 = acpi_ina
                        .or_else(|| nv_rs_core::rmapi::nvml_ctrl::read_prom_vbios_ina3221(&rd));
                    let acpi_oc =
                        nv_rs_core::rmapi::nvml_ctrl::read_prom_vbios_factory_oc(|addr| {
                            acpi_cache.read32(addr, acpi_fetch)
                        });
                    let acpi_oc = if acpi_cache.take_read_failure() {
                        None
                    } else {
                        acpi_oc
                    };
                    let factory_oc =
                        nv_rs_core::rmapi::nvml_ctrl::acpi_factory_oc_or(acpi_oc, || {
                            nv_rs_core::rmapi::nvml_ctrl::try_read_prom_vbios_factory_oc(try_rd)
                        });
                    facts.vbios_clocks = nv_rs_core::rmapi::nvml_ctrl::with_factory_oc(
                        facts.vbios_clocks,
                        factory_oc,
                    );
                    // Last on this page cache: a page this read fails to fetch stays marked
                    // failed, so it must not come before the independent readers above.
                    let acpi_volt3x =
                        nv_rs_core::rmapi::nvml_ctrl::read_prom_vbios_volt3x_built(|addr| {
                            acpi_cache.read32(addr, acpi_fetch)
                        });
                    let acpi_volt3x = if acpi_cache.take_read_failure() {
                        None
                    } else {
                        acpi_volt3x
                    };
                    facts.vbios_volt3x_built = acpi_volt3x.or_else(|| {
                        nv_rs_core::rmapi::nvml_ctrl::read_prom_vbios_volt3x_built(&rd)
                    });
                    let acpi_fan_coolers =
                        nv_rs_core::rmapi::nvml_ctrl::read_prom_vbios_fan_cooler_built(|addr| {
                            acpi_cache.read32(addr, acpi_fetch)
                        });
                    let acpi_fan_coolers = if acpi_cache.take_read_failure() {
                        None
                    } else {
                        acpi_fan_coolers
                    };
                    facts.vbios_fan_cooler_built = acpi_fan_coolers.or_else(|| {
                        nv_rs_core::rmapi::nvml_ctrl::try_read_prom_vbios_fan_cooler_built(try_rd)
                    });
                    if facts.vbios_volt3x_built == Some(false) {
                        facts.volt_legacy_block =
                            nv_rs_core::rmapi::nvml_ctrl::read_prom_volt_legacy_block(
                                |addr| acpi_cache.try_read32(addr, acpi_fetch),
                                try_rd,
                            );
                    }
                    if let Some(dev_slot) = thermal_device.as_deref_mut() {
                        acpi_cache.clear_failed_page();
                        if let Some(ch_slot) = thermal_channel.as_deref_mut() {
                            // Decode the thermal device and channel tables as a coherent pair,
                            // preferring a complete ACPI pair, then a complete PROM pair, and
                            // otherwise preserving a device-only reply with an empty channel table.
                            (*dev_slot, *ch_slot) = select_vbios_thermal_pair(
                                |addr| acpi_cache.try_read32(addr, acpi_fetch),
                                try_rd,
                            );
                        } else {
                            *dev_slot = select_vbios_thermal_device_only(
                                |addr| acpi_cache.try_read32(addr, acpi_fetch),
                                try_rd,
                            );
                        }
                    }
                    if thermal_policy.is_some() {
                        // After the readers above on `acpi_cache`, before the last reads below: clear any
                        // earlier page failure before decoding, and clear any policy-page failure afterward
                        // so subsequent cache users stay isolated.
                        acpi_cache.clear_failed_page();
                        if let Some(slot) = thermal_policy.as_deref_mut() {
                            *slot = decode_vbios_thermal_policy_for(facts.is_gv100(), false, |addr| {
                                acpi_cache.read32_checked(addr, acpi_fetch)
                            })
                            .or_else(|| decode_vbios_thermal_policy_for(facts.is_gv100(), true, try_rd));
                        }
                        acpi_cache.clear_failed_page();
                    }
                    // After the older reads on this page cache, so that a failed fetch here costs no
                    // other value; and a page that failed for another reader is fetched again.
                    acpi_cache.clear_failed_page();
                    facts.vbios_clocks =
                        nv_rs_core::rmapi::nvml_ctrl::with_vpstate_v10_from_acpi_or_bar0(
                            facts.vbios_clocks,
                            nv_rs_core::rmapi::nvml_ctrl::VpstateV10Clock::Rated,
                            &mut acpi_cache,
                            acpi_fetch,
                            try_rd,
                        );
                    if no_pwr_limit_applies && vbios_pwr.is_none() {
                        // After the older reads on this page cache, with its own failure state: it changes
                        // neither the page nor the failure mark that a reader above sees.
                        acpi_cache.clear_failed_page();
                        acpi_no_pwr_limit =
                            nv_rs_core::rmapi::nvml_ctrl::try_read_prom_vbios_no_pwr_limit(
                                |addr| acpi_cache.read32_checked(addr, acpi_fetch),
                            );
                        acpi_cache.clear_failed_page();
                    }
                    // The last reads of all on this page cache, each with its own failure state.
                    acpi_cache.clear_failed_page();
                    acpi_max_clocks = nv_rs_core::rmapi::nvml_ctrl::read_prom_max_clocks(
                        [arch, implementation],
                        |addr| acpi_cache.read32_checked(addr, acpi_fetch),
                    );
                    acpi_cache.clear_failed_page();
                    acpi_no_customer_boost =
                        nv_rs_core::rmapi::nvml_ctrl::read_prom_no_customer_boost(
                            [arch, implementation],
                            |addr| acpi_cache.read32_checked(addr, acpi_fetch),
                        );
                    acpi_cache.clear_failed_page();
                    // Last: this scan can replace the page that the clock and power limit reads above need.
                    acpi_perf_points = nv_rs_core::rmapi::nvml_ctrl::read_prom_perf_points(
                        [arch, implementation],
                        |addr| acpi_cache.read32_checked(addr, acpi_fetch),
                    );
                }
            }
            if bios.is_none() {
                facts.vbios_clocks =
                    nv_rs_core::rmapi::nvml_ctrl::try_read_prom_vbios_clocks(try_rd);
                facts.vbios_ecc_capable =
                    nv_rs_core::rmapi::nvml_ctrl::read_prom_vbios_ecc_capable(&rd);
                if let Some(dev_slot) = thermal_device.as_deref_mut() {
                    if dev_slot.is_none() {
                        decode_vbios_thermal_slots(dev_slot, &mut thermal_channel, try_rd);
                    }
                }
                facts.vbios_volt_pwm =
                    nv_rs_core::rmapi::nvml_ctrl::read_prom_vbios_volt_pwm_v50(&rd);
                facts.vbios_volt3x_built =
                    nv_rs_core::rmapi::nvml_ctrl::read_prom_vbios_volt3x_built(&rd);
                facts.vbios_fan_cooler_built =
                    nv_rs_core::rmapi::nvml_ctrl::try_read_prom_vbios_fan_cooler_built(try_rd);
                vbios_pwr = nv_rs_core::rmapi::nvml_ctrl::read_prom_vbios_pwr_policy(&rd);
                facts.vbios_ina3221 = nv_rs_core::rmapi::nvml_ctrl::read_prom_vbios_ina3221(&rd);
                if let Some(slot) = thermal_policy.as_deref_mut() {
                    *slot = decode_vbios_thermal_policy_for(facts.is_gv100(), true, try_rd);
                }
            }
        }
        if facts.vbios_volt3x_built == Some(false) && facts.volt_legacy_block.is_none() {
            facts.volt_legacy_block =
                nv_rs_core::rmapi::nvml_ctrl::read_prom_volt_legacy_block(try_rd, try_rd);
        }
        // Set on every activation: an unreadable SKU must not keep the one an earlier
        // activation of this record read, so it falls back to "896". Import the SKU from
        // the ACPI `_ROM` image when it carried one; the BAR0 read stays as fallback and
        // never overwrites a successful `_ROM` result.
        facts.vbios_chip_sku = acpi_chip_sku
            .or_else(|| nv_rs_core::rmapi::nvml_ctrl::read_prom_chip_sku(&rd))
            .unwrap_or([0; 4]);
        // Likewise on every activation, from `_ROM` first. GSP-RM answers `0x2080a084` for the
        // later GPUs.
        facts.vbios_boost_caps = if facts.is_pre_gsp() {
            acpi_boost_caps.or_else(|| {
                nv_rs_core::rmapi::nvml_ctrl::read_prom_boost_caps([arch, implementation], try_rd)
            })
        } else {
            None
        };
        if facts.has_nvdec_engine() {
            if let Some(Some(flags)) = acpi_nvenc_flags {
                facts.vbios_nvenc_flags = Some(flags);
                facts.vbios_nvenc_flags_failed = false;
            } else {
                facts.read_vbios_nvenc_flags(try_rd);
                if facts.vbios_nvenc_flags_failed && acpi_nvenc_flags.is_none() {
                    read_acpi_nvenc_flags(pci, facts);
                }
            }
        }
        if facts.is_gv100() {
            facts.gv100_nvlink_caps = nv_rs_core::rmapi::nvml_ctrl::read_gv100_nvlink_caps(try_rd);
        }
        facts.vbios_max_clocks = acpi_max_clocks.or_else(|| {
            nv_rs_core::rmapi::nvml_ctrl::read_prom_max_clocks([arch, implementation], try_rd)
        });
        let no_customer_boost = acpi_no_customer_boost.or_else(|| {
            nv_rs_core::rmapi::nvml_ctrl::read_prom_no_customer_boost([arch, implementation], try_rd)
        });
        facts.vbios_no_customer_boost = no_customer_boost == Some(true);
        facts.vbios_perf_points = acpi_perf_points.or_else(|| {
            nv_rs_core::rmapi::nvml_ctrl::read_prom_perf_points([arch, implementation], try_rd)
        });
        facts.thermal_events = nv_rs_core::rmapi::nvml_ctrl::pre_gsp_thermal_events(
            [arch, implementation],
            try_rd,
        );
        facts.vbios_pwr_limits_not_tgp = vbios_pwr.is_some_and(|policy| !policy.tgp);
        facts.vbios_no_pwr_limit = no_pwr_limit_applies
            && vbios_pwr.is_none()
            && acpi_no_pwr_limit.or_else(|| {
                nv_rs_core::rmapi::nvml_ctrl::try_read_prom_vbios_no_pwr_limit(try_rd)
            }) == Some(true);
        (bios, vbios_pwr.map(|policy| policy.limits))
    }
}

/// The `PWR_POLICY` limits the runtime activation publishes: those it `read`, else the envelope
/// already in the per-GPU power-limit slot. The GV100 PMU level publishes the board's envelope
/// there before `activate_runtime` runs, and a failed PROM / `_ROM` read is no reason to replace
/// it with the board fallback. The slot is released when the GPU is removed, so it never holds
/// another board's limits.
#[cfg(not(nv_rs_edu_guest))]
fn runtime_power_limits(
    gpu_id: u32,
    read: Option<nv_rs_core::rmapi::nvml_ctrl::PwrLimits>,
) -> Option<nv_rs_core::rmapi::nvml_ctrl::PwrLimits> {
    read.or_else(|| gpu_vbios_power_limits(gpu_id))
}

/// Publishes the `PWR_POLICY` limits returned by [`read_vbios_facts`] into `facts` and the
/// per-GPU power-limit slot (`set_gpu_vbios_power_limits`, which also republishes the effective
/// power cap to RMAPI and hwmon when it changed); `None` clears both and reconciles the
/// published cap with the board fallback.
#[cfg(not(nv_rs_edu_guest))]
fn apply_vbios_power_limits(
    facts: &mut nv_rs_core::rmapi::gpu::GpuFacts,
    gpu_id: u32,
    limits: Option<nv_rs_core::rmapi::nvml_ctrl::PwrLimits>,
) {
    if let Some(limits) = limits {
        facts.set_vbios_pwr_limits(limits);
        set_gpu_vbios_power_limits(gpu_id, limits.min_mw, limits.default_mw, limits.max_mw);
    } else {
        facts.clear_vbios_pwr_limits();
        clear_gpu_vbios_power_limits(gpu_id, facts.arch(), facts.pci_device_id);
    }
}

/// [`read_vbios_facts`] for the legacy path. The caller holds the node lock: the facts and the
/// per-GPU power-limit slot change together, because a power control copies the slot's limits
/// into the facts, without the mark `vbios_pwr_limits_not_tgp`. A later step of the activation
/// that fails does not bring the old limits back: the facts already hold what this board's VBIOS
/// gave, and the slot must not differ from them.
#[cfg(not(nv_rs_edu_guest))]
unsafe fn read_legacy_vbios_facts(
    pci: *mut core::ffi::c_void,
    facts: &mut nv_rs_core::rmapi::gpu::GpuFacts,
    gpu_id: u32,
    rd: impl Fn(u64) -> u32 + Copy,
    try_rd: impl Fn(u64) -> Option<u32> + Copy,
    thermal_device: Option<&mut Option<crate::nvdec_bringup::Storage>>,
    thermal_policy: Option<&mut Option<VbiosThermalPolicyStorage>>,
    thermal_channel: Option<&mut Option<crate::nvdec_bringup::Storage>>,
) -> Option<(u32, u8)> {
    // SAFETY: the caller holds the node lock and passes a live PCI handle.
    let (bios, limits) = unsafe {
        read_vbios_facts(
            pci,
            facts,
            rd,
            try_rd,
            false,
            thermal_device,
            thermal_policy,
            thermal_channel,
        )
    };
    apply_vbios_power_limits(facts, gpu_id, limits);
    bios
}

/// Publishes the VBIOS version that an activation read (PROM, or the ACPI `_ROM` fallback) as
/// one unit. `bios_version`, `bios_oem_version` and `bios_version_read` change in one
/// `nv_rs_rmapi_node_lock` critical section. The procfs `Video BIOS:` line
/// (`nv_rs_rmapi_gpu_vbios_version`) and the `0x20800802` / `0x20800810` controls read them
/// under the same lock, so a reader sees the old triple or the new one, never a mix.
/// `None` (no read gave a version) keeps both values and marks the read as tried.
///
/// The caller reads the VBIOS before, outside the node lock, and holds `nv_rs_rm_api_lock`
/// (order: RM API lock, then node lock).
#[cfg(not(nv_rs_edu_guest))]
unsafe fn publish_bios_version(node: *mut Node, gpu_id: u32, read: Option<(u32, u8)>) {
    let _node_guard = unsafe { RmapiNodeLockGuard::acquire() };
    if let Some(facts) = unsafe { (*node).gpus.facts_mut(gpu_id) } {
        if let Some((version, oem)) = read {
            facts.bios_version = version;
            facts.bios_oem_version = oem;
        }
        facts.bios_version_read = true;
    }
}

/// Refreshes live PCIe Link Capabilities and Link Control/Status from PCIe config space
/// (reusing `Ga10xGpu::link_caps_for_pci`) for pre-GSP GPUs.
#[cfg(not(nv_rs_edu_guest))]
fn refresh_live_pcie_link_caps(
    facts: &mut nv_rs_core::rmapi::gpu::GpuFacts,
    pci: *mut core::ffi::c_void,
) {
    let mut caps = crate::ga10x::Ga10xGpu::link_caps_for_pci(pci);
    let family =
        nv_rs_core::gpu::chip_arch::ArchFamily::from_boot42_arch(facts.arch()[0] >> 4);
    caps.gen_regs = nv_rs_core::gpu::cpu_rm_info::PcieGenRegs::read_with(family, |off| {
        let mut v = 0u32;
        // SAFETY: `pci` is null or a live PCI handle, as for `link_caps_for_pci` above; the C accessor
        // rejects null and `v` is a live local.
        (unsafe { nv_rs_pci_read32(pci, u64::from(off), &mut v) } == 0).then_some(v)
    });
    facts.pcie_link_caps = (caps.gpu != 0 && caps.gpu_ctrl_status != 0).then_some(caps);
}

/// Returns whether a pre-GSP GPU supports on-demand PTHERM/GPC hwmon refresh from
/// `poll_legacy_hwmon_locked`: every GP102 board (GTX 1080 Ti `10de:1b06`, Tesla P40
/// `10de:1b38`, Titan X/Xp, Quadro P6000) exposes the GP102 indexed PTHERM die sensor (`0x20460`)
/// and NAFLL GPC clock register (`0x132a58`).
#[cfg(not(nv_rs_edu_guest))]
#[inline]
pub(crate) const fn supports_legacy_hwmon_poll(boot0: u32) -> bool {
    (boot0 >> 20) & 0x1ff == 0x132
}

/// Reads the live BAR0 die temperature in °C for `boot0`, returning `None` on transport failure,
/// PRI error, or out-of-range reading.
///
/// # Safety
/// `pci` is a live PCI handle and caller holds `nv_rs_rmapi_node_lock`.
#[cfg(not(nv_rs_edu_guest))]
unsafe fn read_live_die_temp_celsius(pci: *mut core::ffi::c_void, boot0: u32) -> Option<i32> {
    let sensor = nv_rs_core::gpu::thermal_power::DieSensor::for_pmc_boot0(boot0);
    let reg = nv_rs_core::gpu::thermal_power::temperature_register(sensor);
    let mut v = 0u32;
    // SAFETY: Caller guarantees `pci` is a live PCI handle under `nv_rs_rmapi_node_lock`.
    if unsafe { nv_rs_pci_read32(pci, u64::from(reg), &mut v) } != 0 {
        return None;
    }
    nv_rs_core::gpu::thermal_power::die_temperature_celsius(sensor, |_| v)
}

/// Reads and decodes a live BAR0 NAFLL clock frequency in kHz, returning `None` on transport
/// failure or invalid/PRI-error register contents.
///
/// # Safety
/// `pci` is a live PCI handle and caller holds `nv_rs_rmapi_node_lock`.
#[cfg(not(nv_rs_edu_guest))]
unsafe fn read_live_nafll_khz(pci: *mut core::ffi::c_void, boot0: u32, reg: u64) -> Option<u32> {
    let mut v = 0u32;
    // SAFETY: Caller guarantees `pci` is a live PCI handle under `nv_rs_rmapi_node_lock`.
    if unsafe { nv_rs_pci_read32(pci, reg, &mut v) } != 0 {
        return None;
    }
    nv_rs_core::gpu::nafll_clock::decode_nafll_khz(boot0, v)
}

/// On-demand BAR0 PTHERM/GPC hwmon refresh for an active GP102 runtime (`pci` from `LIVE_ENGINES`).
///
/// Publishes only the channels read directly from BAR0 (`temp_mc` and, when readable, `gpc_mhz`)
/// incrementally via `nv_rs_hwmon_update_sample` so runtime-worker mirror channels (`power`,
/// `fan`, `volt`, `mem_clock`, `util`) are never clobbered. Returns:
/// - `None`: GPU is not an active GP102 (`hwmon_adapter.c` falls through to default `-ENODEV`);
/// - `Some(-19)` (`-ENODEV`): incremental mirror update published; retain all mirror channels and
///   record poll timestamp in `hwmon_adapter.c`;
/// - `Some(-5)` (`-EIO`): BAR0 die-temperature read failed; clears `GpuFacts::temp_celsius` and
///   signals `hwmon_adapter.c` to invalidate stale live channels immediately (`#141` fail-safe).
///
/// # Safety
/// Caller holds `nv_rs_rmapi_node_lock` (lock order `poll_lock -> rmapi_node_lock -> sample_lock`)
/// and `pci` is a live PCI handle belonging to `gpu_id`.
#[cfg(not(nv_rs_edu_guest))]
unsafe fn poll_gp102_hwmon_for_pci_locked(
    gpu_id: u32,
    pci: *mut core::ffi::c_void,
    out: &mut nv_rs_core::gpu::hwmon_telemetry::HwmonSample,
) -> Option<i32> {
    // SAFETY: Caller holds `nv_rs_rmapi_node_lock`, serializing `RMAPI_NODE_PTR` access.
    let node_ptr = unsafe { RMAPI_NODE_PTR };
    if node_ptr.is_null() {
        return None;
    }
    // SAFETY: `node_ptr` was null-checked above and `nv_rs_rmapi_node_lock` is held.
    let node = unsafe { &mut *node_ptr };
    let f = node.gpus.facts_mut(gpu_id)?;
    if !supports_legacy_hwmon_poll(f.boot0) {
        return None;
    }
    out.valid_mask = 0;
    let boot0 = f.boot0;
    // SAFETY: Caller guarantees `pci` is non-null/live and `nv_rs_rmapi_node_lock` is held.
    let Some(temp_c) = (unsafe { read_live_die_temp_celsius(pci, boot0) }) else {
        // Fail-safe (#141): clear stale temperature and report -EIO so hwmon drops stale cache.
        f.temp_celsius = 0;
        return Some(-5);
    };
    let Ok(temp_u32) = u32::try_from(temp_c) else {
        f.temp_celsius = 0;
        return Some(-5);
    };
    f.temp_celsius = temp_c;
    out.set_temp_c(temp_u32);
    // SAFETY: `pci` is live and `nv_rs_rmapi_node_lock` is held.
    if let Some(gpc_khz) = unsafe { read_live_nafll_khz(pci, boot0, 0x13_2a58) } {
        f.live_gpc_khz = gpc_khz;
        out.set_gpc_khz(gpc_khz);
    }
    // SAFETY: `out` is a valid initialized `HwmonSample` and `nv_rs_hwmon_update_sample` takes
    // only `sample_lock` (strictly below `poll_lock -> rmapi_node_lock`).
    unsafe {
        nv_rs_hwmon_update_sample(gpu_id, out);
    }
    Some(-19)
}

/// On-demand rate-limited hwmon refresh for active GP102 GPUs (GTX 1080 Ti, Tesla P40, etc.).
///
/// # Safety
/// Caller holds `nv_rs_rmapi_node_lock`.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn poll_legacy_hwmon_locked(
    gpu_id: u32,
    out: &mut nv_rs_core::gpu::hwmon_telemetry::HwmonSample,
) -> Option<i32> {
    // SAFETY: Caller holds `nv_rs_rmapi_node_lock`, serializing `LIVE_ENGINES` access.
    let pci = unsafe {
        (&*ptr::addr_of!(LIVE_ENGINES))
            .by_gpu(gpu_id)
            .map_or(ptr::null_mut(), |e| e.pci)
    };
    if pci.is_null() {
        return None;
    }
    // SAFETY: `pci` came from the active `LIVE_ENGINES` entry for `gpu_id` under node lock.
    unsafe { poll_gp102_hwmon_for_pci_locked(gpu_id, pci, out) }
}

/// Refreshes live per-GPU temperature, clocks, hardware GPU/memory
/// utilization, rail voltage, and hardware board power draw into `GpuFacts`.
///
/// # Safety
/// `pci` is null or a live PCI handle. Caller does not hold the node lock. Blocking
/// callers hold the RM API lock. Parked runtime ticks use trylock so they can yield
/// to RM ioctls waiting for the worker.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) unsafe fn update_live_telemetry(
    pci: *mut core::ffi::c_void,
    mclk_khz: u32,
    hw_util: Option<nv_rs_core::gpu::pmu_pmgr::HwUtil>,
    hw_power_mw: Option<u32>,
    hw_volt_uv: Option<u32>,
    blocking_node_lock: bool,
) {
    // SAFETY: The caller supplies a live handle or null. A successful guard serializes the
    // node and facts borrow, and hwmon publication/invalidation takes only the leaf `sample_lock`
    // under `node_guard` (`poll_lock -> rmapi_node_lock -> sample_lock`) so a delayed worker
    // sample cannot race past an on-demand `-EIO` invalidation.
    unsafe {
        if pci.is_null() {
            return;
        }
        let Some(node_guard) = (if blocking_node_lock {
            Some(RmapiNodeLockGuard::acquire())
        } else {
            RmapiNodeLockGuard::try_acquire()
        }) else {
            return;
        };
        let node_ptr = RMAPI_NODE_PTR;
        if node_ptr.is_null() {
            return;
        }
        let gpu_id = nv_rs_pci_gpu_id(pci);
        if gpu_id == u32::MAX {
            return;
        }
        let node = &mut *node_ptr;
        let Some(f) = node.gpus.facts_mut(gpu_id) else {
            return;
        };
        refresh_live_pcie_link_caps(f, pci);
        let rd = |off: u64| -> u32 {
            let mut v = 0u32;
            let _ = nv_rs_pci_read32(pci, off, &mut v);
            v
        };
        // Fail-safe (#141): no usable reading clears a stale temperature.
        // SAFETY: `pci` was null-checked above and `node_guard` holds `nv_rs_rmapi_node_lock`.
        let temp_reading = read_live_die_temp_celsius(pci, f.boot0);
        let bar0_ok = temp_reading.is_some();
        f.temp_celsius = temp_reading.unwrap_or(0);
        // A GV100's fan is not on this pair: it stays at "active, 0 %" on boards whose fan turns.
        // Its speed can only come from the runtime worker (stock divergence SD-145).
        if !f.is_gv100() {
            // Gate on VBIOS Fan Cooler Table active entries (`_nv037435rm` / `_nv013029rm`):
            // passive cards such as Tesla P4 keep `PWM0_SHARED` active bit set with 0% duty
            // even though no active fan cooler exists in VBIOS (`bFan2xEnabled == 0`).
            let mut pwm0 = 0u32;
            let mut pwm1 = 0u32;
            f.live_fan_pwm_fxp16 = if f.vbios_fan_cooler_built != Some(false)
                && nv_rs_pci_read32(
                    pci,
                    u64::from(nv_rs_core::gpu::fan_cooler::NV_THERM_PWM0_SHARED),
                    &mut pwm0,
                ) == 0
                && nv_rs_pci_read32(
                    pci,
                    u64::from(nv_rs_core::gpu::fan_cooler::NV_THERM_PWM1_SHARED),
                    &mut pwm1,
                ) == 0
            {
                nv_rs_core::gpu::fan_cooler::read_live_pwm_fxp16(pwm0, pwm1)
            } else {
                None
            };
        }
        let cur_gpc_khz = if matches!(f.arch()[0], 0x110 | 0x120) {
            let clocks = nv_rs_core::gpu::maxwell_clock::live_core_clocks_khz(|off| {
                let mut v = 0;
                (nv_rs_pci_read32(pci, u64::from(off), &mut v) == 0).then_some(v)
            });
            if let Some(khz) = clocks.gpc_khz {
                f.live_gpc_khz = khz;
            }
            if let Some(khz) = clocks.xbar_khz {
                f.live_xbar_khz = khz;
            }
            if let Some(khz) = clocks.sys_khz {
                f.live_sys_khz = khz;
            }
            if let Some(khz) = clocks.nvd_khz {
                f.live_nvd_khz = khz;
            }
            clocks.gpc_khz
        } else {
            let read_nafll_khz = |reg: u64| -> Option<u32> {
                // SAFETY: `pci` was null-checked above and `node_guard` holds `nv_rs_rmapi_node_lock`.
                read_live_nafll_khz(pci, f.boot0, reg)
            };
            let gpc_khz = read_nafll_khz(0x13_2a58);
            if let Some(khz) = gpc_khz {
                f.live_gpc_khz = khz;
            }
            if let Some(khz) = read_nafll_khz(0x13_6458) {
                f.live_xbar_khz = khz;
            }
            if let Some(khz) = read_nafll_khz(0x13_6e58) {
                f.live_sys_khz = khz;
            }
            // GP10x returns a PRI-error style word at 0x13_6658 instead of a
            // NAFLL request: [O] P106-090 (GP106) under stock 580.196.07 and
            // a Tesla P40 (GP102) under stock 580.178.04 both read
            // 0xbadf5040. The decoder rejects it, but the BAR0 read itself
            // takes the fault on every telemetry update, so skip the read on
            // GP10x. GP100 and GV100 keep reading NVD.
            let boot_id = nv_rs_core::gpu::chip_arch::BootId::decode(f.boot0, 0);
            if !boot_id.is_gp10x() {
                if let Some(khz) = read_nafll_khz(0x13_6658) {
                    f.live_nvd_khz = khz;
                }
            }
            gpc_khz
        };
        let mut mclk_state = nv_rs_core::gpu::telemetry_validity::State::Unread;
        let mut invalidate_hwmon_mem_clk = false;
        if mclk_khz >= 400_000 {
            f.live_mclk_khz = mclk_khz;
            f.live_mclk_observed = true;
            mclk_state = nv_rs_core::gpu::telemetry_validity::State::Valid;
        } else if mclk_khz == 0 {
            use nv_rs_core::gpu::legacy_hal::chip::{profile_for_arch_impl, ChipId};

            let boot_id = nv_rs_core::gpu::chip_arch::BootId::decode(f.boot0, 0);
            let profile =
                profile_for_arch_impl((boot_id.boot0_arch >> 4) as u8, boot_id.boot0_impl as u8);
            let (decoder_attempted, live_mclk_khz) = match profile.map(|p| p.id) {
                Some(id) if nv_rs_core::gpu::gm107_clock::uses_pll_mclk_readback(id) => (
                    true,
                    nv_rs_core::gpu::gm107_clock::live_mclk_khz_status(|off| {
                        let mut v = 0;
                        (nv_rs_pci_read32(pci, u64::from(off), &mut v) == 0)
                            .then_some(v)
                            .ok_or(nv_rs_core::gpu::telemetry_validity::ReadFailure::Unreadable)
                    }),
                ),
                Some(ChipId::Gp100) => (
                    true,
                    // GP100 HBM2 PLL coefficient at FBPA site 2.
                    {
                        let mut coeff = 0;
                        if nv_rs_pci_read32(pci, 0x90_9250, &mut coeff) != 0 {
                            Err(nv_rs_core::gpu::telemetry_validity::ReadFailure::Unreadable)
                        } else {
                            nv_rs_core::gpu::hbm_clock::gp100_live_mclk_khz_status(coeff)
                        }
                    },
                ),
                _ => (false, Ok(None)),
            };
            if decoder_attempted {
                match live_mclk_khz {
                    Ok(Some(khz)) => {
                        f.live_mclk_khz = khz;
                        f.live_mclk_observed = true;
                        mclk_state = nv_rs_core::gpu::telemetry_validity::State::Valid;
                    }
                    Err(nv_rs_core::gpu::telemetry_validity::ReadFailure::Unreadable) => {
                        mclk_state = nv_rs_core::gpu::telemetry_validity::State::Failed;
                        invalidate_hwmon_mem_clk = true;
                    }
                    Ok(None) => {
                        // Readable but undecodable: a failed read stays suppressed until a
                        // successful sample, otherwise the architecture seed is served.
                        mclk_state = nv_rs_core::gpu::telemetry_validity::undecodable_sample_state(
                            f.mclk_state,
                        );
                        invalidate_hwmon_mem_clk =
                            mclk_state == nv_rs_core::gpu::telemetry_validity::State::Failed;
                    }
                }
            } else if boot_id.boot0_arch == 0x140 && boot_id.boot0_impl == 0 {
                // GV100 passes `mclk_khz == 0` when `HbmSession` is in `ClockUnknown` /
                // `SurveyFailed` (e.g. awaiting deferred rollback): invalidate the stored
                // frequency and hwmon memory-clock sample so neither `GpuFacts` nor
                // `mem_clock_mhz` re-publishes a stale unverified memory clock.
                f.live_mclk_khz = 0;
                f.live_mclk_observed = false;
                invalidate_hwmon_mem_clk = true;
            }
        }
        f.mclk_state =
            nv_rs_core::gpu::telemetry_validity::sampled_state(f.mclk_state, mclk_khz, mclk_state);
        let invalidate_hwmon_volt = f.update_live_volt_uv(hw_volt_uv, &rd);
        f.live_video_util = hw_util.map(|util| util.video).unwrap_or_default();
        let _util = if let Some(util) = hw_util {
            f.live_gpu_util_pct = util.gpu_pct.min(100);
            f.live_mem_util_pct = util.mem_pct.min(100);
            f.live_gpu_util_pct
        } else {
            let busy = nv_rs_core::gpu::thermal_power::gr_fallback_busy(
                rd(0x00_0200),
                rd(0x40_9b00),
                rd(0x40_0700),
                rd(0x00_2640),
            );
            let sample = if busy { 100u32 } else { 0u32 };
            let u = (f.live_gpu_util_pct + sample) / 2;
            f.live_gpu_util_pct = u;
            u
        };
        let power_mw =
            hw_power_mw.filter(|&mw| nv_rs_core::gpu::thermal_power::is_valid_power_mw(mw));
        f.live_power_mw = power_mw.unwrap_or(0);
        let sampled_power_mw = power_mw.filter(|_| f.is_physical());
        #[cfg(test)]
        let _ = (invalidate_hwmon_mem_clk, invalidate_hwmon_volt, bar0_ok);
        #[cfg(not(test))]
        let sample = {
            let mut sample = nv_rs_core::gpu::hwmon_telemetry::HwmonSample::from_optional_readings(
                Some(f.temp_celsius.max(0) as u32),
                Some(f.live_power_mw),
                cur_gpc_khz,
                f.reported_mclk_khz(),
                Some(f.live_gpu_util_pct),
                Some(f.live_mem_util_pct),
            )
            .with_volt_uv(f.live_volt_uv);
            if bar0_ok {
                let low_power =
                    live_pstate_low_power_for(gpu_id).unwrap_or(f.live_pstate_low_power);
                let pstate = if low_power {
                    Some(nv_rs_core::rmapi::gpu::GpuFacts::pstate_index_for(
                        true, 0, f.boot0,
                    ))
                } else {
                    cur_gpc_khz.map(|khz| {
                        nv_rs_core::rmapi::gpu::GpuFacts::pstate_index_for(false, khz, f.boot0)
                    })
                };
                if let Some(pstate) = pstate {
                    sample = sample.with_pstate(pstate);
                }
            }
            sample
        };
        // Clocks of this call, never seeded ones (GV100: the HBM session's memory clock).
        let mclk = (mclk_state == nv_rs_core::gpu::telemetry_validity::State::Valid)
            .then_some(f.live_mclk_khz);
        let (mem_pct, gpu_pct) = (f.live_mem_util_pct, f.live_gpu_util_pct);
        let video_util = f.live_video_util;
        let now = nv_rs_core::rmapi::providers::tmr::time_ns(|reg| {
            let mut v = 0;
            (nv_rs_pci_read32(pci, u64::from(reg), &mut v) == 0).then_some(v)
        })
        .ok();
        if let (Some(gpc_khz), Some(mclk_khz)) = (cur_gpc_khz, mclk)
            && let Some(log) = node.gpus.clock_log_mut(gpu_id)
        {
            log.note(gpc_khz, mclk_khz, || now);
        }
        if let (Some(time), Some(mw)) = (now, sampled_power_mw)
            && let Some(log) = node.gpus.power_log_mut(gpu_id)
        {
            log.note(time, mw);
        }
        if let (Some(now), Some(log)) = (now, node.gpus.util_log_mut(gpu_id)) {
            log.note(mem_pct, gpu_pct, video_util, now);
        }
        #[cfg(not(test))]
        {
            if invalidate_hwmon_volt {
                nv_rs_hwmon_invalidate_volt(gpu_id);
            }
            if invalidate_hwmon_mem_clk {
                nv_rs_hwmon_invalidate_mem_clk(gpu_id);
            }
            nv_rs_hwmon_update_sample(gpu_id, &sample);
        }
        drop(node_guard);
    }
}

#[cfg(test)]
#[cfg(all(not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn gp102_hwmon_poll_admits_all_gp102_boards_including_p40_and_fails_closed() {
    use nv_rs_core::gpu::hwmon_telemetry::{HwmonSample, VALID_GPC_CLK, VALID_TEMP};

    // Gate predicate admits all GP102 silicon revisions (1080 Ti, Tesla P40, Titan X/Xp, P6000)
    // and excludes other pre-GSP and GSP-RM chips.
    assert!(supports_legacy_hwmon_poll(0x1320_00a1));
    assert!(supports_legacy_hwmon_poll(0x1320_00a2));
    assert!(!supports_legacy_hwmon_poll(0x1300_00a1)); // GP100
    assert!(!supports_legacy_hwmon_poll(0x1340_00a1)); // GP104
    assert!(!supports_legacy_hwmon_poll(0x1360_00a1)); // GP106
    assert!(!supports_legacy_hwmon_poll(0x1370_00a1)); // GP107
    assert!(!supports_legacy_hwmon_poll(0x1400_00a1)); // GV100
    assert!(!supports_legacy_hwmon_poll(0x1720_00a1)); // GA102

    unsafe extern "C" {
        fn fixture_pci_create() -> *mut core::ffi::c_void;
        fn fixture_pci_close(pci: *mut core::ffi::c_void) -> i32;
        fn fixture_mmio_enable();
        fn fixture_mmio_disable();
        fn fixture_mmio_set(offset: u64, value: u32);
        fn fixture_mmio_fail_read_nth(offset: u64, nth: u32);
        fn fixture_hwmon_update_sample_reset();
        fn fixture_hwmon_update_sample_calls() -> u32;
        fn fixture_hwmon_update_sample_last(
            gpu_id: *mut u32,
            valid_mask: *mut u32,
            temp_mc: *mut i32,
            gpc_mhz: *mut u32,
        );
    }
    struct Cleanup {
        pci: *mut core::ffi::c_void,
    }
    impl Drop for Cleanup {
        fn drop(&mut self) {
            // SAFETY: Test owns the engine pool lock, MMIO fixture, and PCI handle.
            unsafe {
                (*test_engine_pool()).clear_test_engine();
                fixture_mmio_disable();
                let _ = fixture_pci_close(self.pci);
            }
        }
    }
    let _engine_lock = lock_test_engine_pool();
    let test_node = test_rmapi_node();
    let node = test_node.node;
    // SAFETY: Serial kernel-unit test owns the test node, engine pool, PCI fixture, and MMIO fixture.
    unsafe {
        let pci = fixture_pci_create();
        let _cleanup = Cleanup { pci };
        fixture_hwmon_update_sample_reset();
        let p40_gpu = add_test_gpu(node, 1, 0x1b38, 0x1320_00a1);
        let gp104_gpu = add_test_gpu(node, 2, 0x1b81, 0x1340_00a1);

        // Seed runtime-worker mirror fields that on-demand poll must NOT clobber.
        {
            let f = (*node).gpus.facts_mut(p40_gpu).unwrap();
            f.live_power_mw = 42_000;
            f.live_volt_uv = 850_000;
        }

        // Pre-first-open (no LIVE_ENGINES entry): returns -ENODEV without publishing.
        let mut sample = HwmonSample::default();
        assert_eq!(crate::nv_rs_ga10x_hwmon_poll(p40_gpu, &mut sample), -19);
        assert_eq!(sample.valid_mask, 0);
        assert_eq!(fixture_hwmon_update_sample_calls(), 0);

        // Active non-GP102 (GP104) is excluded even through LIVE_ENGINES.
        {
            let engine = (*test_engine_pool()).test_engine();
            engine.gpu_id = gp104_gpu;
            engine.active = true;
            engine.pci = pci;
        }
        assert_eq!(crate::nv_rs_ga10x_hwmon_poll(gp104_gpu, &mut sample), -19);
        assert_eq!(sample.valid_mask, 0);
        assert_eq!(fixture_hwmon_update_sample_calls(), 0);

        // Activate GP102 in LIVE_ENGINES and drive the exported C entry point end-to-end.
        {
            let engine = (*test_engine_pool()).test_engine();
            engine.gpu_id = p40_gpu;
            engine.active = true;
            engine.pci = pci;
        }

        // Valid GP102 indexed PTHERM (0x20460 = 0x2000_1e40 -> 30.25 C) and NAFLL GPC (1265 MHz).
        fixture_mmio_enable();
        fixture_mmio_set(0x20460, 0x2000_1e40);
        fixture_mmio_set(0x13_2a58, 100 << 4);
        assert_eq!(crate::nv_rs_ga10x_hwmon_poll(p40_gpu, &mut sample), -19);
        assert_eq!(sample.valid_mask, VALID_TEMP | VALID_GPC_CLK);
        assert_eq!(sample.temp_mc, 30_000);
        assert_eq!(sample.gpc_mhz, 1265);
        assert_eq!(fixture_hwmon_update_sample_calls(), 1);
        let (mut pub_gpu, mut pub_mask, mut pub_temp_mc, mut pub_gpc_mhz) = (0, 0, 0, 0);
        fixture_hwmon_update_sample_last(
            &mut pub_gpu,
            &mut pub_mask,
            &mut pub_temp_mc,
            &mut pub_gpc_mhz,
        );
        assert_eq!(
            (pub_gpu, pub_mask, pub_temp_mc, pub_gpc_mhz),
            (p40_gpu, VALID_TEMP | VALID_GPC_CLK, 30_000, 1265)
        );
        {
            let f = (*node).gpus.facts(p40_gpu).unwrap();
            assert_eq!(f.temp_celsius, 30);
            assert_eq!(f.live_gpc_khz, 1_265_625);
            assert_eq!(f.live_power_mw, 42_000);
            assert_eq!(f.live_volt_uv, 850_000);
        }

        // Valid PTHERM (35 C) with failed NAFLL GPC read publishes temp only and preserves prior live_gpc_khz.
        sample = HwmonSample::default();
        fixture_mmio_set(0x20460, 0x2000_2300);
        fixture_mmio_set(0x13_2a58, 0xbadf_5040);
        assert_eq!(crate::nv_rs_ga10x_hwmon_poll(p40_gpu, &mut sample), -19);
        assert_eq!(sample.valid_mask, VALID_TEMP);
        assert_eq!(sample.temp_mc, 35_000);
        assert_eq!(sample.gpc_mhz, 0);
        assert_eq!(fixture_hwmon_update_sample_calls(), 2);
        fixture_hwmon_update_sample_last(
            &mut pub_gpu,
            &mut pub_mask,
            &mut pub_temp_mc,
            &mut pub_gpc_mhz,
        );
        assert_eq!(
            (pub_gpu, pub_mask, pub_temp_mc, pub_gpc_mhz),
            (p40_gpu, VALID_TEMP, 35_000, 0)
        );
        {
            let f = (*node).gpus.facts(p40_gpu).unwrap();
            assert_eq!(f.temp_celsius, 35);
            assert_eq!(f.live_gpc_khz, 1_265_625);
        }

        // Valid PTHERM (37 C) with PCI transport error on NAFLL GPC publishes temp only and preserves prior live_gpc_khz.
        sample = HwmonSample::default();
        fixture_mmio_set(0x20460, 0x2000_2500);
        fixture_mmio_set(0x13_2a58, 100 << 4);
        fixture_mmio_fail_read_nth(0x13_2a58, 1);
        assert_eq!(crate::nv_rs_ga10x_hwmon_poll(p40_gpu, &mut sample), -19);
        assert_eq!(sample.valid_mask, VALID_TEMP);
        assert_eq!(sample.temp_mc, 37_000);
        assert_eq!(sample.gpc_mhz, 0);
        assert_eq!(fixture_hwmon_update_sample_calls(), 3);
        fixture_hwmon_update_sample_last(
            &mut pub_gpu,
            &mut pub_mask,
            &mut pub_temp_mc,
            &mut pub_gpc_mhz,
        );
        assert_eq!(
            (pub_gpu, pub_mask, pub_temp_mc, pub_gpc_mhz),
            (p40_gpu, VALID_TEMP, 37_000, 0)
        );
        {
            let f = (*node).gpus.facts(p40_gpu).unwrap();
            assert_eq!(f.temp_celsius, 37);
            assert_eq!(f.live_gpc_khz, 1_265_625);
        }

        // PRI fault on PTHERM fails closed: clears temp_celsius, does not publish, and returns -EIO (-5).
        fixture_mmio_set(0x20460, 0xbadf_5040);
        assert_eq!(crate::nv_rs_ga10x_hwmon_poll(p40_gpu, &mut sample), -5);
        assert_eq!(sample.valid_mask, 0);
        assert_eq!((*node).gpus.facts(p40_gpu).unwrap().temp_celsius, 0);
        assert_eq!(fixture_hwmon_update_sample_calls(), 3);

        // Non-zero PCI transport error on PTHERM fails closed even when the register value is valid.
        (*node).gpus.facts_mut(p40_gpu).unwrap().temp_celsius = 45;
        fixture_mmio_set(0x20460, 0x2000_1e40);
        fixture_mmio_fail_read_nth(0x20460, 1);
        assert_eq!(crate::nv_rs_ga10x_hwmon_poll(p40_gpu, &mut sample), -5);
        assert_eq!(sample.valid_mask, 0);
        assert_eq!((*node).gpus.facts(p40_gpu).unwrap().temp_celsius, 0);
        assert_eq!(fixture_hwmon_update_sample_calls(), 3);

        // Null `out` pointer falls through to -EINVAL without publishing.
        assert_eq!(
            crate::nv_rs_ga10x_hwmon_poll(p40_gpu, ptr::null_mut()),
            -22
        );
        assert_eq!(fixture_hwmon_update_sample_calls(), 3);
    }
}

/// The live telemetry logs the clocks for `0x20809040` only when both were read now, with a time, and changed.
#[cfg(test)]
#[cfg(all(not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn the_clock_log_takes_only_changed_clocks_that_were_read() {
    unsafe extern "C" {
        fn fixture_pci_create() -> *mut core::ffi::c_void;
        fn fixture_pci_close(pci: *mut core::ffi::c_void) -> i32;
        fn fixture_mmio_enable();
        fn fixture_mmio_disable();
        fn fixture_mmio_set(offset: u64, value: u32);
        fn nv_rs_test_link_caps_arm(on: bool);
        fn nv_rs_test_pci_gpu_id_set(gpu_id: u32);
    }
    const BAD: u32 = 0xbadf_5040;
    let test_node = test_rmapi_node();
    let node = test_node.node;
    // SAFETY: the serial kernel-unit test owns the node, the fixture and its PCI handle; no reference into the node
    // is held across a call that borrows it.
    unsafe {
        let pci = fixture_pci_create();
        nv_rs_test_link_caps_arm(true);
        let gpu_id = add_test_gpu(node, 4, 0x15f8, 0x1300_00a1);
        nv_rs_test_pci_gpu_id_set(gpu_id);
        // GPC request, HBM coefficient, PTIMER low word, and the place in the log after the tick.
        // 0x13501 is 715.5 MHz and 0x13e01 is 837 MHz; NDIV 100 is 1265.625 MHz.
        let ticks = [
            (BAD, 0x1_3501, 0x20, 0),
            (100 << 4, BAD, 0x20, 0),
            (100 << 4, 0, 0x20, 0),
            (100 << 4, 0x1_3501, 0x21, 0),
            (100 << 4, 0x1_3501, 0x40, 1),
            (100 << 4, 0x1_3501, 0x60, 1),
            (100 << 4, 0x1_3e01, 0x80, 2),
            (BAD, 0x1_3501, 0xa0, 2),
            (50 << 4, 0x1_3e01, 0xc0, 3),
        ];
        let mut reply = [0u8; 4808];
        for (gpc, hbm, time, place) in ticks {
            fixture_mmio_enable();
            for (reg, word) in [(0x13_2a58, gpc), (0x90_9250, hbm), (0x9400, time), (0x9410, 7)] {
                fixture_mmio_set(reg, word);
            }
            update_live_telemetry(pci, 0, None, None, None, true);
            let log = (*node).gpus.clock_log(gpu_id).unwrap();
            assert_eq!(log.reply(1, 1, &mut reply).0, 0);
            let word = nv_rs_core::le::idx::u32(&reply, 4);
            assert_eq!(word, place * 0x30, "{gpc:#x} {hbm:#x} {time:#x}");
        }
        for (at, record) in [
            (0x08, [0x40, 7, 1_265_625, 715_500]),
            (0x38, [0x80, 7, 1_265_625, 837_000]),
            (0x68, [0xc0, 7, 632_812, 837_000]),
        ] {
            let words = [0, 4, 0x10, 0x24].map(|off| nv_rs_core::le::idx::u32(&reply, at + off));
            assert_eq!(words, record);
        }
        nv_rs_test_link_caps_arm(false);
        nv_rs_test_pci_gpu_id_set(u32::MAX);
        fixture_mmio_disable();
        fixture_pci_close(pci);
    }
}

/// Each tick of the live telemetry adds the utilisation that it just worked out to the log of `0x20802096`, with the
/// PTIMER time. A tick without a time adds nothing.
#[cfg(test)]
#[cfg(all(not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn the_utilisation_log_takes_a_sample_of_each_tick_with_a_time() {
    use nv_rs_core::gpu::pmu_pmgr::{HwUtil, VideoUtil};
    use nv_rs_core::le::idx;
    unsafe extern "C" {
        fn fixture_pci_create() -> *mut core::ffi::c_void;
        fn fixture_pci_close(pci: *mut core::ffi::c_void) -> i32;
        fn fixture_mmio_enable();
        fn fixture_mmio_disable();
        fn fixture_mmio_set(offset: u64, value: u32);
        fn nv_rs_test_link_caps_arm(on: bool);
        fn nv_rs_test_pci_gpu_id_set(gpu_id: u32);
    }
    let test_node = test_rmapi_node();
    let node = test_node.node;
    // SAFETY: the serial kernel-unit test owns the node, the fixture and its PCI handle; no reference into the node
    // is held across a call that borrows it.
    unsafe {
        let pci = fixture_pci_create();
        nv_rs_test_link_caps_arm(true);
        let gpu_id = add_test_gpu(node, 4, 0x15f8, 0x1300_00a1);
        nv_rs_test_pci_gpu_id_set(gpu_id);
        // PTIMER low word (0x21 is not a time), GR status, and the samples in the log after the tick
        let ticks = [
            (0x1000_0000, 0, 1),
            (0x2000_0000, 1, 2),
            (0x21, 1, 2),
            (0x3000_0000, 1, 3),
        ];
        let mut reply = std::vec![0u8; 55888];
        for (time, gr_status, samples) in ticks {
            fixture_mmio_enable();
            let resident = [(0x200, 1 << 12), (0x40_9b00, 1 << 31), (0x2640, 0)];
            for (reg, word) in resident.into_iter().chain([
                (0x40_0700, gr_status),
                (0x9400, time),
                (0x9410, 7),
            ]) {
                fixture_mmio_set(reg, word);
            }
            update_live_telemetry(pci, 0, None, None, None, true);
            let log = (*node).gpus.util_log(gpu_id).unwrap();
            assert_eq!(log.reply(&mut reply).0, 0);
            assert_eq!(idx::u32(&reply, 12), samples * 776, "{time:#x}");
        }
        // Time, FB and GR. Without a PMU sample GR is the mean of the last value and of 0 or 100 for this tick.
        for (i, sample) in [
            (0x7_1000_0000, 0, 0),
            (0x7_2000_0000, 0, 5000),
            (0x7_3000_0000, 0, 8700),
        ]
        .into_iter()
        .enumerate()
        {
            let at = 16 + i * 776;
            let (fb, gr) = (idx::u32(&reply, at + 8), idx::u32(&reply, at + 136));
            assert_eq!((idx::u64(&reply, at), fb, gr), sample);
        }
        let gv100 = add_test_gpu(node, 6, 0x1db5, 0x1400_00a1);
        nv_rs_test_pci_gpu_id_set(gv100);
        fixture_mmio_set(0x9400, 0x5000_0000);
        fixture_mmio_set(0x13_2a58, (172 << 4) | 0xc);
        let sample = HwUtil {
            gpu_pct: 42,
            mem_pct: 7,
            video: VideoUtil { encoder: Some(9), decoder: Some(19) },
        };
        update_live_telemetry(pci, 850_000, Some(sample), None, None, true);
        let log = (*node).gpus.util_log(gv100).unwrap();
        assert_eq!(log.reply(&mut reply).0, 0);
        assert_eq!(idx::u32(&reply, 12), 776);
        assert_eq!(idx::u64(&reply, 16), 0x7_5000_0000);
        let shares = std::array::from_fn(|i| idx::u32(&reply, 24 + i * 128));
        assert_eq!(shares, [700, 4200, 900, 1900, 0, 0]);
        let mut clocks = [0u8; 4808];
        let log = (*node).gpus.clock_log(gv100).unwrap();
        assert_eq!(log.reply(1, 1, &mut clocks).0, 0);
        assert_eq!(idx::u64(&clocks, 8), 0x7_5000_0000);
        assert_eq!(idx::u32(&clocks, 8 + 0x10), 1_290_000);
        assert_eq!(idx::u32(&clocks, 8 + 0x24), 850_000);

        fixture_mmio_set(0x9400, 0x6000_0000);
        update_live_telemetry(pci, 850_000, None, Some(42_000), None, true);
        fixture_mmio_set(0x9400, 0x7000_0000);
        update_live_telemetry(pci, 850_000, None, Some(0), None, true);
        fixture_mmio_set(0x9400, 0x21);
        update_live_telemetry(pci, 850_000, None, Some(43_000), None, true);
        let mut powers = [0u8; 1928];
        let log = (*node).gpus.power_log(gv100).unwrap();
        assert_eq!(log.reply(&mut powers).0, 0);
        assert_eq!(idx::u32(&powers, 4), 16);
        assert_eq!(idx::u64(&powers, 8), 0x7_6000_0000);
        assert_eq!(idx::u32(&powers, 20), 42_000);

        let gp104 = add_test_gpu(node, 7, 0x1bb3, 0x1340_00a1);
        nv_rs_test_pci_gpu_id_set(gp104);
        fixture_mmio_set(0x9400, 0x8000_0000);
        update_live_telemetry(pci, 0, None, Some(24_620), None, true);
        fixture_mmio_set(0x9400, 0x9000_0000);
        update_live_telemetry(pci, 0, None, Some(0), None, true);
        fixture_mmio_set(0x9400, 0x21);
        update_live_telemetry(pci, 0, None, Some(25_100), None, true);
        let log = (*node).gpus.power_log(gp104).unwrap();
        assert_eq!(log.reply(&mut powers).0, 0);
        assert_eq!(idx::u32(&powers, 4), 16);
        assert_eq!(idx::u64(&powers, 8), 0x7_8000_0000);
        assert_eq!(idx::u32(&powers, 20), 24_620);

        (*node).gpus.facts_mut(gp104).unwrap().props.is_virtual = true;
        fixture_mmio_set(0x9400, 0xa000_0000);
        update_live_telemetry(pci, 0, None, Some(26_000), None, true);
        let log = (*node).gpus.power_log(gp104).unwrap();
        assert_eq!(log.reply(&mut powers).0, 0);
        assert_eq!(idx::u32(&powers, 4), 16);

        nv_rs_test_link_caps_arm(false);
        nv_rs_test_pci_gpu_id_set(u32::MAX);
        fixture_mmio_disable();
        fixture_pci_close(pci);
    }
}

/// The live telemetry takes the shared thermal PWM pair as the fan speed, but not on a GV100, whose fan is not on
/// that pair. The GV100 words were read under stock: a Quadro with a turning fan and a passive Tesla. Both show a
/// valid "0 %".
#[cfg(test)]
#[cfg(all(not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn the_shared_pwm_pair_is_a_fan_speed_on_every_chip_but_gv100() {
    use nv_rs_core::rmapi::{
        nvml_ctrl::{fan_cooler_get_info_with_pmu, fan_cooler_get_status_with_pmu},
        r620_translate::{SIZE_580_FAN_COOLER_INFO, SIZE_580_FAN_COOLER_STATUS},
    };
    unsafe extern "C" {
        fn fixture_pci_create() -> *mut core::ffi::c_void;
        fn fixture_pci_close(pci: *mut core::ffi::c_void) -> i32;
        fn fixture_mmio_enable();
        fn fixture_mmio_disable();
        fn fixture_mmio_set(offset: u64, value: u32);
        fn fixture_mmio_get(offset: u64) -> u32;
        fn fixture_mmio_after_reads(offset: u64, reads: u32, value: u32);
        fn fixture_mmio_after_reads_second(offset: u64, reads: u32, value: u32);
        fn nv_rs_test_link_caps_arm(armed: bool);
    }
    const GV100: u32 = 0x1400_00a1;
    /// Stands in both registers of the pair until they are read.
    const UNREAD: u32 = 0xffff_ffff;
    /// An empty cooler mask and NOT_SUPPORTED, as stock answers for a board without a fan.
    const NO_FAN: (u32, u32) = (0, 0x56);
    let test_node = test_rmapi_node();
    let node = test_node.node;
    // The cooler mask of GET_INFO and the status of GET_STATUS for cooler 0.
    let controls = |facts: &nv_rs_core::rmapi::gpu::GpuFacts| {
        let pwm = facts.live_fan_pwm_fxp16;
        let (identity, pmu) = (facts.live_fan_cooler_identity, facts.live_fan_pmu_status);
        let mut info = [0u8; SIZE_580_FAN_COOLER_INFO];
        assert_eq!(fan_cooler_get_info_with_pmu(pwm, identity, pmu, &mut info).0, 0);
        let mut row = [0u8; SIZE_580_FAN_COOLER_STATUS];
        row[4] = 1;
        let status = fan_cooler_get_status_with_pmu(pwm, identity, pmu, &mut row).0;
        (nv_rs_core::le::idx::u32(&info, 8), status)
    };
    // Device, PMC_BOOT_0 and the words at 0x118f10 and 0x118f14.
    let boards = [
        (0x1dba, GV100, 0x1900_03e8, 0x2c6),
        (0x1db4, GV100, 0x0100_00d8, 0),
        (0x17c8, 0x1200_00a1, 0, 0),
        (0x15f8, 0x1300_00a1, 0, 0),
        (0x1b06, 0x1320_00a1, 0, 0),
    ];
    // SAFETY: the serial kernel-unit test owns the node, the fixture and its PCI handle; no reference into the node
    // is held across a call that borrows it.
    unsafe {
        let pci = fixture_pci_create();
        nv_rs_test_link_caps_arm(true);
        for (bus, (device, boot0, sci_period, sci_duty)) in (4..).zip(boards) {
            let gpu_id = add_test_gpu(node, bus, device, boot0);
            nv_rs_test_pci_gpu_id_set(gpu_id);
            let facts = || (*node).gpus.facts_mut(gpu_id).unwrap();
            activate_live_fan_slot_locked(facts(), gpu_id);
            assert_eq!(controls(facts()), NO_FAN, "{device:#x} before the first tick");
            // What the ROM says about a cooler, or `None` if it could not be read.
            for built in [Some(true), None, Some(false)] {
                for (duty, level) in [(0, 0), (0x6c, 0x8000)] {
                    facts().vbios_fan_cooler_built = built;
                    fixture_mmio_enable();
                    fixture_mmio_set(0x11_8f10, sci_period);
                    fixture_mmio_set(0x11_8f14, sci_duty);
                    fixture_mmio_set(0x2_00d8, UNREAD);
                    fixture_mmio_set(0x2_00dc, UNREAD);
                    fixture_mmio_after_reads(0x2_00d8, 1, 0x0100_00d8);
                    fixture_mmio_after_reads_second(0x2_00dc, 1, duty);
                    update_live_telemetry(pci, 0, None, None, None, true);
                    let polled = boot0 != GV100 && built != Some(false);
                    let case = std::format!("{device:#x} {built:?} {duty:#x}");
                    assert_eq!(facts().live_fan_pwm_fxp16, polled.then_some(level), "{case}");
                    let pair = (fixture_mmio_get(0x2_00d8), fixture_mmio_get(0x2_00dc));
                    let expected = if polled { (0x0100_00d8, duty) } else { (UNREAD, UNREAD) };
                    assert_eq!(pair, expected, "{case}");
                    assert_eq!(controls(facts()), if polled { (1, 0) } else { NO_FAN }, "{case}");
                }
            }
            if boot0 == GV100 {
                // A speed that the runtime worker published outlives the tick.
                let generation = facts().live_fan_gen;
                let status = Err(NvStatus::NOT_SUPPORTED);
                assert!(live_fan::publish_live_fan_status(gpu_id, generation, Some(0x4000), status));
                sync_live_fan_state(&mut *test_node.node);
                update_live_telemetry(pci, 0, None, None, None, true);
                assert_eq!(facts().live_fan_pwm_fxp16, Some(0x4000));
            }
            clear_live_fan_slot(Some(facts()), gpu_id);
        }
        nv_rs_test_link_caps_arm(false);
        nv_rs_test_pci_gpu_id_set(u32::MAX);
        fixture_mmio_disable();
        fixture_pci_close(pci);
    }
}

/// Returns the VBIOS-discovered INA3221 configuration for `pci`, acquiring
/// `nv_rs_rmapi_node_lock` (after the caller's `nv_rs_rm_api_lock`) so concurrent
/// GPU removal cannot race with reading `node.gpus`.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) unsafe fn legacy_ina3221_config(
    pci: *mut core::ffi::c_void,
) -> Option<nv_rs_core::rmapi::nvml_ctrl::VbiosIna3221> {
    // SAFETY: A non-null PCI handle is live by contract. The caller holds the RM API lock
    // and the node lock protects the facts read.
    unsafe {
        if pci.is_null() {
            return None;
        }
        let gpu_id = nv_rs_pci_gpu_id(pci);
        if gpu_id == u32::MAX {
            return None;
        }
        nv_rs_rmapi_node_lock();
        let cfg = if RMAPI_NODE_PTR.is_null() {
            None
        } else {
            (*RMAPI_NODE_PTR)
                .gpus
                .facts(gpu_id)
                .and_then(|f| f.vbios_ina3221)
        };
        nv_rs_rmapi_node_unlock();
        cfg
    }
}

/// Collects live retired VRAM page addresses and reserved user-VRAM ranges for `gpu_id`
/// from an already-locked `Node`. Fails closed (`false`) unless `pbl_status(gpu_id)` is
/// `NvStatus::OK` and `facts.video` is `Some` with valid bounds, preserving verified empty
/// retired-page lists while rejecting unreadable/unknown PBLs or missing video bounds.
#[cfg(not(nv_rs_edu_guest))]
fn collect_legacy_pmu_i2c_carve_constraints(
    node: &Node,
    gpu_id: u32,
    retired_pages: &mut crate::kernel_vec::KernelVec<u64>,
    reserved_ranges: &mut crate::kernel_vec::KernelVec<nv_rs_core::gpu::pmu_i2c::ReservedRange>,
) -> bool {
    let Some(facts) = node.gpus.facts(gpu_id) else {
        return false;
    };
    if node.gpus.pbl_status(gpu_id) != nv_rs_abi::NvStatus::OK {
        return false;
    }
    let Some(video) = facts.video else {
        return false;
    };
    let Some(bytes) = video
        .last
        .checked_sub(video.base)
        .and_then(|span| span.checked_add(1))
    else {
        return false;
    };
    if reserved_ranges
        .push(nv_rs_core::gpu::pmu_i2c::ReservedRange {
            base: video.base,
            bytes,
        })
        .is_none()
    {
        return false;
    }
    for &(rgpu, page_base) in node.classes.memory.retired_pages() {
        if rgpu == gpu_id && retired_pages.push(page_base).is_none() {
            return false;
        }
    }
    true
}

/// Collects live retired VRAM page addresses and reserved user-VRAM ranges for `pci` so
/// `gp104_pmu_i2c::Session::start` validates its top-VRAM carve against live memory state.
/// Returns `false` (fail closed) if the GPU's live RM facts or retired-page table cannot be
/// queried or if copying the constraints fails.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn legacy_pmu_i2c_carve_constraints(
    pci: *mut core::ffi::c_void,
    retired_pages: &mut crate::kernel_vec::KernelVec<u64>,
    reserved_ranges: &mut crate::kernel_vec::KernelVec<nv_rs_core::gpu::pmu_i2c::ReservedRange>,
) -> bool {
    // SAFETY: A non-null PCI handle is live by contract. The caller holds the RM API lock
    // and the node lock protects the facts and memory-class reads.
    unsafe {
        if pci.is_null() {
            return false;
        }
        let gpu_id = nv_rs_pci_gpu_id(pci);
        if gpu_id == u32::MAX {
            return false;
        }
        nv_rs_rmapi_node_lock();
        let ok = if RMAPI_NODE_PTR.is_null() {
            false
        } else {
            collect_legacy_pmu_i2c_carve_constraints(
                &*RMAPI_NODE_PTR,
                gpu_id,
                retired_pages,
                reserved_ranges,
            )
        };
        nv_rs_rmapi_node_unlock();
        ok
    }
}

#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn legacy_pmu_i2c_carve_constraints_requires_ok_pbl_status() {
    let _pool = lock_test_engine_pool();
    let test_node = test_rmapi_node();
    // SAFETY: `test_node` exclusively owns the `Node` allocation and `_pool` serializes
    // access to `INFOROM_SCAN_SCRATCH` for the duration of the test.
    unsafe {
        let gpu_id = add_test_gpu(test_node.node, 0x01, 0x1bb3, 0x1340_00a1);
        let node = &mut *test_node.node;
        let facts = node.gpus.facts_mut(gpu_id).unwrap();
        facts.video = Some(nv_rs_core::rmapi::memory::VideoRegion {
            base: 0x1_fe00_0000,
            last: 0x1_feff_ffff,
        });

        // Unread PBL (default NOT_READ) must fail closed even with an empty exclusion list.
        let mut retired = crate::kernel_vec::AutoKernelVec(crate::kernel_vec::KernelVec::new());
        let mut reserved = crate::kernel_vec::AutoKernelVec(crate::kernel_vec::KernelVec::new());
        assert!(!collect_legacy_pmu_i2c_carve_constraints(
            node,
            gpu_id,
            &mut retired.0,
            &mut reserved.0,
        ));

        // Failed PBL read must also fail closed.
        let mut failed_pbl = nv_rs_core::gpu::vbios_devinit::PblEntries::EMPTY;
        failed_pbl.status = nv_rs_abi::NvStatus(0x28);
        node.gpus.set_pbl_entries(gpu_id, &failed_pbl);
        assert!(!collect_legacy_pmu_i2c_carve_constraints(
            node,
            gpu_id,
            &mut retired.0,
            &mut reserved.0,
        ));

        // Verified empty PBL (status == OK) succeeds and preserves the empty retired-page list.
        let mut ok_pbl = nv_rs_core::gpu::vbios_devinit::PblEntries::EMPTY;
        ok_pbl.status = nv_rs_abi::NvStatus::OK;
        node.gpus.set_pbl_entries(gpu_id, &ok_pbl);
        assert!(collect_legacy_pmu_i2c_carve_constraints(
            node,
            gpu_id,
            &mut retired.0,
            &mut reserved.0,
        ));
        assert!(retired.0.as_slice().is_empty());
        assert_eq!(reserved.0.as_slice().len(), 1);
        assert_eq!(reserved.0.as_slice()[0].base, 0x1_fe00_0000);
        assert_eq!(reserved.0.as_slice()[0].bytes, 0x0100_0000);

        // Verified non-empty PBL ingested through `apply_live_inforom_retired_pages` returns the
        // retired page addresses alongside reserved ranges.
        let scratch = &mut *ptr::addr_of_mut!(INFOROM_SCAN_SCRATCH);
        scratch.pbl = nv_rs_core::gpu::vbios_devinit::PblEntries::EMPTY;
        scratch.pbl.status = nv_rs_abi::NvStatus::OK;
        scratch.pbl.count = 1;
        scratch.pbl.ecc_on[0] = 0x1_ffc0_0;
        scratch.pbl.ecc_off[0] = 0x1_ffc0_0;
        assert_eq!(
            apply_live_inforom_retired_pages(node, gpu_id, Some(true), ptr::null_mut(), false),
            Ok(())
        );
        let mut retired2 = crate::kernel_vec::AutoKernelVec(crate::kernel_vec::KernelVec::new());
        let mut reserved2 = crate::kernel_vec::AutoKernelVec(crate::kernel_vec::KernelVec::new());
        assert!(collect_legacy_pmu_i2c_carve_constraints(
            node,
            gpu_id,
            &mut retired2.0,
            &mut reserved2.0,
        ));
        assert_eq!(retired2.0.as_slice(), &[0x1_ffc0_0000]);
        assert_eq!(reserved2.0.as_slice().len(), 1);

        // Missing `facts.video` (`None`) must fail closed even when PBL status is OK.
        node.gpus.facts_mut(gpu_id).unwrap().video = None;
        let mut retired_none =
            crate::kernel_vec::AutoKernelVec(crate::kernel_vec::KernelVec::new());
        let mut reserved_none =
            crate::kernel_vec::AutoKernelVec(crate::kernel_vec::KernelVec::new());
        assert!(!collect_legacy_pmu_i2c_carve_constraints(
            node,
            gpu_id,
            &mut retired_none.0,
            &mut reserved_none.0,
        ));

        // Malformed video bounds (`last < base` or full-range overflow) must fail closed.
        for bad_video in [
            nv_rs_core::rmapi::memory::VideoRegion {
                base: 0x1_fe00_0000,
                last: 0x1_fdff_ffff,
            },
            nv_rs_core::rmapi::memory::VideoRegion {
                base: 0,
                last: u64::MAX,
            },
        ] {
            node.gpus.facts_mut(gpu_id).unwrap().video = Some(bad_video);
            let mut retired_bad =
                crate::kernel_vec::AutoKernelVec(crate::kernel_vec::KernelVec::new());
            let mut reserved_bad =
                crate::kernel_vec::AutoKernelVec(crate::kernel_vec::KernelVec::new());
            assert!(!collect_legacy_pmu_i2c_carve_constraints(
                node,
                gpu_id,
                &mut retired_bad.0,
                &mut reserved_bad.0,
            ));
        }
    }
}

#[cfg(not(nv_rs_edu_guest))]
unsafe fn read_p4_ce_topology(
    pci: *mut core::ffi::c_void,
) -> Option<nv_rs_core::rmapi::providers::kernel_ce::Gp104Topology> {
    use nv_rs_core::{mmu::engine_discovery::Topology, rmapi::providers::kernel_ce::Gp104Topology};
    let scratch = crate::nvdec_bringup::Storage::zeroed(core::mem::size_of::<Topology>())
        .filter(|storage| storage.aligned_for::<Topology>())?;
    // All-zero is a valid empty Topology. The allocation is exclusive and outlives the read.
    let table = unsafe { scratch.pointer.cast::<Topology>().as_mut() };
    unsafe { crate::gpu::with_pci_registers(pci, |io| Gp104Topology::read(io, table).ok()) }
}

/// Why [`activate_legacy_runtime`] failed: `error` is what to return, and `retirement` says whether
/// this GPU's engines are known to have stopped. Until they are, a PGRAPH reset could cut off live
/// work.
#[cfg(not(nv_rs_edu_guest))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LegacyActivationFailure {
    pub(crate) error: i32,
    pub(crate) retirement: Result<(), i32>,
}

#[cfg(not(nv_rs_edu_guest))]
impl LegacyActivationFailure {
    /// Refused before any engine was touched.
    fn before_start(error: i32) -> Self {
        Self {
            error,
            retirement: Ok(()),
        }
    }

    /// The engine pool refused `gpu_id`. It starts nothing when it does, but one reason to refuse
    /// is an earlier session whose engines it could not confirm stopped.
    fn from_engines(error: i32, engines: &LiveEnginePool, gpu_id: u32) -> Self {
        Self {
            error,
            retirement: if engines.has_retained_recovery(gpu_id) {
                Err(error)
            } else {
                Ok(())
            },
        }
    }
}

/// Activates a Maxwell (`GM107`–`GM206`) or Pascal (`GP100`–`GP108`) pre-GSP live engine
/// using real hardware-probed `vram_bytes` (`_nv041678rm`: `0x1183a4 << 20`).
///
/// # Safety
/// `pci` is a live PCI handle. Caller holds the RM API lock and may take the node lock.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn activate_legacy_runtime(
    pci: *mut core::ffi::c_void,
    profile: &'static nv_rs_core::gpu::legacy_hal::chip::ChipProfile,
    main_ctx_size: u64,
    vram_bytes: u64,
    vram_probed: bool,
    gp104_fb: Option<crate::devinit_bringup::Gp104FramebufferFacts>,
) -> Result<(), LegacyActivationFailure> {
    if profile.id.is_kepler() {
        // The pre-GSP boot path refuses Kepler; keep this entry fail-closed too.
        return Err(LegacyActivationFailure::before_start(-95));
    }
    // SAFETY: The runtime worker holds the RM API lock, which keeps the node and PCI
    // registration live; the node guard serializes the facts and engine borrows, and only
    // owned snapshots cross the unlock.
    unsafe {
        let node_guard = RmapiNodeLockGuard::acquire();
        let node_ptr = RMAPI_NODE_PTR;
        if node_ptr.is_null() {
            return Err(LegacyActivationFailure::before_start(-19));
        }
        let node = node_ptr;
        let gpu_id = nv_rs_pci_gpu_id(pci);
        if gpu_id == u32::MAX {
            return Err(LegacyActivationFailure::before_start(-19));
        }
        // The caller measured this size and clamped it to `vram_limit_mb`.
        let total_vram = vram_bytes;
        let engines = &mut *ptr::addr_of_mut!(LIVE_ENGINES);
        if let Err(error) = engines.activate_legacy(
            gpu_id,
            pci,
            profile,
            main_ctx_size,
            total_vram,
            vram_probed,
        ) {
            return Err(LegacyActivationFailure::from_engines(error, engines, gpu_id));
        }
        let pes_masks = engines
            .by_gpu_mut(gpu_id)
            .and_then(|engine| engine.gp100_pes_masks());
        let (_legacy_cursor, legacy_floor, legacy_video_last) =
            nv_rs_core::mmu::vram::legacy_vram_window(profile.id, total_vram);
        // The RM user heap stops below the UVM bridge's PMA window, if the window is on.
        let (legacy_video_last, legacy_pma_base, legacy_pma_limit) =
            nv_rs_core::mmu::vram::uvm_pma_layout(
                nv_rs_uvm_pma_window_enabled(),
                legacy_floor,
                legacy_video_last,
            );
        let mut legacy_uuid = [0u8; 16];
        let mut legacy_pci_dev_id = 0u32;
        let mut bios = None;
        let mut decoded_thermal_device = None;
        let mut decoded_thermal_policy = None;
        let mut decoded_thermal_channel = None;
        let mut legacy_arch = if profile.id.is_pascal() {
            0x130u32
        } else {
            0x120u32
        };
        let mut legacy_impl = 0u32;
        let mut legacy_ecc = false;
        let rd = |off: u64| -> u32 {
            let mut v = 0u32;
            let _ = nv_rs_pci_read32(pci, off, &mut v);
            v
        };
        let try_rd = |off: u64| -> Option<u32> {
            let mut v = 0u32;
            if nv_rs_pci_read32(pci, off, &mut v) != 0 {
                return None;
            }
            Some(v)
        };
        let mut inforom_seed = None;
        if let Some(facts) = (&mut *node).gpus.facts_mut(gpu_id) {
            if facts.pci_device_id == 0x1bb3_10de && matches!(facts.arch(), [0x130, 4, _]) {
                facts.gp104_topology = read_p4_ce_topology(pci);
            }
            facts.video = Some(nv_rs_core::rmapi::memory::VideoRegion {
                base: 0,
                last: legacy_video_last,
            });
            facts.vram_total_bytes = total_vram;
            facts.gr_pes = pes_masks;
            facts.uuid = nv_rs_core::rmapi::gpu::try_compute_gpu_uuid_from_fuses(try_rd)
                .unwrap_or([core::hint::black_box(0u8); 16]);
            // GP100 uses dedicated thermal channel handlers (`thermal_channel_info_gp100` /
            // `thermal_channel_status_gp100`), so pass `None` for `thermal_channel` to avoid
            // replacing a valid ACPI thermal-device table with a PROM pair on GP100.
            let thermal_channel_slot =
                (!matches!(facts.arch(), [0x130, 0, _])).then_some(&mut decoded_thermal_channel);
            bios = read_legacy_vbios_facts(
                pci,
                facts,
                gpu_id,
                rd,
                try_rd,
                Some(&mut decoded_thermal_device),
                Some(&mut decoded_thermal_policy),
                thermal_channel_slot,
            );
            inforom_seed = seed_legacy_inforom(facts, gpu_id, pci, try_rd);
        }
        // The read is long and must not hold the node lock: this call gives the guard back.
        let relocked = read_legacy_inforom(node_guard, node, gpu_id, pci, inforom_seed, try_rd);
        // The second facts section must not give another registration the register reads of this
        // device, or the PBL pages of an earlier scan. The engine in the pool is still the one
        // made above: another activation needs the RM API lock, so end this one the usual way.
        let node_guard = match relocked {
            Ok(guard) => guard,
            Err(err) => {
                return Err(LegacyActivationFailure {
                    error: err,
                    retirement: deactivate_runtime(pci),
                });
            }
        };
        // The guard covers the second facts section and the engine reads; it is dropped again
        // before the publications that take it themselves (`publish_bios_version`,
        // `publish_vbios_thermal_device`, `flush_gpu_cache`).
        if let Some(facts) = (&mut *node).gpus.facts_mut(gpu_id) {
            refresh_ecc_modes(facts, ecc_report_disabled(), try_rd);
            // Read NV_PFB_FBPA_ECC_CONTROL (0x9a_050c, same register as attach slot 22)
            // for both Maxwell and Pascal so UVM and the retired-page selector see the live ECC state.
            refresh_ecc_enabled(facts, pci);
            refresh_live_pdi_from_fuses(facts, &try_rd);
            refresh_live_fb_geometry(facts, &try_rd);
            if let Some(fb) = gp104_fb {
                facts.publish_gp104_fb_geometry(fb.ram_type, fb.geometry);
            }
            let gen_id = crate::gpu_registry::generation_for_pci(pci).unwrap_or(0);
            set_live_ecc_expected_mask(gpu_id, gen_id, facts.known_live_ecc_subp_mask());
            facts.l2_layout = nv_rs_core::rmapi::l2_layout::L2Layout::read(facts.arch()[0], try_rd);
            facts.thermal_event_regs = if profile.id.is_pascal() {
                nv_rs_core::rmapi::nvml_ctrl::ThermalEventRegs::read_with(try_rd)
            } else {
                None
            };
            facts.maxwell_thermal_limits =
                nv_rs_core::rmapi::maxwell_therm::MaxwellThermalLimits::read(
                    facts.arch()[0],
                    try_rd,
                );
            facts.gm107_video_is_sys2clk =
                nv_rs_core::gpu::maxwell_clock::gm107_video_is_sys2clk(facts.arch(), try_rd);
            refresh_live_pcie_link_caps(facts, pci);
            populate_live_inforom(gpu_id, pci, &mut facts.props);
            legacy_uuid = facts.uuid;
            legacy_pci_dev_id = facts.pci_device_id;
            let [arch, imp, _] = facts.arch();
            if arch != 0 {
                legacy_arch = arch;
                legacy_impl = imp;
            }
            legacy_ecc = facts.ecc_enabled;
        }
        let (legacy_ecc_enabled, flash_list) = (&*node)
            .gpus
            .facts(gpu_id)
            .map_or((None, false), |f| (f.known_ecc_enabled(), f.has_flash_page_list()));
        let retired_pages =
            apply_live_inforom_retired_pages(&mut *node, gpu_id, legacy_ecc_enabled, pci, flash_list);
        let has_pascal_userd_bar1 = (&*ptr::addr_of!(LIVE_ENGINES))
            .by_gpu(gpu_id)
            .is_some_and(|engine| engine.has_pascal_userd_bar1());
        if retired_pages.is_ok()
            && let Some(facts) = (&mut *node).gpus.facts_mut(gpu_id)
        {
            activate_live_fan_slot_locked(facts, gpu_id);
            if let Some(log) = (&mut *node).gpus.clock_log_mut(gpu_id) {
                log.clear();
            }
            if let Some(log) = (&mut *node).gpus.power_log_mut(gpu_id) {
                log.clear();
            }
            if let Some(log) = (&mut *node).gpus.util_log_mut(gpu_id) {
                log.clear();
            }
        }
        drop(node_guard);
        let is_gp100 = profile.id == nv_rs_core::gpu::legacy_hal::chip::ChipId::Gp100;
        if let Err(err) = retired_pages {
            publish_vbios_thermal_device(node_ptr, gpu_id, None);
            publish_vbios_thermal_policy(node_ptr, gpu_id, None);
            publish_vbios_thermal_channel(node_ptr, gpu_id, None, !is_gp100);
            return Err(LegacyActivationFailure {
                error: err,
                retirement: deactivate_runtime(pci),
            });
        }
        publish_bios_version(node_ptr, gpu_id, bios);
        publish_vbios_thermal_device(
            node_ptr,
            gpu_id,
            decoded_thermal_device.as_ref().map(|storage| {
                // SAFETY: `storage` was zeroed, aligned, and initialized as `VbiosThermalDevice`.
                &*storage
                    .pointer
                    .cast::<nv_rs_core::rmapi::nvml_ctrl::VbiosThermalDevice>()
                    .as_ptr()
            }),
        );
        publish_vbios_thermal_policy(
            node_ptr,
            gpu_id,
            decoded_thermal_policy.as_ref().map(VbiosThermalPolicyStorage::as_ref),
        );
        publish_vbios_thermal_channel(
            node_ptr,
            gpu_id,
            decoded_thermal_channel.as_ref().map(|storage| {
                // SAFETY: `storage` was zeroed, aligned, and initialized as `VbiosThermalChannel`.
                &*storage
                    .pointer
                    .cast::<nv_rs_core::rmapi::nvml_ctrl::VbiosThermalChannel>()
                    .as_ptr()
            }),
            !is_gp100,
        );
        flush_gpu_cache(node_ptr, gpu_id);
        let legacy_family = nv_rs_core::gpu::chip_arch::ArchFamily::from_boot0_arch(legacy_arch)
            .unwrap_or(if profile.id.is_pascal() {
                nv_rs_core::gpu::chip_arch::ArchFamily::Pascal
            } else {
                nv_rs_core::gpu::chip_arch::ArchFamily::Maxwell2
            });
        let (legacy_pdev_cookie, legacy_bar0_vaddr) = pci_dev_and_bar0_vaddr(pci);
        crate::uvm_interface_ffi::register_live_legacy_gpu(
            gpu_id,
            legacy_uuid,
            legacy_pci_dev_id,
            total_vram,
            legacy_family,
            legacy_arch,
            legacy_impl,
            legacy_ecc,
            legacy_pdev_cookie,
            legacy_bar0_vaddr,
            (legacy_pma_base, legacy_pma_limit),
        );
        crate::modeset_ffi::register_live_gpu(gpu_id);
        if has_pascal_userd_bar1 {
            nv_rs_rmapi_runtime_userd_ready(gpu_id, false);
        }
    }
    Ok(())
}

#[cfg(not(nv_rs_edu_guest))]
unsafe fn with_runtime_bar1_engines<T>(run: impl FnOnce(&mut LiveEnginePool) -> T) -> T {
    unsafe { nv_rs_rm_api_unlock() };
    let result = with_uvm_backing(|engines, _| run(engines));
    unsafe { nv_rs_rm_api_lock() };
    result
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn reserve_runtime_bar1(pci: *mut core::ffi::c_void) -> Result<usize, i32> {
    crate::irq::retry_deferred_cold_irq_closes_for_pci(pci)?;
    let gpu_id = unsafe { nv_rs_pci_gpu_id(pci) };
    if gpu_id == u32::MAX {
        return Err(-19);
    }
    let generation = crate::gpu_registry::generation_for_pci(pci).ok_or(-19)?;
    unsafe { with_runtime_bar1_engines(|engines| engines.reserve_runtime_bar1(gpu_id, generation)) }
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn complete_runtime_bar1(
    slot: usize,
    deferred: Option<crate::bar1_bringup::DeferredRuntimeHold>,
) {
    unsafe { with_runtime_bar1_engines(|engines| engines.complete_runtime_bar1(slot, deferred)) };
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn confirm_runtime_bar2_disabled(slot: usize) {
    unsafe { with_runtime_bar1_engines(|engines| engines.confirm_runtime_bar2_disabled(slot)) };
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn set_runtime_deferred_fifo_unload(
    slot: usize,
    unload: crate::fifo_bringup::DeferredFifoUnload,
) {
    // SAFETY: Caller holds the runtime teardown sequence while `slot` owns `deferred_bar1`.
    unsafe {
        with_runtime_bar1_engines(|engines| {
            engines.set_runtime_deferred_fifo_unload(slot, unload)
        })
    };
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn set_runtime_deferred_post_unload(slot: usize, skip_reset: bool) {
    // SAFETY: Caller holds the runtime teardown sequence while `slot` owns `deferred_bar1`.
    unsafe {
        with_runtime_bar1_engines(|engines| {
            engines.set_runtime_deferred_post_unload(slot, skip_reset)
        })
    };
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn deactivate_runtime_gpu(gpu_id: u32, engines: &mut LiveEnginePool) -> bool {
    let gsp_retired = crate::gsp_bringup::teardown_gsp_rm(gpu_id);
    let engines_retired = engines.deactivate_gpu(gpu_id);
    gsp_retired && engines_retired
}

/// Deactivates the live GV100/legacy/GSP-RM engine before teardown.
///
/// # Safety
/// Drops `nv_rs_rm_api_lock`, runs `op` under `nv_rs_rmapi_node_lock`, and re-acquires
/// `nv_rs_rm_api_lock` in the same order as `deactivate_runtime` (preserving lock ordering with
/// `ga10x::open`).
///
/// # Safety
/// Caller holds `nv_rs_rm_api_lock` and no other locks.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn with_rmapi_node_lock_from_api(op: &mut dyn FnMut()) {
    // SAFETY: Caller holds `nv_rs_rm_api_lock` and no other locks; releasing it around
    // `nv_rs_rmapi_node_lock` preserves lock ordering with `ga10x::open`.
    unsafe {
        nv_rs_rm_api_unlock();
        nv_rs_rmapi_node_lock();
    }
    op();
    // SAFETY: Balances the `nv_rs_rmapi_node_lock` and `nv_rs_rm_api_unlock` calls above.
    unsafe {
        nv_rs_rmapi_node_unlock();
        nv_rs_rm_api_lock();
    }
}

/// Caller holds `nv_rs_rm_api_lock` (e.g. `ApiGuard`). Releases `nv_rs_rm_api_lock` before
/// acquiring `nv_rs_rmapi_lock` to preserve lock ordering with `ga10x::open`, then re-acquires
/// `nv_rs_rm_api_lock` before returning so the caller's guard remains balanced.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) unsafe fn deactivate_runtime(pci: *mut core::ffi::c_void) -> Result<(), i32> {
    // SAFETY: The caller holds the RM API lock and provides a live PCI handle. The node lock
    // serializes node and engine access while the RM API lock is released.
    unsafe {
        let gpu_id = nv_rs_pci_gpu_id(pci);
        if gpu_id != u32::MAX {
            nv_rs_rm_api_unlock();
            nv_rs_rmapi_revoke_runtime_userd(gpu_id, false);
            nv_rs_rmapi_node_lock();
            #[cfg(not(nv_rs_edu_guest))]
            crate::gp102_events::release_stopped(pci);
            let node_ptr = RMAPI_NODE_PTR;
            if !node_ptr.is_null() {
                let node = &mut *node_ptr;
                if node
                    .classes
                    .retire_eviction(&mut KernelOs, &mut *ptr::addr_of_mut!(LIVE_ENGINES), gpu_id)
                    .is_err()
                    // A removed GPU gets no other try: below, or in `retire_removed_pci_engine`, its stop is confirmed.
                    && !nv_rs_pci_is_removed(pci)
                {
                    nv_rs_rmapi_node_unlock();
                    nv_rs_rm_api_lock();
                    return Err(-5);
                }
                node.classes.channels.clear_deferred_instances(gpu_id);
                node.recover_mem_mapper_map_pins(
                    &mut KernelOs,
                    &mut *ptr::addr_of_mut!(LIVE_ENGINES),
                    gpu_id,
                    false,
                );
                // Release kernel `ioremap_wc` dynamic BAR1 mappings and remove stale dynamic
                // BAR1 mapping records before hardware teardown reclaims the BAR1 aperture,
                // so a later re-activation can neither alias a stale kernel `ioremap` nor
                // collide with recycled cookies/addresses.
                node.classes
                    .memory
                    .release_bar1_mappings_for_gpu(&mut KernelOs, gpu_id);
            }
            // Its engine made the eviction copies; those of a GPU with GSP firmware end in `on_ga10x_dma_quiesced`.
            let gv100 = (*ptr::addr_of!(LIVE_ENGINES))
                .by_gpu(gpu_id)
                .is_some_and(|e| e.arch_mode == crate::rmapi_engine::EngineArchMode::VoltaGv100);
            let retired = deactivate_runtime_gpu(gpu_id, &mut *ptr::addr_of_mut!(LIVE_ENGINES));
            #[cfg(all(not(nv_rs_edu_guest), not(feature = "host"), not(test)))]
            nv_rs_rmapi_purge_pgraph_rc_gpu(gpu_id);
            // The engine pool dropped these links above. A removed GPU has no facts any more, but
            // the GPUs that were linked to it still have theirs.
            if let Some(node) = node_ptr.as_mut() {
                node.gpus.drop_nvlinks_of(gpu_id);
                if retired && gv100 {
                    node.classes.release_stopped_evictions(&mut KernelOs, &mut *ptr::addr_of_mut!(LIVE_ENGINES), gpu_id);
                }
            }
            let mut facts = node_ptr
                .as_mut()
                .and_then(|node| node.gpus.facts_mut(gpu_id));
            if let Some(facts) = &mut facts {
                facts.gv100_gr_static_info_loaded = false;
                facts.video = None;
                facts.gp104_topology = None;
                facts.gr_pes = None;
                facts.maxwell_thermal_limits = None;
            }
            clear_live_fan_slot(facts, gpu_id);
            nv_rs_rmapi_node_unlock();
            nv_rs_rm_api_lock();
            if !retired {
                return Err(-5);
            }
            crate::uvm_interface_ffi::reclaim_retired_engine_backings();
        } else {
            #[cfg(not(nv_rs_edu_guest))]
            if crate::gp102_events::awaits_release(pci) {
                with_rmapi_node_lock_from_api(&mut || {
                    crate::gp102_events::release_stopped(pci);
                });
            }
        }
        Ok(())
    }
}

/// Issues an exact GV100 GPU MMU TLB invalidate (`0x100cb8/0x100cec/0x100cbc`) + FB flush
/// on `gpu_id` (or all active GPUs if `gpu_id == 0`). Caller must hold `nv_rs_rmapi_lock`.
/// False: a GA10x flush timed out, or this GPU is not on that path and the pre-GSP flush did
/// not succeed, so it may still walk entries just cleared.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn flush_gpu_tlb(gpu_id: u32, pdb_phys: u64) -> bool {
    // SAFETY: the caller holds `nv_rs_rmapi_lock`, under which the live engines are used.
    unsafe {
        if gpu_id == 0 {
            // Broadcast flush: invalidate both GSP-RM and Pre-GSP GPUs so mixed
            // Pre-GSP (GV100) + GSP-RM (Turing–Blackwell) hosts never skip either side (#127).
            crate::gsp_route::ga10x_flush_all();
            (&mut *ptr::addr_of_mut!(LIVE_ENGINES)).flush_gpu_tlb_all(pdb_phys);
            return true;
        }
        match crate::gsp_route::ga10x_flush(gpu_id, InvalidateMembar::Sys) {
            Some(ok) => ok,
            None => flush_gpu_tlb_checked(gpu_id, pdb_phys).is_ok(),
        }
    }
}

/// [`flush_gpu_tlb_checked_with`] the membar that is right after any change.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn flush_gpu_tlb_checked(
    gpu_id: u32,
    pdb_phys: u64,
) -> Result<(), nv_rs_abi::NvStatus> {
    // SAFETY: the same contract.
    unsafe { flush_gpu_tlb_checked_with(gpu_id, pdb_phys, InvalidateMembar::Sys) }
}

/// Checked TLB invalidate; caller holds `nv_rs_rmapi_lock`. `membar` is for GSP-RM GPUs
/// (`Ga10xMem::tlb_invalidate_with`): a pre-GSP GPU always waits for the accesses in flight.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) unsafe fn flush_gpu_tlb_checked_with(
    gpu_id: u32,
    pdb_phys: u64,
    membar: InvalidateMembar,
) -> Result<(), nv_rs_abi::NvStatus> {
    use nv_rs_core::rmapi::status;

    match crate::gsp_route::ga10x_flush(gpu_id, membar) {
        Some(true) => Ok(()),
        Some(false) => Err(status::TIMEOUT),
        None => unsafe { &mut *ptr::addr_of_mut!(LIVE_ENGINES) }
            .by_gpu_mut(gpu_id)
            .ok_or(status::INVALID_STATE)?
            .flush_tlb_checked(pdb_phys),
    }
}

/// Evicts GPU L2 system-memory lines for a pre-GSP GPU (`gpu_id`) before mapping GPU-cacheable
/// external system memory (`nvUvmInterfaceGetExternalAllocPtes` -> `_nv046777rm` -> `_nv041642rm`
/// -> `kmemsysCacheOp(FB_CACHE_SYSTEM_MEMORY, FB_CACHE_EVICT)` on Maxwell–Volta). Returns `Ok(())`
/// for GSP-RM GPUs (tracked separately in `#1941`/`#1010`) and fails closed with
/// `status::INVALID_STATE` when a pre-GSP engine is absent. Caller must hold `nv_rs_rmapi_lock`
/// with no active borrow of `LIVE_ENGINES`.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) unsafe fn evict_sysmem_from_l2(gpu_id: u32) -> Result<(), nv_rs_abi::NvStatus> {
    use nv_rs_core::rmapi::status;

    if crate::gsp_route::ga10x_gpu(gpu_id) {
        return Ok(());
    }
    // SAFETY: caller holds `nv_rs_rmapi_lock` with no active borrow of `LIVE_ENGINES`.
    unsafe { &mut *ptr::addr_of_mut!(LIVE_ENGINES) }
        .by_gpu_mut(gpu_id)
        .ok_or(status::INVALID_STATE)?
        .evict_sysmem_from_l2(gpu_id)
}

#[cfg(nv_rs_edu_guest)]
pub(crate) unsafe fn evict_sysmem_from_l2(_gpu_id: u32) -> Result<(), nv_rs_abi::NvStatus> {
    Ok(())
}

/// [`flush_gpu_tlb`] for a caller that must know the invalidate completed: `true` when it issued at least one
/// invalidate and every one completed; `false` when one timed out or a register access failed
/// (`gsp_route::ga10x_flush` gives `Some(false)`, `LiveEnginePool::flush_gpu_tlb_completed` `(true, false)`), or when
/// no GPU it drives matched `gpu_id`. Caller must hold `nv_rs_rmapi_lock`.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn flush_gpu_tlb_completed(gpu_id: u32, pdb_phys: u64) -> bool {
    // SAFETY: the caller holds `nv_rs_rmapi_lock`, under which the live engines are used.
    unsafe {
        let engines = &mut *ptr::addr_of_mut!(LIVE_ENGINES);
        if gpu_id == 0 {
            let (gsp_issued, gsp_completed) = crate::gsp_route::ga10x_flush_all();
            let (issued, completed) = engines.flush_gpu_tlb_completed(0, pdb_phys);
            return (gsp_issued || issued) && gsp_completed && completed;
        }
        if let Some(completed) = crate::gsp_route::ga10x_flush(gpu_id, InvalidateMembar::Sys) {
            return completed;
        }
        let (issued, completed) = engines.flush_gpu_tlb_completed(gpu_id, pdb_phys);
        issued && completed
    }
}

/// Non-blocking variant of [`flush_gpu_tlb`] for `.mmap` / `vm_ops->close` paths that hold
/// `mmap_lock` and cannot acquire `nv_rs_rmapi_lock` blocking without AB-BA inversion.
/// Returns `true` if the flush ran, or `false` if `nv_rs_rmapi_lock` was busy or the flush
/// timed out ([`flush_gpu_tlb`]) (caller defers).
#[cfg(all(not(test), not(nv_rs_edu_guest)))]
pub(crate) unsafe fn flush_gpu_tlb_trylock(gpu_id: u32, pdb_phys: u64) -> bool {
    // SAFETY: The caller permits taking the node lock. A successful trylock guards the flush.
    unsafe {
        let Some(node_guard) = RmapiNodeLockGuard::try_acquire() else {
            return false;
        };
        let flushed = flush_gpu_tlb(gpu_id, pdb_phys);
        drop(node_guard);
        flushed
    }
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn uvm_hw_create_vas(
    gpu_id: u32,
) -> Result<Option<(u64, u64, u64)>, nv_rs_abi::NvStatus> {
    unsafe {
        let _node_guard = RmapiNodeLockGuard::acquire();
        (&mut *ptr::addr_of_mut!(LIVE_ENGINES)).uvm_create_vas(gpu_id)
    }
}

#[cfg(nv_rs_edu_guest)]
pub(crate) unsafe fn uvm_hw_create_vas(
    _gpu_id: u32,
) -> Result<Option<(u64, u64, u64)>, nv_rs_abi::NvStatus> {
    Ok(None)
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn uvm_hw_map_range(
    gpu_id: u32,
    lifetime: u64,
    pde3: u64,
    pde0: u64,
    va_base: u64,
    phys_base: u64,
    bytes: u64,
    is_video: bool,
) -> Option<Result<(), nv_rs_abi::NvStatus>> {
    unsafe {
        let _node_guard = RmapiNodeLockGuard::acquire();
        (&mut *ptr::addr_of_mut!(LIVE_ENGINES))
            .uvm_engine_with_lifetime(gpu_id, lifetime)?
            .uvm_map_range(pde3, pde0, va_base, phys_base, bytes, is_video)
    }
}

#[cfg(nv_rs_edu_guest)]
pub(crate) unsafe fn uvm_hw_map_range(
    _gpu_id: u32,
    _lifetime: u64,
    _pde3: u64,
    _pde0: u64,
    _va_base: u64,
    _phys_base: u64,
    _bytes: u64,
    _is_video: bool,
) -> Option<Result<(), nv_rs_abi::NvStatus>> {
    None
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn uvm_hw_unmap_range(
    gpu_id: u32,
    lifetime: u64,
    pde3: u64,
    pde0: u64,
    va_base: u64,
    bytes: u64,
    extra_tlb_pde3: u64,
) -> nv_rs_abi::NvStatus {
    unsafe {
        let _node_guard = RmapiNodeLockGuard::acquire();
        match (&mut *ptr::addr_of_mut!(LIVE_ENGINES)).uvm_engine_with_lifetime(gpu_id, lifetime) {
            Some(eng) => eng.uvm_unmap_range(pde3, pde0, va_base, bytes, extra_tlb_pde3),
            None => nv_rs_core::rmapi::status::INVALID_STATE,
        }
    }
}

#[cfg(nv_rs_edu_guest)]
pub(crate) unsafe fn uvm_hw_unmap_range(
    _gpu_id: u32,
    _lifetime: u64,
    _pde3: u64,
    _pde0: u64,
    _va_base: u64,
    _bytes: u64,
    _extra_tlb_pde3: u64,
) -> nv_rs_abi::NvStatus {
    nv_rs_core::rmapi::status::OK
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn uvm_hw_map_pages(
    backing: UvmSysmemBacking,
    va_base: u64,
    page_phys: &[u64],
) -> Option<Result<(), nv_rs_abi::NvStatus>> {
    unsafe {
        let _node_guard = RmapiNodeLockGuard::acquire();
        (&mut *ptr::addr_of_mut!(LIVE_ENGINES))
            .uvm_engine_with_lifetime(backing.gpu_id, backing.lifetime)?
            .uvm_map_pages(backing.pde3, backing.pde0, va_base, page_phys)
    }
}

#[cfg(nv_rs_edu_guest)]
pub(crate) fn uvm_hw_map_pages(
    _backing: UvmSysmemBacking,
    _va_base: u64,
    _page_phys: &[u64],
) -> Option<Result<(), nv_rs_abi::NvStatus>> {
    None
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn uvm_retire_sysmem(
    backing: UvmSysmemBacking,
    va: u64,
    bytes: u64,
    active_pde3: u64,
) -> bool {
    unsafe {
        let _node_guard = RmapiNodeLockGuard::acquire();
        (&mut *ptr::addr_of_mut!(LIVE_ENGINES)).uvm_retire_sysmem(backing, va, bytes, active_pde3)
    }
}

#[cfg(nv_rs_edu_guest)]
pub(crate) fn uvm_retire_sysmem(
    _backing: UvmSysmemBacking,
    _va: u64,
    _bytes: u64,
    _active_pde3: u64,
) -> bool {
    true
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn uvm_hw_bind_ce_channel(
    gpu_id: u32,
    lifetime: u64,
    hw_chid: u32,
    pde3: u64,
    gpfifo_va: u64,
    gpfifo_entries: u32,
    userd_phys: u64,
) -> Result<u64, (nv_rs_abi::NvStatus, Option<u64>)> {
    unsafe {
        let _node_guard = RmapiNodeLockGuard::acquire();
        (&mut *ptr::addr_of_mut!(LIVE_ENGINES))
            .uvm_engine_with_lifetime(gpu_id, lifetime)
            .ok_or((nv_rs_core::rmapi::status::INVALID_STATE, None))?
            .uvm_bind_ce_channel(hw_chid, pde3, gpfifo_va, gpfifo_entries, userd_phys)
    }
}

#[cfg(nv_rs_edu_guest)]
pub(crate) unsafe fn uvm_hw_bind_ce_channel(
    _gpu_id: u32,
    _lifetime: u64,
    _hw_chid: u32,
    _pde3: u64,
    _gpfifo_va: u64,
    _gpfifo_entries: u32,
    _userd_phys: u64,
) -> Result<u64, (nv_rs_abi::NvStatus, Option<u64>)> {
    Err((nv_rs_core::rmapi::status::INVALID_STATE, None))
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn uvm_hw_submit_ce_runlist(
    gpu_id: u32,
    lifetime: u64,
    runlist: u32,
    entries: &[(u16, u16, u64, u64)],
) -> nv_rs_abi::NvStatus {
    with_uvm_backing(|engines, node| {
        #[cfg(test)]
        static EMPTY_RUNLISTS: nv_rs_core::rmapi::channel::Table =
            nv_rs_core::rmapi::channel::Table::new();

        let runlists: &dyn nv_rs_core::rmapi::channel::RunlistOwner = match node {
            Some(node) => &node.classes.channels,
            #[cfg(test)]
            None => &EMPTY_RUNLISTS,
            #[cfg(not(test))]
            None => return nv_rs_core::rmapi::status::INVALID_STATE,
        };
        match engines.uvm_engine_with_lifetime(gpu_id, lifetime) {
            Some(eng) => eng.uvm_submit_ce_runlist(runlist, entries, runlists),
            None => nv_rs_core::rmapi::status::INVALID_STATE,
        }
    })
}

#[cfg(nv_rs_edu_guest)]
pub(crate) unsafe fn uvm_hw_submit_ce_runlist(
    _gpu_id: u32,
    _lifetime: u64,
    _runlist: u32,
    _entries: &[(u16, u16, u64, u64)],
) -> nv_rs_abi::NvStatus {
    nv_rs_core::rmapi::status::OK
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn uvm_hw_disable_preempt_ce_channel(
    gpu_id: u32,
    lifetime: u64,
    hw_tsg_id: u32,
    hw_chid: u32,
    live: &[(u16, u16, u64, u64)],
    staying: usize,
) -> nv_rs_abi::NvStatus {
    unsafe {
        let _node_guard = RmapiNodeLockGuard::acquire();
        match (&mut *ptr::addr_of_mut!(LIVE_ENGINES)).uvm_engine_with_lifetime(gpu_id, lifetime) {
            Some(eng) => eng.uvm_disable_preempt_ce_channel(hw_tsg_id, hw_chid, live, staying),
            None => nv_rs_core::rmapi::status::INVALID_STATE,
        }
    }
}

#[cfg(nv_rs_edu_guest)]
pub(crate) unsafe fn uvm_hw_disable_preempt_ce_channel(
    _gpu_id: u32,
    _lifetime: u64,
    _hw_tsg_id: u32,
    _hw_chid: u32,
    _live: &[(u16, u16, u64, u64)],
    _staying: usize,
) -> nv_rs_abi::NvStatus {
    nv_rs_core::rmapi::status::OK
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn uvm_hw_finish_unbind_ce_channel(
    gpu_id: u32,
    lifetime: u64,
    hw_chid: u32,
) -> nv_rs_abi::NvStatus {
    unsafe {
        let _node_guard = RmapiNodeLockGuard::acquire();
        match (&mut *ptr::addr_of_mut!(LIVE_ENGINES)).uvm_engine_with_lifetime(gpu_id, lifetime) {
            Some(eng) => eng.uvm_finish_unbind_ce_channel(hw_chid),
            None => nv_rs_core::rmapi::status::INVALID_STATE,
        }
    }
}

#[cfg(nv_rs_edu_guest)]
pub(crate) unsafe fn uvm_hw_finish_unbind_ce_channel(
    _gpu_id: u32,
    _lifetime: u64,
    _hw_chid: u32,
) -> nv_rs_abi::NvStatus {
    nv_rs_core::rmapi::status::OK
}

/// The RM API lock precedes the node lock when both are needed.
pub(crate) struct RmapiNodeLockGuard(());

impl RmapiNodeLockGuard {
    /// # Safety
    /// The caller can sleep, observes RM lock order, and releases the guard on the same task.
    #[inline(always)]
    pub(crate) unsafe fn acquire() -> Self {
        // SAFETY: The caller permits a blocking acquisition in RM lock order.
        unsafe { nv_rs_rmapi_node_lock() };
        Self(())
    }

    /// # Safety
    /// The caller observes RM lock order and releases a successful guard on the same task.
    #[cfg(not(nv_rs_edu_guest))]
    #[inline(always)]
    pub(crate) unsafe fn try_acquire() -> Option<Self> {
        // SAFETY: The caller permits a non-blocking acquisition in RM lock order.
        if unsafe { nv_rs_rmapi_node_trylock() } != 0 {
            Some(Self(()))
        } else {
            None
        }
    }
}

impl Drop for RmapiNodeLockGuard {
    #[inline(always)]
    fn drop(&mut self) {
        // SAFETY: A guard is constructed only after acquiring the node mutex on this task.
        unsafe { nv_rs_rmapi_node_unlock() };
    }
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn on_irq_owner_closed(owner: *mut core::ffi::c_void) {
    if owner.is_null() {
        return;
    }
    // SAFETY: Caller is in sleepable IRQ close retirement context with no node lock held.
    let _node_guard = unsafe { RmapiNodeLockGuard::acquire() };
    // SAFETY: `RmapiNodeLockGuard` serialises all access to `LIVE_ENGINES`.
    unsafe { (&mut *ptr::addr_of_mut!(LIVE_ENGINES)).on_irq_owner_closed(owner) };
}

#[cfg(all(test, not(nv_rs_edu_guest)))]
pub(crate) mod test_locks {
    std::thread_local! {
        pub(super) static AFTER_LOCK: core::cell::Cell<Option<fn()>> = const { core::cell::Cell::new(None) };
        pub(super) static AFTER_UNLOCK: core::cell::Cell<Option<fn()>> = const { core::cell::Cell::new(None) };
        pub(super) static LOCKS: core::cell::Cell<u32> = const { core::cell::Cell::new(0) };
        pub(super) static DEPTH: core::cell::Cell<u32> = const { core::cell::Cell::new(0) };
        pub(crate) static TRYLOCK_BUSY: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
        pub(crate) static TRYLOCK_BUSY_COUNT: core::cell::Cell<u32> = const { core::cell::Cell::new(0) };
        pub(crate) static AFTER_TRYLOCK: core::cell::Cell<Option<fn()>> = const { core::cell::Cell::new(None) };
        pub(super) static UNLOCKS: core::cell::Cell<u32> = const { core::cell::Cell::new(0) };
        /// A signal is pending.
        pub(super) static INTERRUPTED: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
    }

    #[unsafe(no_mangle)]
    extern "C" fn nv_rs_rmapi_node_lock() {
        LOCKS.set(LOCKS.get() + 1);
        DEPTH.set(DEPTH.get() + 1);
        if let Some(hook) = AFTER_LOCK.take() {
            hook();
        }
    }

    #[unsafe(no_mangle)]
    extern "C" fn nv_rs_rmapi_node_lock_interruptible() -> i32 {
        if INTERRUPTED.get() {
            return -4; // -EINTR
        }
        nv_rs_rmapi_node_lock();
        0
    }

    #[unsafe(no_mangle)]
    extern "C" fn nv_rs_rmapi_node_trylock() -> i32 {
        let rem = TRYLOCK_BUSY_COUNT.get();
        if rem > 0 {
            TRYLOCK_BUSY_COUNT.set(rem - 1);
            return 0;
        }
        if TRYLOCK_BUSY.replace(false) {
            return 0;
        }
        if let Some(hook) = AFTER_TRYLOCK.take() {
            hook();
        }
        1
    }

    #[unsafe(no_mangle)]
    extern "C" fn nv_rs_rmapi_node_unlock() {
        DEPTH.set(DEPTH.get().saturating_sub(1));
        UNLOCKS.set(UNLOCKS.get() + 1);
        if let Some(hook) = AFTER_UNLOCK.take() {
            hook();
        }
    }

    #[test]
    fn rmapi_node_lock_guard_try_acquire_does_not_unlock_when_busy() {
        use super::RmapiNodeLockGuard;

        let unlocks = UNLOCKS.get();
        TRYLOCK_BUSY.set(true);

        // SAFETY: The test uses thread-local lock stubs, with one busy attempt queued.
        let busy = unsafe { RmapiNodeLockGuard::try_acquire() };
        assert!(busy.is_none());
        drop(busy);
        assert_eq!(UNLOCKS.get(), unlocks);

        // SAFETY: The mock now succeeds. This task releases the guard below.
        let acquired = unsafe { RmapiNodeLockGuard::try_acquire() }.expect("mock lock is free");
        assert_eq!(UNLOCKS.get(), unlocks);
        drop(acquired);
        assert_eq!(UNLOCKS.get(), unlocks + 1);
    }

    static LIVE_ECC_TEST_LOCK: core::sync::atomic::AtomicBool =
        core::sync::atomic::AtomicBool::new(false);

    #[unsafe(no_mangle)]
    extern "C" fn nv_rs_live_ecc_lock_acquire() {
        while LIVE_ECC_TEST_LOCK
            .compare_exchange_weak(
                false,
                true,
                core::sync::atomic::Ordering::Acquire,
                core::sync::atomic::Ordering::Relaxed,
            )
            .is_err()
        {
            std::thread::yield_now();
        }
    }

    #[unsafe(no_mangle)]
    extern "C" fn nv_rs_live_ecc_lock_release() {
        LIVE_ECC_TEST_LOCK.store(false, core::sync::atomic::Ordering::Release);
    }
}

#[cfg(all(test, not(nv_rs_edu_guest)))]
pub(crate) fn test_after_next_node_unlock(hook: fn()) {
    test_locks::AFTER_UNLOCK.set(Some(hook));
}

/// Runs `hook` inside the next `nv_rs_rmapi_node_lock`, before the holder's first store: what a
/// reader that held the lock just before sees.
#[cfg(all(test, not(nv_rs_edu_guest)))]
pub(crate) fn test_after_next_node_lock(hook: fn()) {
    test_locks::AFTER_LOCK.set(Some(hook));
}

/// How many times this thread has taken `nv_rs_rmapi_node_lock`.
#[cfg(all(test, not(nv_rs_edu_guest)))]
pub(crate) fn test_node_locks() -> u32 {
    test_locks::LOCKS.get()
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn with_uvm_backing<T>(
    inspect: impl FnOnce(&mut LiveEnginePool, Option<&Node>) -> T,
) -> T {
    unsafe {
        let _node_guard = RmapiNodeLockGuard::acquire();
        inspect(
            &mut *ptr::addr_of_mut!(LIVE_ENGINES),
            RMAPI_NODE_PTR.as_ref(),
        )
    }
}

/// `run` with the RM API node lock and `nv_rs_uvm_lock` held, both taken in RM lock order and waiting for a managed
/// mmap (`nv_rs_uvm_lock_both`, uvm_node.c): for a change the managed mappings must see whole. `run` reaches the live
/// engines through short borrows ([`with_live_engines_locked`]), none held across a mapping, whose TLB flushes reach
/// them too.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn with_uvm_backing_and_uvm_lock<T>(run: impl FnOnce() -> T) -> T {
    unsafe extern "C" {
        fn nv_rs_uvm_lock_both();
        fn nv_rs_uvm_unlock_both();
    }
    // SAFETY: process context with neither lock held (callers release theirs first), which may sleep; both are held
    // until the unlock.
    unsafe {
        nv_rs_uvm_lock_both();
        let result = run();
        nv_rs_uvm_unlock_both();
        result
    }
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn uvm_rm_space_id(client: u32, handle: u32) -> u64 {
    unsafe { RMAPI_NODE_PTR.as_ref() }.map_or(0, |node| node.classes.space_id_of(client, handle))
}

/// The RM VA-space identity `client`'s channel `channel` runs in: that of its bound VA space handle `vas` (a
/// `FERMI_VASPACE_A`, or a `Device` standing for its default VA space), else its device's default VA space
/// (`kchannelConstruct` takes the device default when the channel names none); `0` when RM knows none.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn uvm_rm_channel_space_id(client: u32, vas: u32, channel: u32) -> u64 {
    unsafe { RMAPI_NODE_PTR.as_ref() }.map_or(0, |node| {
        node.classes.resolve_space_id(client, vas, vas, channel)
    })
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn uvm_root_in_use(space_id: u64, gpu_id: u32, root: u64, sysmem: bool) -> bool {
    unsafe { RMAPI_NODE_PTR.as_ref() }
        .is_none_or(|node| node.classes.root_in_use(space_id, gpu_id, root, sysmem))
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn uvm_rm_space_handle(
    space_id: u64,
    matches: impl FnMut(u32, u32) -> bool,
) -> Option<(u32, u32)> {
    unsafe { RMAPI_NODE_PTR.as_ref() }?
        .classes
        .space_handle_with(space_id, matches)
}

/// Serializes the hardware root update against runtime deactivation.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn uvm_hw_set_page_directory(
    gpu_id: u32,
    lifetime: u64,
    va_space: u64,
    old: UvmPageDirectoryRoot,
    new: UvmPageDirectoryRoot,
    default: UvmPageDirectoryRoot,
    recovery_pde3: u64,
    channel_insts: &[u64],
) -> nv_rs_abi::NvStatus {
    unsafe {
        // The caller (`nv_rs_uvm_iface_set_page_directory`) holds `nv_rs_rmapi_lock`.
        match (&mut *ptr::addr_of_mut!(LIVE_ENGINES)).uvm_engine_with_lifetime(gpu_id, lifetime) {
            Some(eng) => eng.uvm_set_registered_page_directory(
                va_space,
                old,
                new,
                default,
                recovery_pde3,
                channel_insts,
            ),
            None => nv_rs_core::rmapi::status::INVALID_STATE,
        }
    }
}

#[cfg(nv_rs_edu_guest)]
pub(crate) unsafe fn uvm_hw_set_page_directory(
    _gpu_id: u32,
    _lifetime: u64,
    _va_space: u64,
    _old: UvmPageDirectoryRoot,
    _new: UvmPageDirectoryRoot,
    _default: UvmPageDirectoryRoot,
    _recovery_pde3: u64,
    _channel_insts: &[u64],
) -> nv_rs_abi::NvStatus {
    nv_rs_core::rmapi::status::OK
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn uvm_hw_unset_page_directory(
    gpu_id: u32,
    lifetime: u64,
    va_space: u64,
    old: UvmPageDirectoryRoot,
    default: UvmPageDirectoryRoot,
    recovery_pde3: u64,
    channel_insts: &[u64],
) -> nv_rs_abi::NvStatus {
    unsafe {
        let _node_guard = RmapiNodeLockGuard::acquire();
        let engines = &mut *ptr::addr_of_mut!(LIVE_ENGINES);
        match engines.uvm_engine_with_lifetime(gpu_id, lifetime) {
            Some(eng) => {
                eng.uvm_unset_page_directory(va_space, old, default, recovery_pde3, channel_insts)
            }
            None => nv_rs_core::rmapi::status::INVALID_STATE,
        }
    }
}

#[cfg(nv_rs_edu_guest)]
pub(crate) unsafe fn uvm_hw_unset_page_directory(
    _gpu_id: u32,
    _lifetime: u64,
    _va_space: u64,
    _old: UvmPageDirectoryRoot,
    _default: UvmPageDirectoryRoot,
    _recovery_pde3: u64,
    _channel_insts: &[u64],
) -> nv_rs_abi::NvStatus {
    nv_rs_core::rmapi::status::OK
}

/// Retires abandoned unresolved PD migration records for `va_space` on `gpu_id`.
///
/// Acquires `nv_rs_rmapi_node_lock` (respecting `nv_rs_rm_api_lock` -> `nv_rs_rmapi_node_lock`)
/// so retirement cannot race with `deactivate_runtime`. On an active engine, marks matching
/// records `abandoned` and attempts checked flushes (leaving `abandoned` records retryable on
/// subsequent confirmed invalidations or `deactivate()` if flushes fail transiently). When no
/// active engine exists for `gpu_id`, scopes refusal to retained recovery matching `va_space` or
/// `old_pde3`.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn uvm_hw_retire_abandoned_pd_migrations(
    gpu_id: u32,
    va_space: u64,
    old_pde3: u64,
) -> nv_rs_abi::NvStatus {
    unsafe {
        let _node_guard = RmapiNodeLockGuard::acquire();
        let engines = &mut *ptr::addr_of_mut!(LIVE_ENGINES);
        if let Some(eng) = engines.by_gpu_mut(gpu_id) {
            return eng.uvm_retire_abandoned_pd_migrations(va_space);
        }
        if engines.mark_inactive_abandoned_and_check_recovery_for_vas(gpu_id, va_space, old_pde3) {
            nv_rs_core::rmapi::status::INVALID_STATE
        } else {
            nv_rs_core::rmapi::status::OK
        }
    }
}

#[cfg(nv_rs_edu_guest)]
pub(crate) unsafe fn uvm_hw_retire_abandoned_pd_migrations(
    _gpu_id: u32,
    _va_space: u64,
    _old_pde3: u64,
) -> nv_rs_abi::NvStatus {
    nv_rs_core::rmapi::status::OK
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn uvm_bind_channel_resources(
    client: u32,
    channel: u32,
    resources: &[(u32, u64)],
    lifetime: u64,
    pde3: Option<u64>,
) -> nv_rs_abi::NvStatus {
    use nv_rs_core::rmapi::status;

    unsafe {
        // The caller (`nv_rs_uvm_iface_bind_channel_resources`) holds `nv_rs_rmapi_lock`.
        let gpu_id = match channel_gpu_id(client, channel) {
            Ok(gpu_id) => gpu_id,
            Err(st) => return st,
        };
        if lifetime != 0
            && (&mut *ptr::addr_of_mut!(LIVE_ENGINES))
                .uvm_engine_with_lifetime(gpu_id, lifetime)
                .is_none()
        {
            return status::INVALID_STATE;
        }
        if gpu_id != 0
            && let Some(pde3) = pde3
            && let Some(engine) = (&mut *ptr::addr_of_mut!(LIVE_ENGINES)).by_gpu_mut(gpu_id)
        {
            if let Err(st) = engine.uvm_map_global_ctx_in_pde3(pde3) {
                return st;
            }
        }
        bind_channel_context(client, channel, resources)
    }
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn is_replayable_fault_buffer_enabled() -> bool {
    unsafe { (&*ptr::addr_of!(LIVE_ENGINES)).any_fault_buffer_enabled() }
}

#[cfg(nv_rs_edu_guest)]
pub(crate) unsafe fn is_replayable_fault_buffer_enabled() -> bool {
    false
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn gpu_replayable_fault_buffer_enabled(gpu_id: u32) -> bool {
    unsafe { (&*ptr::addr_of!(LIVE_ENGINES)).gpu_fault_buffer_enabled(gpu_id) }
}

#[cfg(nv_rs_edu_guest)]
pub(crate) unsafe fn gpu_replayable_fault_buffer_enabled(_gpu_id: u32) -> bool {
    false
}

/// `nvUvmInterfaceOwnPageFaultIntr` for `gpu_id`: a take (`own`) maps the managed pages that nvidia_rs left to its own
/// fault service (`map`, `uvm_node::map_managed_for_take`), since stock nvidia-uvm.ko cannot service those faults. It
/// maps them once nothing else can refuse the take any more ([`LiveEnginePool::prepare_fault_intr_take`]), so a take
/// that is refused for the ring has mapped none. A take of an interrupt that stock already owns changes nothing: each
/// managed mmap since the first take mapped its own pages, and what that take left out stays with the fault poll
/// worker. `map` runs with no borrow of the live engines held, since its TLB flushes reach them. Caller holds the RM
/// API node lock and `nv_rs_uvm_lock` ([`with_uvm_backing_and_uvm_lock`]), both across the whole change.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn change_fault_intr_owner(
    gpu_id: u32,
    own: bool,
    map: impl FnOnce() -> crate::uvm_node::TakeBackfill,
) -> Result<(), NvStatus> {
    use crate::uvm_node::TakeBackfill;
    if !own {
        // SAFETY: the caller holds the RM API node lock, and no other borrow of the engines is live.
        return unsafe { with_live_engines_locked(|engines| engines.set_fault_intr_owner(gpu_id, false)) };
    }
    // SAFETY: as above; the borrow ends with the call, before `map` runs.
    if !unsafe { with_live_engines_locked(|engines| engines.prepare_fault_intr_take(gpu_id)) }? {
        return Ok(());
    }
    let backfill = map();
    if backfill == TakeBackfill::Failed {
        return Err(nv_rs_core::uvm::status::NO_MEMORY);
    }
    // SAFETY: as above, a new borrow after `map` returned.
    unsafe {
        with_live_engines_locked(|engines| {
            engines.set_fault_intr_owner(gpu_id, true)?;
            if backfill == TakeBackfill::Partial {
                engines.owe_take_backfill(gpu_id);
            }
            Ok(())
        })
    }
}

/// A fault poll pass: for each GPU whose take still owes managed pages ([`LiveEnginePool::owed_take_backfills`]),
/// `backfill(gpu_id)` maps them and answers whether all are mapped now; those GPUs owe nothing more
/// ([`LiveEnginePool::take_backfill_done`]). `backfill` runs with no borrow of the live engines held, since its TLB
/// flushes reach them. Caller holds the RM API node lock and `nv_rs_uvm_lock`.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn retry_take_backfills(mut backfill: impl FnMut(u32) -> bool) {
    // SAFETY: the caller holds the RM API node lock, which serializes every access to `LIVE_ENGINES`; the borrow
    // ends with the call.
    let owed = unsafe { (*ptr::addr_of!(LIVE_ENGINES)).owed_take_backfills() };
    for &gpu in &owed.gpus[..owed.len] {
        if backfill(gpu) {
            // SAFETY: as above, a new borrow after `backfill` returned.
            unsafe { (*ptr::addr_of_mut!(LIVE_ENGINES)).take_backfill_done(gpu) };
        }
    }
}

#[cfg(nv_rs_edu_guest)]
pub(crate) unsafe fn retry_take_backfills(_backfill: impl FnMut(u32) -> bool) {}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn service_replayable_faults(
    mapper: &mut impl nv_rs_core::uvm::replayable_faults::FaultPageMapper,
) -> Option<(nv_rs_core::uvm::replayable_faults::ServiceSummary, u32)> {
    unsafe { (&mut *ptr::addr_of_mut!(LIVE_ENGINES)).service_all_replayable_faults(mapper) }
}

#[cfg(nv_rs_edu_guest)]
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_modeset_register_gpu(
    _gpu_id: u32,
    _domain: u32,
    _bus: u8,
    _slot: u8,
    _function: u8,
    _os_device_ptr: *mut core::ffi::c_void,
) -> bool {
    true
}

#[cfg(nv_rs_edu_guest)]
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_modeset_unregister_gpu(_gpu_id: u32) -> bool {
    true
}

#[cfg(nv_rs_edu_guest)]
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_modeset_retire_gpu(_gpu_id: u32) -> bool {
    true
}

#[cfg(nv_rs_edu_guest)]
pub(crate) unsafe fn service_replayable_faults(
    _mapper: &mut impl nv_rs_core::uvm::replayable_faults::FaultPageMapper,
) -> Option<(nv_rs_core::uvm::replayable_faults::ServiceSummary, u32)> {
    None
}

/// Performs Robust Channel (RC) fault recovery for a cancelled/fatal MMU fault under
/// `nv_rs_rmapi_lock`: disables/preempts the faulting TSG, rebuilds the runlist, clears
/// engine faults, and writes Xid `xid_code` into record 0 of every TSG channel's
use core::sync::atomic::{AtomicU32, Ordering};

#[cfg(not(nv_rs_edu_guest))]
const LIVE_ECC_SLOTS: usize = nv_rs_core::rmapi::client::MAX_GPUS;
#[cfg(not(nv_rs_edu_guest))]
static mut LIVE_ECC_OCCUPIED: [bool; LIVE_ECC_SLOTS] = [false; LIVE_ECC_SLOTS];
#[cfg(not(nv_rs_edu_guest))]
static mut LIVE_ECC_OWNER: [u32; LIVE_ECC_SLOTS] = [0; LIVE_ECC_SLOTS];
#[cfg(not(nv_rs_edu_guest))]
static mut LIVE_ECC_GENERATION: [u64; LIVE_ECC_SLOTS] = [0; LIVE_ECC_SLOTS];
#[cfg(not(nv_rs_edu_guest))]
static mut LIVE_ECC_STATES: [nv_rs_core::rmapi::gpu::LiveEccState; LIVE_ECC_SLOTS] =
    [nv_rs_core::rmapi::gpu::LiveEccState::EMPTY; LIVE_ECC_SLOTS];
#[cfg(not(nv_rs_edu_guest))]
static mut LIVE_ECC_EXPECTED_MASKS: [u32; LIVE_ECC_SLOTS] = [0; LIVE_ECC_SLOTS];
/// Whether `LIVE_ECC_EXPECTED_MASKS[slot]` holds a decoded hardware mask (including `u32::MAX`
/// on an un-floorswept 16-partition GV100/GP100) rather than the uninitialized/unknown fallback.
#[cfg(not(nv_rs_edu_guest))]
static mut LIVE_ECC_EXPECTED_MASK_KNOWN: [bool; LIVE_ECC_SLOTS] = [false; LIVE_ECC_SLOTS];
#[cfg(not(nv_rs_edu_guest))]
const LIVE_ECC_RETIRED_SLOTS: usize = 64;
#[cfg(not(nv_rs_edu_guest))]
static mut LIVE_ECC_RETIRED_OWNERS: [u32; LIVE_ECC_RETIRED_SLOTS] =
    [u32::MAX; LIVE_ECC_RETIRED_SLOTS];
#[cfg(not(nv_rs_edu_guest))]
static mut LIVE_ECC_ACTIVE_GENS: [u64; LIVE_ECC_RETIRED_SLOTS] = [0; LIVE_ECC_RETIRED_SLOTS];
#[cfg(not(nv_rs_edu_guest))]
static mut LIVE_ECC_RETIRED_GENS: [u64; LIVE_ECC_RETIRED_SLOTS] = [0; LIVE_ECC_RETIRED_SLOTS];
#[cfg(not(nv_rs_edu_guest))]
static mut LIVE_ECC_RETIRED_CURSOR: usize = 0;
/// Secondary ring of `(gpu_id, retired_gen)` pairs evicted from `LIVE_ECC_RETIRED_OWNERS` so a
/// late poll from a removed GPU whose entry was evicted by >64-GPU churn remains rejected even if
/// `gpu_registry` still reports its generation live prior to worker join.
#[cfg(not(nv_rs_edu_guest))]
static mut LIVE_ECC_EVICTED_RETIRED_ENTRIES: [(u32, u64); LIVE_ECC_RETIRED_SLOTS] =
    [(u32::MAX, 0); LIVE_ECC_RETIRED_SLOTS];
#[cfg(not(nv_rs_edu_guest))]
static mut LIVE_ECC_EVICTED_RETIRED_CURSOR: usize = 0;
/// Highest retired generation dropped from `LIVE_ECC_EVICTED_RETIRED_ENTRIES` after >128 distinct
/// GPU churns. When non-zero, even `generation_live_in_registry == true` cannot bypass this floor
/// for unlisted GPUs, preventing a retired generation evicted from both tables from reclaiming a
/// telemetry slot while its worker is still registered.
#[cfg(not(nv_rs_edu_guest))]
static mut LIVE_ECC_EVICTED_OVERFLOW_FLOOR: u64 = 0;
/// High-water mark of retired generations whose per-GPU entry was evicted after removal
/// (`active_gen == 0`). Unlisted GPUs cannot accept generations `<= LIVE_ECC_EVICTED_RETIRED_FLOOR`,
/// preventing a delayed poller for an evicted removed GPU from reclaiming a live telemetry slot.
#[cfg(not(nv_rs_edu_guest))]
static mut LIVE_ECC_EVICTED_RETIRED_FLOOR: u64 = 0;

/// Records an evicted `(gpu_id, retired_gen)` pair in `LIVE_ECC_EVICTED_RETIRED_ENTRIES`
/// (`nv_rs_live_ecc_lock` held).
#[cfg(not(nv_rs_edu_guest))]
unsafe fn live_ecc_record_evicted_retired_locked(gpu_id: u32, retired_gen: u64) {
    if gpu_id == u32::MAX || retired_gen == 0 {
        return;
    }
    // SAFETY: Caller holds `nv_rs_live_ecc_lock`.
    let entries = unsafe { &mut *ptr::addr_of_mut!(LIVE_ECC_EVICTED_RETIRED_ENTRIES) };
    let mut i = 0usize;
    let mut first_free = None;
    while i < LIVE_ECC_RETIRED_SLOTS {
        if entries[i].0 == gpu_id {
            if retired_gen > entries[i].1 {
                entries[i].1 = retired_gen;
            }
            return;
        }
        if entries[i].0 == u32::MAX && first_free.is_none() {
            first_free = Some(i);
        }
        i += 1;
    }
    let idx = if let Some(free) = first_free {
        free
    } else {
        // SAFETY: Caller holds `nv_rs_live_ecc_lock`.
        let cursor = unsafe { &mut *ptr::addr_of_mut!(LIVE_ECC_EVICTED_RETIRED_CURSOR) };
        let pos = *cursor % LIVE_ECC_RETIRED_SLOTS;
        *cursor = pos + 1;
        let dropped_gen = entries[pos].1;
        // SAFETY: Caller holds `nv_rs_live_ecc_lock`.
        let overflow_floor = unsafe { &mut *ptr::addr_of_mut!(LIVE_ECC_EVICTED_OVERFLOW_FLOOR) };
        if dropped_gen > *overflow_floor {
            *overflow_floor = dropped_gen;
        }
        pos
    };
    entries[idx] = (gpu_id, retired_gen);
}

/// Looks up (or optionally claims/evicts) the generation-tracking entry for `gpu_id`
/// (`nv_rs_live_ecc_lock` held).
#[cfg(not(nv_rs_edu_guest))]
unsafe fn live_ecc_gen_entry_locked(gpu_id: u32, claim: bool) -> Option<usize> {
    let mut i = 0usize;
    let mut first_free = None;
    while i < LIVE_ECC_RETIRED_SLOTS {
        // SAFETY: Caller holds `nv_rs_live_ecc_lock`.
        let owner = unsafe { (*ptr::addr_of!(LIVE_ECC_RETIRED_OWNERS))[i] };
        if owner == gpu_id {
            return Some(i);
        }
        if owner == u32::MAX && first_free.is_none() {
            first_free = Some(i);
        }
        i += 1;
    }
    if !claim {
        return None;
    }
    let idx = if let Some(free) = first_free {
        free
    } else {
        // Only evict entries that belong to already-removed GPUs (`active_gen == 0`) so active
        // or suspended GPU generations are never discarded by round-robin churn.
        // SAFETY: Caller holds `nv_rs_live_ecc_lock`.
        let start = unsafe { *ptr::addr_of!(LIVE_ECC_RETIRED_CURSOR) % LIVE_ECC_RETIRED_SLOTS };
        let mut victim = None;
        let mut step = 0usize;
        while step < LIVE_ECC_RETIRED_SLOTS {
            let cand = (start + step) % LIVE_ECC_RETIRED_SLOTS;
            // SAFETY: Caller holds `nv_rs_live_ecc_lock`.
            if unsafe { (*ptr::addr_of!(LIVE_ECC_ACTIVE_GENS))[cand] } == 0 {
                victim = Some(cand);
                // SAFETY: Caller holds `nv_rs_live_ecc_lock`.
                let evicted_owner = unsafe { (*ptr::addr_of!(LIVE_ECC_RETIRED_OWNERS))[cand] };
                // SAFETY: Caller holds `nv_rs_live_ecc_lock`.
                let evicted_retired = unsafe { (*ptr::addr_of!(LIVE_ECC_RETIRED_GENS))[cand] };
                // SAFETY: Caller holds `nv_rs_live_ecc_lock`.
                unsafe { live_ecc_record_evicted_retired_locked(evicted_owner, evicted_retired) };
                // SAFETY: Caller holds `nv_rs_live_ecc_lock`.
                let floor = unsafe { &mut *ptr::addr_of_mut!(LIVE_ECC_EVICTED_RETIRED_FLOOR) };
                if evicted_retired > *floor {
                    *floor = evicted_retired;
                }
                // SAFETY: Caller holds `nv_rs_live_ecc_lock`.
                unsafe { (*ptr::addr_of_mut!(LIVE_ECC_RETIRED_CURSOR)) = cand + 1 };
                break;
            }
            step += 1;
        }
        victim?
    };
    // SAFETY: Caller holds `nv_rs_live_ecc_lock`; initializing claimed/evicted entry.
    // Seed `LIVE_ECC_RETIRED_GENS[idx]` from any secondary evicted record for `gpu_id` so a
    // reprobe cannot shadow an earlier retirement record with `0`.
    unsafe {
        let evicted = &mut *ptr::addr_of_mut!(LIVE_ECC_EVICTED_RETIRED_ENTRIES);
        let mut seeded_retired = 0u64;
        let mut e_idx = 0usize;
        while e_idx < LIVE_ECC_RETIRED_SLOTS {
            if evicted[e_idx].0 == gpu_id {
                if evicted[e_idx].1 > seeded_retired {
                    seeded_retired = evicted[e_idx].1;
                }
                evicted[e_idx] = (u32::MAX, 0);
            }
            e_idx += 1;
        }
        (*ptr::addr_of_mut!(LIVE_ECC_RETIRED_OWNERS))[idx] = gpu_id;
        (*ptr::addr_of_mut!(LIVE_ECC_ACTIVE_GENS))[idx] = 0;
        (*ptr::addr_of_mut!(LIVE_ECC_RETIRED_GENS))[idx] = seeded_retired;
    }
    Some(idx)
}

/// Returns the highest retired live-ECC generation recorded for `gpu_id` (`nv_rs_live_ecc_lock` held).
/// Active registered GPUs (including registered-but-unopened GPUs recorded via
/// `record_live_ecc_active_generation`) stay pinned in the primary table because
/// `LIVE_ECC_ACTIVE_GENS[idx] != 0` is never evicted. If `gpu_id` is not present in the primary table:
/// - first checks `LIVE_ECC_EVICTED_RETIRED_ENTRIES` so an evicted removed GPU stays rejected even
///   if `gpu_registry` still lists its generation prior to worker join;
/// - otherwise, when `generation_live_in_registry` is `true`, returns `LIVE_ECC_EVICTED_OVERFLOW_FLOOR`
///   (zero until >128 distinct GPU churns overflow both tables);
/// - otherwise returns `LIVE_ECC_EVICTED_RETIRED_FLOOR` so a delayed poller for an already-removed
///   and evicted GPU cannot reclaim a slot.
#[cfg(not(nv_rs_edu_guest))]
unsafe fn live_ecc_retired_gen_locked(gpu_id: u32, generation_live_in_registry: bool) -> u64 {
    // SAFETY: Caller holds `nv_rs_live_ecc_lock`.
    let Some(idx) = (unsafe { live_ecc_gen_entry_locked(gpu_id, false) }) else {
        // SAFETY: Caller holds `nv_rs_live_ecc_lock`.
        let evicted = unsafe { &*ptr::addr_of!(LIVE_ECC_EVICTED_RETIRED_ENTRIES) };
        let mut i = 0usize;
        while i < LIVE_ECC_RETIRED_SLOTS {
            if evicted[i].0 == gpu_id {
                return evicted[i].1;
            }
            i += 1;
        }
        if generation_live_in_registry {
            // SAFETY: Caller holds `nv_rs_live_ecc_lock`.
            return unsafe { *ptr::addr_of!(LIVE_ECC_EVICTED_OVERFLOW_FLOOR) };
        }
        // SAFETY: Caller holds `nv_rs_live_ecc_lock`.
        return unsafe { *ptr::addr_of!(LIVE_ECC_EVICTED_RETIRED_FLOOR) };
    };
    // SAFETY: Caller holds `nv_rs_live_ecc_lock`. Any generation strictly older than the pinned
    // active generation for `gpu_id` is also retired.
    let (retired, active) = unsafe {
        (
            (*ptr::addr_of!(LIVE_ECC_RETIRED_GENS))[idx],
            (*ptr::addr_of!(LIVE_ECC_ACTIVE_GENS))[idx],
        )
    };
    retired.max(active.saturating_sub(1))
}

/// Records `active_gen` as seen for `gpu_id` without retiring it (suspend/resume preserves the
/// active PCI generation until GPU removal).
#[cfg(not(nv_rs_edu_guest))]
unsafe fn live_ecc_record_active_gen_locked(gpu_id: u32, active_gen: u64) {
    if active_gen == 0 {
        return;
    }
    // SAFETY: Caller holds `nv_rs_live_ecc_lock`.
    if let Some(idx) = unsafe { live_ecc_gen_entry_locked(gpu_id, true) } {
        // SAFETY: Caller holds `nv_rs_live_ecc_lock`.
        let gens = unsafe { &mut *ptr::addr_of_mut!(LIVE_ECC_ACTIVE_GENS) };
        if active_gen > gens[idx] {
            gens[idx] = active_gen;
        }
    }
}

/// Pins a newly registered GPU's generation in `LIVE_ECC_ACTIVE_GENS` before its first open so
/// >128 distinct churns of other GPUs (which advance `LIVE_ECC_EVICTED_OVERFLOW_FLOOR`) never
/// reject an unopened live GPU's subsequent first-open ECC publication.
#[cfg(not(nv_rs_edu_guest))]
unsafe fn record_live_ecc_active_generation(gpu_id: u32, generation: u64) {
    if gpu_id == u32::MAX || generation == 0 {
        return;
    }
    // SAFETY: Leaf spinlock `nv_rs_live_ecc_lock` does not nest any RMAPI or registry lock.
    unsafe { nv_rs_live_ecc_lock_acquire() };
    // SAFETY: `nv_rs_live_ecc_lock` is held.
    unsafe { live_ecc_record_active_gen_locked(gpu_id, generation) };
    // SAFETY: Balances `nv_rs_live_ecc_lock_acquire`.
    unsafe { nv_rs_live_ecc_lock_release() };
}

/// Retires `slot_gen` and any previously seen active generation for `gpu_id` on GPU removal so
/// delayed pollers from removed instances cannot reclaim a slot.
#[cfg(not(nv_rs_edu_guest))]
unsafe fn live_ecc_retire_gen_locked(gpu_id: u32, slot_gen: u64) {
    // SAFETY: Caller holds `nv_rs_live_ecc_lock`.
    let Some(idx) = (unsafe { live_ecc_gen_entry_locked(gpu_id, slot_gen != 0) }) else {
        return;
    };
    // SAFETY: Caller holds `nv_rs_live_ecc_lock`.
    unsafe {
        let active = &mut *ptr::addr_of_mut!(LIVE_ECC_ACTIVE_GENS);
        let retired = &mut *ptr::addr_of_mut!(LIVE_ECC_RETIRED_GENS);
        let ceiling = slot_gen.max(active[idx]).max(retired[idx]);
        if ceiling != 0 {
            retired[idx] = ceiling;
        }
        if active[idx] <= retired[idx] {
            active[idx] = 0;
        }
    }
}

#[cfg(not(nv_rs_edu_guest))]
unsafe fn live_ecc_slot_for(gpu_id: u32, claim: bool) -> Option<usize> {
    // SAFETY: Caller holds `nv_rs_live_ecc_lock` protecting all `LIVE_ECC_*` globals.
    let occupied = unsafe { &mut *ptr::addr_of_mut!(LIVE_ECC_OCCUPIED) };
    // SAFETY: Same lock protects `LIVE_ECC_OWNER`.
    let owners = unsafe { &mut *ptr::addr_of_mut!(LIVE_ECC_OWNER) };
    occupied_slot_for(occupied, owners, gpu_id, claim)
}

/// Validates generation monotonicity for `slot` under `nv_rs_live_ecc_lock`:
/// rejects zero or retired (`generation < gens[slot]`) generations, and clears prior state
/// only when advancing to a strictly newer generation.
#[cfg(not(nv_rs_edu_guest))]
unsafe fn live_ecc_prepare_slot_for_generation(
    slot: usize,
    generation: u64,
    reset_expected_mask: bool,
) -> bool {
    if generation == 0 {
        return false;
    }
    // SAFETY: Caller holds `nv_rs_live_ecc_lock`.
    let gens = unsafe { &mut *ptr::addr_of_mut!(LIVE_ECC_GENERATION) };
    let current = gens[slot];
    if current != 0 && generation < current {
        return false;
    }
    if generation > current {
        // SAFETY: Caller holds `nv_rs_live_ecc_lock`; clearing slot before resetting expected mask/generation.
        unsafe {
            (&mut *ptr::addr_of_mut!(LIVE_ECC_STATES))[slot].clear();
            if reset_expected_mask {
                (&mut *ptr::addr_of_mut!(LIVE_ECC_EXPECTED_MASKS))[slot] = 0;
                (&mut *ptr::addr_of_mut!(LIVE_ECC_EXPECTED_MASK_KNOWN))[slot] = false;
            }
        }
        gens[slot] = generation;
    }
    // SAFETY: Caller holds `nv_rs_live_ecc_lock`; record active generation for removal tracking.
    let owner = unsafe { (*ptr::addr_of!(LIVE_ECC_OWNER))[slot] };
    // SAFETY: Caller holds `nv_rs_live_ecc_lock`.
    unsafe { live_ecc_record_active_gen_locked(owner, generation) };
    true
}

/// Returns the active physical FBPA partition mask to poll on Pascal (`0` when ECC is
/// disabled in `GpuFacts`, or `0xffff` when verified geometry is unavailable).
/// Caller holds `nv_rs_rm_api_lock` and does NOT hold `nv_rs_rmapi_node_lock`.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn gpu_ecc_partition_mask(pci: *mut core::ffi::c_void) -> u16 {
    if pci.is_null() {
        return 0;
    }
    // SAFETY: Caller guarantees non-null `pci` points to a live `nv_rs_pci` object.
    let gpu_id = unsafe { nv_rs_pci_gpu_id(pci) };
    if gpu_id == u32::MAX {
        return 0;
    }
    // SAFETY: `nv_rs_rmapi_node_lock` is safe to acquire here because caller holds `nv_rs_rm_api_lock`
    // and does not hold `nv_rs_rmapi_node_lock`.
    unsafe { nv_rs_rmapi_node_lock() };
    // SAFETY: `RMAPI_NODE_PTR` is valid while `nv_rs_rmapi_node_lock` is held.
    let mask = unsafe {
        let node_ptr = RMAPI_NODE_PTR;
        if node_ptr.is_null() {
            0
        } else if let Some(f) = (*node_ptr).gpus.facts(gpu_id) {
            if !f.ecc_enabled {
                0
            } else if !f.has_verified_c0e1_geometry() && f.ecc_active_subp_mask.is_none() {
                0xffff
            } else {
                let subp_mask = f.expected_live_ecc_subp_mask();
                if subp_mask == 0 {
                    0xffff
                } else {
                    nv_rs_core::rmapi::gpu::GpuFacts::subp_mask_to_fbpa_mask(subp_mask)
                }
            }
        } else {
            0
        }
    };
    // SAFETY: Releases the `nv_rs_rmapi_node_lock` acquired above on all paths.
    unsafe { nv_rs_rmapi_node_unlock() };
    mask
}

/// Updates live BAR0 FBPA DRAM ECC counts for the GPU owned by `pci` under the
/// dedicated `nv_rs_live_ecc_lock` leaf spinlock (never touches `RMAPI_NODE_PTR`).
/// Ignores retired/unpublished PCI tokens and resets stale baselines on generation advance.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) unsafe fn update_live_ecc(
    pci: *mut core::ffi::c_void,
    snap: &nv_rs_core::gpu::hbm_clock::FbpaEccSnapshot,
) {
    if pci.is_null() {
        return;
    }
    let Some(generation) = crate::gpu_registry::generation_for_pci(pci) else {
        return;
    };
    // SAFETY: `generation_for_pci` verified `pci` is an active registered device.
    let gpu_id = unsafe { nv_rs_pci_gpu_id(pci) };
    // SAFETY: Caller passed a valid snapshot for `gpu_id` at `generation`.
    unsafe { update_live_ecc_with_generation(gpu_id, generation, snap) };
}

/// Validates `generation` against `gpu_id`'s retired floor, claims its live-ECC telemetry slot,
/// and prepares the slot for `generation` (optionally resetting `LIVE_ECC_EXPECTED_MASKS` on
/// generation advance). Returns `Some((slot, prev_gen))` with `nv_rs_live_ecc_lock` held.
/// Shared across snapshot publish and expected-mask callers (`AGENTS.md §4`).
#[cfg(not(nv_rs_edu_guest))]
unsafe fn live_ecc_prepare_active_slot_locked(
    gpu_id: u32,
    generation: u64,
    generation_live_in_registry: bool,
    reset_expected_mask: bool,
) -> Option<(usize, u64)> {
    // SAFETY: Caller holds `nv_rs_live_ecc_lock`.
    let retired_gen = unsafe { live_ecc_retired_gen_locked(gpu_id, generation_live_in_registry) };
    if generation <= retired_gen {
        return None;
    }
    // SAFETY: Caller holds `nv_rs_live_ecc_lock`.
    let slot = unsafe { live_ecc_slot_for(gpu_id, true) }?;
    // SAFETY: Caller holds `nv_rs_live_ecc_lock`.
    let prev_gen = unsafe { (*ptr::addr_of!(LIVE_ECC_GENERATION))[slot] };
    // SAFETY: Caller holds `nv_rs_live_ecc_lock`.
    if unsafe { live_ecc_prepare_slot_for_generation(slot, generation, reset_expected_mask) } {
        Some((slot, prev_gen))
    } else {
        None
    }
}

#[cfg(not(nv_rs_edu_guest))]
unsafe fn update_live_ecc_with_generation(
    gpu_id: u32,
    generation: u64,
    snap: &nv_rs_core::gpu::hbm_clock::FbpaEccSnapshot,
) {
    if gpu_id == u32::MAX || generation == 0 {
        return;
    }
    let live_in_registry = crate::gpu_registry::is_generation_live(generation);
    // SAFETY: Leaf spinlock `nv_rs_live_ecc_lock` does not nest any RMAPI lock.
    unsafe { nv_rs_live_ecc_lock_acquire() };
    let prepared =
        // SAFETY: `nv_rs_live_ecc_lock` is held for exclusive access to `LIVE_ECC_*`.
        unsafe { live_ecc_prepare_active_slot_locked(gpu_id, generation, live_in_registry, true) };
    if let Some((slot, _)) = prepared {
        // SAFETY: Same leaf lock protects `LIVE_ECC_EXPECTED_MASKS[slot]`.
        let expected_mask = unsafe { (*ptr::addr_of!(LIVE_ECC_EXPECTED_MASKS))[slot] };
        // SAFETY: Same leaf lock protects `LIVE_ECC_STATES[slot]`.
        unsafe {
            (&mut *ptr::addr_of_mut!(LIVE_ECC_STATES))[slot]
                .update_from_snapshot(snap, expected_mask)
        };
    }
    // SAFETY: Balances `nv_rs_live_ecc_lock_acquire` above.
    unsafe { nv_rs_live_ecc_lock_release() };
}

/// Returns `true` if `pci`'s live ECC slot has not yet established a known active subpartition
/// mask for its generation. Note that `u32::MAX` (`0xffff_ffff`) is a valid known mask on
/// un-floorswept 16-partition GPUs (such as GV100/GP100) and is tracked via
/// `LIVE_ECC_EXPECTED_MASK_KNOWN` rather than by sentinel value.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn live_ecc_needs_expected_mask(pci: *mut core::ffi::c_void) -> bool {
    if pci.is_null() {
        return false;
    }
    let Some(generation) = crate::gpu_registry::generation_for_pci(pci) else {
        return false;
    };
    // SAFETY: `generation_for_pci` verified `pci` is an active registered device.
    let gpu_id = unsafe { nv_rs_pci_gpu_id(pci) };
    if gpu_id == u32::MAX || generation == 0 {
        return false;
    }
    // SAFETY: Acquires leaf spinlock `nv_rs_live_ecc_lock`.
    unsafe { nv_rs_live_ecc_lock_acquire() };
    // SAFETY: `nv_rs_live_ecc_lock` is held for read access to `LIVE_ECC_*`.
    let needs = if let Some(slot) = unsafe { live_ecc_slot_for(gpu_id, false) } {
        // SAFETY: Protected by `nv_rs_live_ecc_lock`.
        let slot_gen = unsafe { (*ptr::addr_of!(LIVE_ECC_GENERATION))[slot] };
        // SAFETY: Protected by `nv_rs_live_ecc_lock`.
        let known = unsafe { (*ptr::addr_of!(LIVE_ECC_EXPECTED_MASK_KNOWN))[slot] };
        (slot_gen == 0 || generation > slot_gen) || (slot_gen == generation && !known)
    } else {
        true
    };
    // SAFETY: Balances `nv_rs_live_ecc_lock_acquire`.
    unsafe { nv_rs_live_ecc_lock_release() };
    needs
}

/// Records the active FBPA subpartition mask for `pci` if its slot does not yet hold a known
/// mask or belongs to an earlier GPU generation. Accepts `u32::MAX` (`0xffff_ffff`) for
/// un-floorswept 16-partition GPUs so subsequent runtime polls do not re-read fuse registers.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn ensure_live_ecc_expected_mask_for_pci(
    pci: *mut core::ffi::c_void,
    expected_mask: u32,
) {
    if pci.is_null() || expected_mask == 0 {
        return;
    }
    let Some(generation) = crate::gpu_registry::generation_for_pci(pci) else {
        return;
    };
    // SAFETY: `generation_for_pci` verified `pci` is an active registered device.
    let gpu_id = unsafe { nv_rs_pci_gpu_id(pci) };
    if gpu_id == u32::MAX || generation == 0 {
        return;
    }
    // `generation_for_pci(pci)` just confirmed this generation is live in `gpu_registry`.
    // SAFETY: Acquires leaf spinlock `nv_rs_live_ecc_lock`.
    unsafe { nv_rs_live_ecc_lock_acquire() };
    let prepared =
        // SAFETY: `nv_rs_live_ecc_lock` protects all `LIVE_ECC_*` globals.
        unsafe { live_ecc_prepare_active_slot_locked(gpu_id, generation, true, false) };
    if let Some((slot, prev_gen)) = prepared {
        // SAFETY: Protected by `nv_rs_live_ecc_lock`.
        let masks = unsafe { &mut *ptr::addr_of_mut!(LIVE_ECC_EXPECTED_MASKS) };
        // SAFETY: Protected by `nv_rs_live_ecc_lock`.
        let known = unsafe { &mut *ptr::addr_of_mut!(LIVE_ECC_EXPECTED_MASK_KNOWN) };
        if generation > prev_gen || !known[slot] {
            masks[slot] = expected_mask;
            known[slot] = true;
            // SAFETY: Protected by `nv_rs_live_ecc_lock`.
            unsafe {
                (&mut *ptr::addr_of_mut!(LIVE_ECC_STATES))[slot]
                    .reconcile_expected_mask(expected_mask);
            }
        }
    }
    // SAFETY: Balances `nv_rs_live_ecc_lock_acquire`.
    unsafe { nv_rs_live_ecc_lock_release() };
}

/// Records the active FBPA subpartition mask for `gpu_id` (derived from `FbGeometry` or fuses)
/// so live ECC snapshots validate completeness against non-floorswept partitions. Passing `None`
/// installs the fail-closed `u32::MAX` mask while leaving `LIVE_ECC_EXPECTED_MASK_KNOWN` false so
/// runtime fuse discovery can populate the real mask once.
#[cfg(not(nv_rs_edu_guest))]
unsafe fn set_live_ecc_expected_mask(gpu_id: u32, generation: u64, known_mask: Option<u32>) {
    if gpu_id == u32::MAX || generation == 0 {
        return;
    }
    let known = known_mask.is_some_and(|m| m != 0);
    let expected_mask = known_mask.filter(|&m| m != 0).unwrap_or(u32::MAX);
    let live_in_registry = crate::gpu_registry::is_generation_live(generation);
    // SAFETY: Acquires leaf spinlock `nv_rs_live_ecc_lock`.
    unsafe { nv_rs_live_ecc_lock_acquire() };
    let prepared =
        // SAFETY: `nv_rs_live_ecc_lock` protects all `LIVE_ECC_*` globals.
        unsafe { live_ecc_prepare_active_slot_locked(gpu_id, generation, live_in_registry, false) };
    if let Some((slot, _)) = prepared {
        // SAFETY: Protected by `nv_rs_live_ecc_lock`.
        unsafe {
            (*ptr::addr_of_mut!(LIVE_ECC_EXPECTED_MASKS))[slot] = expected_mask;
            (*ptr::addr_of_mut!(LIVE_ECC_EXPECTED_MASK_KNOWN))[slot] = known;
        }
        // SAFETY: Protected by `nv_rs_live_ecc_lock`.
        unsafe {
            (&mut *ptr::addr_of_mut!(LIVE_ECC_STATES))[slot]
                .reconcile_expected_mask(expected_mask);
        }
    }
    // SAFETY: Balances `nv_rs_live_ecc_lock_acquire`.
    unsafe { nv_rs_live_ecc_lock_release() };
}

/// Clears live BAR0 FBPA DRAM ECC counts and releases the telemetry slot on teardown if
/// `pci` still belongs to the active generation owning the slot.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) unsafe fn clear_live_ecc(pci: *mut core::ffi::c_void) {
    if pci.is_null() {
        return;
    }
    let Some(generation) = crate::gpu_registry::generation_for_pci(pci) else {
        return;
    };
    // SAFETY: `generation_for_pci` verified `pci` is an active registered device.
    let gpu_id = unsafe { nv_rs_pci_gpu_id(pci) };
    // SAFETY: Only releases the slot if it still holds `generation`.
    unsafe { release_live_ecc_slot_for_generation(gpu_id, Some(generation)) };
}

/// Releases any live ECC slot owned by `gpu_id` unconditionally (`expected_generation == None`,
/// under `nv_rs_rmapi_lock` during GPU removal, which retires the generation) or only when the
/// slot generation matches `Some(expected)` (`clear_live_ecc` on runtime stop/suspend, without
/// retiring the PCI generation so resume can establish a fresh baseline).
#[cfg(not(nv_rs_edu_guest))]
unsafe fn release_live_ecc_slot_for_generation(gpu_id: u32, expected_generation: Option<u64>) {
    if gpu_id == u32::MAX || expected_generation == Some(0) {
        return;
    }
    // SAFETY: Acquires leaf spinlock `nv_rs_live_ecc_lock`.
    unsafe { nv_rs_live_ecc_lock_acquire() };
    // SAFETY: `nv_rs_live_ecc_lock` protects all `LIVE_ECC_*` globals.
    let slot_opt = unsafe { live_ecc_slot_for(gpu_id, false) };
    let mut slot_gen = 0u64;
    if let Some(slot) = slot_opt {
        // SAFETY: Protected by `nv_rs_live_ecc_lock`.
        let gens = unsafe { &mut *ptr::addr_of_mut!(LIVE_ECC_GENERATION) };
        slot_gen = gens[slot];
        let should_release = match expected_generation {
            None => true,
            Some(expected) => gens[slot] == 0 || gens[slot] == expected,
        };
        if should_release {
            // SAFETY: Same lock exclusivity covers clearing slot arrays.
            unsafe {
                (&mut *ptr::addr_of_mut!(LIVE_ECC_STATES))[slot].clear();
                (&mut *ptr::addr_of_mut!(LIVE_ECC_EXPECTED_MASKS))[slot] = 0;
                (&mut *ptr::addr_of_mut!(LIVE_ECC_EXPECTED_MASK_KNOWN))[slot] = false;
                gens[slot] = 0;
                (&mut *ptr::addr_of_mut!(LIVE_ECC_OWNER))[slot] = 0;
                (&mut *ptr::addr_of_mut!(LIVE_ECC_OCCUPIED))[slot] = false;
            }
        }
    }
    if expected_generation.is_none() {
        // SAFETY: Only GPU removal (`expected_generation == None`) retires the generation;
        // runtime stop/suspend (`clear_live_ecc`) preserves it for resume.
        unsafe { live_ecc_retire_gen_locked(gpu_id, slot_gen) };
    }
    // SAFETY: Balances `nv_rs_live_ecc_lock_acquire`.
    unsafe { nv_rs_live_ecc_lock_release() };
}

/// Releases any live ECC slot owned by `gpu_id` during GPU removal.
#[cfg(not(nv_rs_edu_guest))]
unsafe fn release_live_ecc_slot(gpu_id: u32) {
    // SAFETY: Unconditional release under GPU removal lock.
    unsafe { release_live_ecc_slot_for_generation(gpu_id, None) };
}

/// Copies the synchronized `LIVE_ECC_STATES` outputs into `GpuFacts` under `nv_rs_rmapi_lock`,
/// validating slot generation against `expected_generation` (when nonzero) and checking
/// completeness against the GPU's active FBPA subpartition mask.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
unsafe fn sync_live_ecc_into_facts(
    gpu_id: u32,
    expected_generation: u64,
    facts: &mut nv_rs_core::rmapi::gpu::GpuFacts,
) {
    let known_facts_mask = facts.known_live_ecc_subp_mask();
    let mut expected_mask = known_facts_mask.unwrap_or(u32::MAX);
    // SAFETY: Acquires leaf spinlock `nv_rs_live_ecc_lock`.
    unsafe { nv_rs_live_ecc_lock_acquire() };
    // SAFETY: `nv_rs_live_ecc_lock` protects reading `LIVE_ECC_*`.
    if let Some(slot) = unsafe { live_ecc_slot_for(gpu_id, false) } {
        // SAFETY: Protected by `nv_rs_live_ecc_lock`.
        let slot_gen = unsafe { (*ptr::addr_of!(LIVE_ECC_GENERATION))[slot] };
        if expected_generation == 0 || slot_gen == 0 || slot_gen != expected_generation {
            facts.live_ecc.clear();
        } else {
            // SAFETY: Protected by `nv_rs_live_ecc_lock`.
            let slot_mask = unsafe { (*ptr::addr_of!(LIVE_ECC_EXPECTED_MASKS))[slot] };
            // SAFETY: Protected by `nv_rs_live_ecc_lock`.
            let slot_known = unsafe { (*ptr::addr_of!(LIVE_ECC_EXPECTED_MASK_KNOWN))[slot] };
            if known_facts_mask.is_none() && slot_known && slot_mask != 0 {
                facts.ecc_active_subp_mask = Some(slot_mask);
                expected_mask = slot_mask;
            } else if let Some(mask) = known_facts_mask {
                // SAFETY: Protected by `nv_rs_live_ecc_lock`.
                unsafe {
                    (*ptr::addr_of_mut!(LIVE_ECC_EXPECTED_MASKS))[slot] = mask;
                    (*ptr::addr_of_mut!(LIVE_ECC_EXPECTED_MASK_KNOWN))[slot] = true;
                }
                if slot_mask != mask {
                    // SAFETY: Protected by `nv_rs_live_ecc_lock`.
                    let states = unsafe { &mut *ptr::addr_of_mut!(LIVE_ECC_STATES) };
                    states[slot].reconcile_expected_mask(mask);
                }
            } else if !slot_known {
                // SAFETY: Protected by `nv_rs_live_ecc_lock`.
                unsafe { (*ptr::addr_of_mut!(LIVE_ECC_EXPECTED_MASKS))[slot] = u32::MAX };
            }
            // SAFETY: Protected by `nv_rs_live_ecc_lock`.
            let src = unsafe { &(&*ptr::addr_of!(LIVE_ECC_STATES))[slot] };
            facts.live_ecc.copy_outputs_from(src, expected_mask);
        }
    } else {
        facts.live_ecc.clear();
    }
    // SAFETY: Balances `nv_rs_live_ecc_lock_acquire`.
    unsafe { nv_rs_live_ecc_lock_release() };
}

/// Live ECC updates publish through the dedicated `nv_rs_live_ecc_lock` leaf spinlock without
/// waiting on the RMAPI node lock, and `sync_live_ecc_into_facts` reflects the baselined counts.
#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn live_ecc_counts_publish_via_leaf_lock_and_sync_to_facts() {
    let _lock = lock_test_engine_pool();
    let node = test_rmapi_node();
    let gpu_id = add_test_gpu(node.node, 1, 0x1db5, 0x1400_00a1);
    let gen_id = 42u64;
    let poll = |sbe: u64, busy: bool| -> u64 {
        let mut snap = nv_rs_core::gpu::hbm_clock::FbpaEccSnapshot::zero();
        snap.valid_subp_mask = 3;
        snap.per_subp_sbe[0][0] = sbe;
        snap.per_fbpa_sbe[0] = sbe;
        test_locks::TRYLOCK_BUSY.set(busy);
        // SAFETY: `update_live_ecc_with_generation` uses only `nv_rs_live_ecc_lock`.
        unsafe { update_live_ecc_with_generation(gpu_id, gen_id, &snap) };
        test_locks::TRYLOCK_BUSY.set(false);
        // SAFETY: test node is live and exclusive under `lock_test_engine_pool()`.
        let facts = unsafe { (*RMAPI_NODE_PTR).gpus.facts_mut(gpu_id) }.expect("facts");
        // SAFETY: serialized under `lock_test_engine_pool()`.
        unsafe { sync_live_ecc_into_facts(gpu_id, gen_id, facts) };
        facts.live_ecc.dram_sbe
    };
    assert_eq!([poll(5, false), poll(6, false), poll(7, true), poll(8, false)], [0, 1, 2, 3]);
    // SAFETY: clean up the test slot.
    unsafe { release_live_ecc_slot(gpu_id) };
}

/// Per-GPU monotonic instability counters incremented on genuine memory-subsystem instability
/// events (FBPA DRAM ECC SBE/DBE, ECC poison Xids, or CE scrub timeout) so GV100's adaptive
/// HBM2 auto-backoff steps down only the affected GPU and logs the exact trigger reason (#160, #260).
struct HbmInstabilitySlot {
    key: AtomicU32,
    epoch: AtomicU32,
    reason_mask: AtomicU32,
    /// Bits HBM reclocking itself added to `NV_PFIFO_SCHED_DISABLE` (`0x2630`) and is
    /// responsible for clearing once the HBM clock is verified.
    sched_pause_mask: AtomicU32,
    /// Full mask of runlists that must remain disabled while HBM holds an active pause
    /// or `clock_unknown` is true (including bits originally disabled by RC/CE so RC
    /// cannot re-enable a runlist before the HBM clock is verified).
    sched_guard_mask: AtomicU32,
    /// Runlists held disabled after a GV100 power-balancing or PMU fault (stock divergence
    /// SD-3224); nothing sets or clears the hold at runtime yet.
    sched_fault_mask: AtomicU32,
    clock_unknown: core::sync::atomic::AtomicBool,
}

impl HbmInstabilitySlot {
    const fn empty() -> Self {
        Self {
            key: AtomicU32::new(0),
            epoch: AtomicU32::new(0),
            reason_mask: AtomicU32::new(0),
            sched_pause_mask: AtomicU32::new(0),
            sched_guard_mask: AtomicU32::new(0),
            sched_fault_mask: AtomicU32::new(0),
            clock_unknown: core::sync::atomic::AtomicBool::new(false),
        }
    }
}

const HBM_INSTABILITY_SLOTS: usize = 16;
static HBM_INSTABILITY_EPOCHS: [HbmInstabilitySlot; HBM_INSTABILITY_SLOTS] =
    [const { HbmInstabilitySlot::empty() }; HBM_INSTABILITY_SLOTS];
static HBM_SLOT_LOCK: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

struct HbmSlotGuard;

impl Drop for HbmSlotGuard {
    fn drop(&mut self) {
        HBM_SLOT_LOCK.store(false, Ordering::Release);
    }
}

#[inline]
fn lock_hbm_slots() -> HbmSlotGuard {
    while HBM_SLOT_LOCK
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        core::hint::spin_loop();
    }
    HbmSlotGuard
}

// Zero is a valid PCI key. U32_MAX denotes a missing PCI token, so it never owns a slot.
fn hbm_instability_key(gpu_id: u32) -> Option<u32> {
    gpu_id.checked_add(1)
}

fn hbm_instability_slot(gpu_id: u32, allocate: bool) -> Option<&'static HbmInstabilitySlot> {
    let key = hbm_instability_key(gpu_id)?;
    let _guard = lock_hbm_slots();
    for slot in &HBM_INSTABILITY_EPOCHS {
        if slot.key.load(Ordering::Acquire) == key {
            return Some(slot);
        }
    }
    if !allocate {
        return None;
    }
    for slot in &HBM_INSTABILITY_EPOCHS {
        if slot.key.load(Ordering::Acquire) == 0 {
            slot.key.store(key, Ordering::Release);
            return Some(slot);
        }
    }
    None
}

fn reset_hbm_instability_slot(gpu_id: u32) {
    let Some(key) = hbm_instability_key(gpu_id) else {
        return;
    };
    let _guard = lock_hbm_slots();
    for slot in &HBM_INSTABILITY_EPOCHS {
        if slot.key.load(Ordering::Acquire) == key {
            // Preserve the slot whenever teardown left the HBM clock unverified or
            // PFIFO scheduler bits unrestored: without a verified restore or hardware
            // reset between removal and re-probe, the next probe must inherit these
            // guards and resurvey/restore before permitting workloads or reclocking.
            if slot.clock_unknown.load(Ordering::Acquire)
                || slot.sched_pause_mask.load(Ordering::Acquire) != 0
                || slot.sched_guard_mask.load(Ordering::Acquire) != 0
                || slot.sched_fault_mask.load(Ordering::Acquire) != 0
            {
                slot.epoch.store(0, Ordering::Relaxed);
                slot.reason_mask.store(0, Ordering::Relaxed);
                return;
            }
            slot.epoch.store(0, Ordering::Relaxed);
            slot.reason_mask.store(0, Ordering::Relaxed);
            slot.sched_pause_mask.store(0, Ordering::Relaxed);
            slot.sched_guard_mask.store(0, Ordering::Relaxed);
            slot.clock_unknown.store(false, Ordering::Relaxed);
            slot.key.store(0, Ordering::Release);
            return;
        }
    }
}

/// Holds per-GPU back-off and restore state before a startup override or PFIFO pause.
#[inline]
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn reserve_hbm_instability_slot(gpu_id: u32) -> bool {
    hbm_instability_slot(gpu_id, true).is_some()
}

#[inline]
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn has_hbm_instability_slot(gpu_id: u32) -> bool {
    hbm_instability_slot(gpu_id, false).is_some()
}

#[inline]
pub(crate) fn signal_hbm_instability(
    gpu_id: u32,
    reason: nv_rs_core::gpu::hbm_clock::HbmBackoffReason,
) {
    if let Some(slot) = hbm_instability_slot(gpu_id, true) {
        slot.reason_mask.fetch_or(reason.bit(), Ordering::AcqRel);
        slot.epoch.fetch_add(1, Ordering::Release);
    }
}

#[inline]
pub(crate) fn hbm_instability_epoch(gpu_id: u32) -> u32 {
    hbm_instability_slot(gpu_id, false)
        .map(|slot| slot.epoch.load(Ordering::Acquire))
        .unwrap_or(0)
}

#[inline]
pub(crate) fn take_hbm_instability_reasons(gpu_id: u32) -> u32 {
    hbm_instability_slot(gpu_id, false)
        .map(|slot| slot.reason_mask.swap(0, Ordering::AcqRel))
        .unwrap_or(0)
}

#[inline]
pub(crate) fn hbm_sched_pause_mask(gpu_id: u32) -> u32 {
    hbm_instability_slot(gpu_id, false)
        .map(|slot| slot.sched_pause_mask.load(Ordering::Acquire))
        .unwrap_or(0)
}

#[inline]
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn set_hbm_sched_pause_mask(gpu_id: u32, mask: u32) {
    if let Some(slot) = hbm_instability_slot(gpu_id, mask != 0) {
        slot.sched_pause_mask.store(mask, Ordering::Release);
    }
}

/// Transfers scheduler-restoration ownership of `bits` into HBM's `sched_pause_mask`
/// (e.g., when an engine retires during an active HBM unknown-clock guard and cannot clear
/// guard-protected bits itself). Returns `true` when `bits == 0` or the bits were recorded.
#[inline]
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn or_hbm_sched_pause_mask(gpu_id: u32, bits: u32) -> bool {
    if bits == 0 {
        return true;
    }
    if let Some(slot) = hbm_instability_slot(gpu_id, true) {
        slot.sched_pause_mask.fetch_or(bits, Ordering::AcqRel);
        true
    } else {
        false
    }
}

#[inline]
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn set_hbm_sched_guard_mask(gpu_id: u32, mask: u32) {
    if let Some(slot) = hbm_instability_slot(gpu_id, mask != 0) {
        slot.sched_guard_mask.store(mask, Ordering::Release);
    }
}

#[inline]
fn hbm_sched_mask_inner(gpu_id: u32, with_fault: bool) -> u32 {
    hbm_instability_slot(gpu_id, false).map_or(0, |s| {
        s.sched_pause_mask.load(Ordering::Acquire)
            | s.sched_guard_mask.load(Ordering::Acquire)
            | if with_fault { s.sched_fault_mask.load(Ordering::Acquire) } else { 0 }
    })
}
#[inline]
pub(crate) fn hbm_sched_held_mask(gpu_id: u32) -> u32 {
    hbm_sched_mask_inner(gpu_id, true)
}
#[inline]
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn hbm_sched_non_fault_held_mask(gpu_id: u32) -> u32 {
    hbm_sched_mask_inner(gpu_id, false)
}
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn hold_sched_for_fault(gpu_id: u32) -> bool {
    hbm_instability_slot(gpu_id, true)
        .is_some_and(|s| s.sched_fault_mask.swap(u32::MAX, Ordering::AcqRel) == 0)
}
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn clear_sched_fault_hold(gpu_id: u32) -> bool {
    hbm_instability_slot(gpu_id, false)
        .is_some_and(|s| s.sched_fault_mask.swap(0, Ordering::AcqRel) != 0)
}
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn sched_fault_held(gpu_id: u32) -> bool {
    hbm_instability_slot(gpu_id, false)
        .is_some_and(|s| s.sched_fault_mask.load(Ordering::Acquire) != 0)
}
/// Hands every running channel group on `gpu_id` to the PGRAPH RC worker as `xid`.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn recover_running_groups(gpu_id: u32, xid: u32) -> Option<(u32, u32)> {
    // SAFETY: the tick holds the GPU register lock, so it acquires the node lock only via trylock.
    let _guard = unsafe { RmapiNodeLockGuard::try_acquire() }?;
    // SAFETY: the lock serializes the node and engine pool; `rt_gen` is read before borrowing node.
    let (node, rt_gen) = unsafe {
        let rt_gen = (&*ptr::addr_of!(LIVE_ENGINES)).by_gpu(gpu_id)?.runtime_gen;
        (RMAPI_NODE_PTR.as_mut()?, rt_gen)
    };
    let (mut taken, mut left) = (0, 0);
    node.classes.channels.each_running_group(gpu_id, xid, &mut |inst| {
        // SAFETY: both FFI calls take only scalars and synchronize via their own spinlock.
        unsafe {
            let slot = crate::rmapi_engine::nv_rs_rmapi_pgraph_rc_reserve_slot(gpu_id, false);
            if slot == 0 {
                left += 1;
                return false;
            }
            crate::rmapi_engine::nv_rs_rmapi_schedule_pgraph_rc_fault(
                gpu_id, rt_gen, inst, xid, 0, 0, 0, 0, slot,
            );
        }
        taken += 1;
        true
    });
    Some((taken, left))
}

#[inline]
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn hbm_clock_unknown(gpu_id: u32) -> bool {
    hbm_instability_slot(gpu_id, false)
        .map(|slot| slot.clock_unknown.load(Ordering::Acquire))
        .unwrap_or(false)
}

#[inline]
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn set_hbm_clock_unknown(gpu_id: u32, unknown: bool) {
    if let Some(slot) = hbm_instability_slot(gpu_id, unknown) {
        slot.clock_unknown.store(unknown, Ordering::Release);
    }
}

/// Returns the `NV_PFIFO_SCHED_DISABLE` (`0x2630`) bits currently held by RMAPI/CE
/// recovery on `gpu_id`. Caller must hold `nv_rs_rmapi_lock`.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn hbm_other_sched_held_mask(gpu_id: u32) -> u32 {
    // SAFETY: caller holds `nv_rs_rmapi_lock`, serializing `LIVE_ENGINES`.
    unsafe { (&*ptr::addr_of!(LIVE_ENGINES)).other_sched_held_mask(gpu_id) }
}

/// Per-GPU enforced power limit in mW (`#136`: updated when `nvidia-smi -pl` executes `0x2080e61e`,
/// polled by the 1 Hz `pmu_bringup.rs` governor loop).
struct PowerLimitSlot {
    gpu_id: AtomicU32,
    /// Effective operator cap after envelope clamping; 0 means no override is active.
    limit_mw: AtomicU32,
    /// Accepted operator request before envelope clamping; 0 means no override (reset).
    request_mw: AtomicU32,
    activity_epoch: AtomicU32,
    vbios_min_mw: AtomicU32,
    vbios_default_mw: AtomicU32,
    vbios_max_mw: AtomicU32,
    locked_gpc_packed: AtomicU32,
    locked_gpc_epoch: AtomicU32,
}

impl PowerLimitSlot {
    const fn empty() -> Self {
        Self {
            gpu_id: AtomicU32::new(0),
            limit_mw: AtomicU32::new(0),
            request_mw: AtomicU32::new(0),
            activity_epoch: AtomicU32::new(0),
            vbios_min_mw: AtomicU32::new(0),
            vbios_default_mw: AtomicU32::new(0),
            vbios_max_mw: AtomicU32::new(0),
            locked_gpc_packed: AtomicU32::new(0),
            locked_gpc_epoch: AtomicU32::new(0),
        }
    }
}

static GPU_POWER_LIMITS: [PowerLimitSlot; crate::gpu_registry::MAX_GPUS] =
    [const { PowerLimitSlot::empty() }; crate::gpu_registry::MAX_GPUS];

fn power_limit_slot(gpu_id: u32, allocate: bool) -> Option<&'static PowerLimitSlot> {
    if gpu_id == 0 {
        return None;
    }
    // Pass 1: always search the entire table for an existing entry before claiming an
    // empty slot, so a released slot earlier in the table cannot shadow a live GPU.
    for slot in &GPU_POWER_LIMITS {
        if slot.gpu_id.load(Ordering::Acquire) == gpu_id {
            return Some(slot);
        }
    }
    if !allocate {
        return None;
    }
    // Pass 2: claim the first free slot.
    for slot in &GPU_POWER_LIMITS {
        if slot
            .gpu_id
            .compare_exchange(0, gpu_id, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
            || slot.gpu_id.load(Ordering::Acquire) == gpu_id
        {
            return Some(slot);
        }
    }
    None
}

#[inline]
pub(crate) fn set_gpu_power_limit_request_mw(gpu_id: u32, request_mw: u32) {
    if let Some(slot) = power_limit_slot(gpu_id, true) {
        slot.request_mw.store(request_mw, Ordering::Release);
        slot.limit_mw.store(request_mw, Ordering::Release);
    }
}

#[inline]
pub(crate) fn gpu_power_limit_mw(gpu_id: u32) -> u32 {
    power_limit_slot(gpu_id, false)
        .map(|slot| slot.limit_mw.load(Ordering::Acquire))
        .unwrap_or(0)
}

/// Stores `slot`'s VBIOS `PWR_POLICY` limits without touching the power cap.
fn store_vbios_power_limits(slot: &PowerLimitSlot, min_mw: u32, default_mw: u32, max_mw: u32) {
    // Publish `min`/`default` before `max` (Release) so readers loading `max` first
    // with Acquire observe a consistent triplet.
    slot.vbios_min_mw.store(min_mw, Ordering::Relaxed);
    slot.vbios_default_mw.store(default_mw, Ordering::Relaxed);
    slot.vbios_max_mw.store(max_mw, Ordering::Release);
}

/// Records VBIOS `PWR_POLICY` TGP limits `(min_mw, default_mw, max_mw)` for `gpu_id`
/// and publishes `default_mw` to hwmon/rmapi when no user power limit has been set yet.
#[cfg_attr(nv_rs_edu_guest, allow(dead_code))]
#[inline]
pub(crate) fn set_gpu_vbios_power_limits(gpu_id: u32, min_mw: u32, default_mw: u32, max_mw: u32) {
    if let Some(slot) = power_limit_slot(gpu_id, true) {
        store_vbios_power_limits(slot, min_mw, default_mw, max_mw);
        if let Some(cap_mw) = retarget_user_limit(slot, min_mw, max_mw, Some(default_mw)) {
            publish_power_cap_mw(gpu_id, cap_mw);
        }
    }
}

/// The cap to publish once `slot`'s envelope became `[min_mw, max_mw]`: `default_mw` when no
/// user request is set (`request_mw == 0`), else the preserved request clamped into the
/// envelope, stored in `limit_mw` and returned only when the effective cap changed.
fn retarget_user_limit(
    slot: &PowerLimitSlot,
    min_mw: u32,
    max_mw: u32,
    default_mw: Option<u32>,
) -> Option<u32> {
    let request = slot.request_mw.load(Ordering::Acquire);
    if request == 0 {
        slot.limit_mw.store(0, Ordering::Release);
        return default_mw;
    }
    let clamped = request.clamp(min_mw, max_mw);
    if clamped == slot.limit_mw.load(Ordering::Acquire) {
        return None;
    }
    slot.limit_mw.store(clamped, Ordering::Release);
    Some(clamped)
}

/// Clears `slot`'s VBIOS `PWR_POLICY` limits; whether it had any.
fn take_vbios_power_limits(slot: &PowerLimitSlot) -> bool {
    let had = slot.vbios_max_mw.swap(0, Ordering::AcqRel) != 0;
    slot.vbios_min_mw.store(0, Ordering::Relaxed);
    slot.vbios_default_mw.store(0, Ordering::Relaxed);
    had
}

/// Publishes the cap GSP-RM reports for its TGP policy to the RM API side (the `power` procfs
/// file), so it follows a limit change instead of keeping the VBIOS default a boot published.
/// hwmon gets the same reading through its own sample.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn publish_gsp_power_cap_mw(gpu_id: u32, cap_mw: u32) {
    // SAFETY: plain values; the C side looks the GPU up under its own lock.
    unsafe { nv_rs_rmapi_set_power_cap_mw(gpu_id, cap_mw) };
}

/// Publishes `cap_mw` as `gpu_id`'s power cap to the RM API side and to hwmon (`power1_cap`).
fn publish_power_cap_mw(gpu_id: u32, cap_mw: u32) {
    // SAFETY: plain values; the C side looks the GPU up under its own lock.
    unsafe {
        nv_rs_rmapi_set_power_cap_mw(gpu_id, cap_mw);
        nv_rs_hwmon_set_limits(gpu_id, cap_mw, 0, 0);
    }
}

/// Publishes the per-GPU laptop TGP override state to `/proc/driver/nvidia/gpus/<bdf>/power`.
#[cfg(not(nv_rs_edu_guest))]
#[allow(clippy::too_many_arguments)]
pub(crate) fn publish_laptop_tgp_status(
    gpu_id: u32,
    state: u8,
    applied_mw: u32,
    last_status: u32,
    gen_id: u32,
    target_mw: u32,
    failclosed_epoch: u32,
    rollback_owned: bool,
) {
    #[cfg(not(any(test, feature = "host")))]
    {
        // SAFETY: plain integer/boolean values; the C side looks the GPU up under its own lock.
        unsafe {
            nv_rs_rmapi_set_laptop_tgp_status(
                gpu_id,
                state,
                applied_mw,
                last_status,
                gen_id,
                target_mw,
                failclosed_epoch,
                rollback_owned,
            )
        };
    }
    #[cfg(any(test, feature = "host"))]
    {
        let _ = (
            gpu_id,
            state,
            applied_mw,
            last_status,
            gen_id,
            target_mw,
            failclosed_epoch,
            rollback_owned,
        );
    }
}

#[inline]
fn gpu_vbios_power_limits(gpu_id: u32) -> Option<nv_rs_core::rmapi::nvml_ctrl::PwrLimits> {
    let slot = power_limit_slot(gpu_id, false)?;
    let max_mw = slot.vbios_max_mw.load(Ordering::Acquire);
    if max_mw == 0 {
        return None;
    }
    let limits = nv_rs_core::rmapi::nvml_ctrl::PwrLimits {
        min_mw: slot.vbios_min_mw.load(Ordering::Relaxed),
        default_mw: slot.vbios_default_mw.load(Ordering::Relaxed),
        max_mw,
    };
    limits.is_ordered().then_some(limits)
}

/// Clears cached VBIOS `PWR_POLICY` limits for `gpu_id` without allocating a new slot,
/// and reconciles the published cap with the board fallback envelope (publishing
/// `fallback.default_mw` when no user override is set, or clamping an active override)
/// so RMAPI, `PowerCapGovernor`, and hwmon stay in sync.
#[cfg_attr(nv_rs_edu_guest, allow(dead_code))]
#[inline]
pub(crate) fn clear_gpu_vbios_power_limits(gpu_id: u32, arch: [u32; 3], pci_device_id: u32) {
    let fallback = nv_rs_core::rmapi::nvml_ctrl::pwr_limits_for_board(arch, pci_device_id);
    let Some(slot) = power_limit_slot(gpu_id, false) else {
        return;
    };
    let had_vbios = take_vbios_power_limits(slot);
    let default_mw = had_vbios.then_some(fallback.default_mw);
    if let Some(cap_mw) = retarget_user_limit(slot, fallback.min_mw, fallback.max_mw, default_mw) {
        publish_power_cap_mw(gpu_id, cap_mw);
    }
}

/// Release the power and live-state slots under the node lock after the startup drain and
/// worker join, or while undoing registration for a platform GPU with no runtime owner.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_rmapi_gpu_release_power_slot(gpu_id: u32) {
    #[cfg(not(nv_rs_edu_guest))]
    release_live_state(gpu_id);
    if let Some(slot) = power_limit_slot(gpu_id, false) {
        take_vbios_power_limits(slot);
        slot.limit_mw.store(0, Ordering::Relaxed);
        slot.request_mw.store(0, Ordering::Relaxed);
        slot.activity_epoch.store(0, Ordering::Relaxed);
        slot.locked_gpc_packed.store(0, Ordering::Relaxed);
        slot.locked_gpc_epoch.store(0, Ordering::Relaxed);
        slot.gpu_id.store(0, Ordering::Release);
    }
}

#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn power_limit_slot_stays_owned_until_post_join_release() {
    let _lock = lock_test_engine_pool();
    let node = test_rmapi_node();
    let gpu = add_test_gpu(node.node, 0xe1, 0x1db4, 0x1400_00a1);
    let other_gpu = 0xfca1_9700;
    set_gpu_power_limit_request_mw(gpu, 180_000);

    // SAFETY: this test owns the node and serializes access with the test engine lock.
    assert_eq!(unsafe { nv_rs_rmapi_gpu_remove(node.node, 0, 0xe1, 0) }, 0);
    set_gpu_power_limit_request_mw(other_gpu, 150_000);
    assert_eq!(gpu_power_limit_mw(gpu), 180_000);
    assert_eq!(gpu_power_limit_mw(other_gpu), 150_000);

    nv_rs_rmapi_gpu_release_power_slot(gpu);
    assert!(power_limit_slot(gpu, false).is_none());
    assert_eq!(gpu_power_limit_mw(other_gpu), 150_000);
    nv_rs_rmapi_gpu_release_power_slot(other_gpu);
}

/// Effective power cap in mW to publish in telemetry updates: nonzero user `-pl` override
/// when set, otherwise the captured VBIOS `PWR_POLICY` default or board fallback default.
/// Preserves `limit_mw == 0` as the no-override sentinel.
#[inline]
pub(crate) fn gpu_reported_power_cap_mw(gpu_id: u32, arch: [u32; 3], pci_device_id: u32) -> u32 {
    let user_lim = gpu_power_limit_mw(gpu_id);
    if user_lim != 0 {
        user_lim
    } else {
        gpu_default_power_limit_mw(gpu_id, arch, pci_device_id)
    }
}

/// Effective default power cap in mW for `PowerCapGovernor`: VBIOS `PWR_POLICY` rated
/// limit when available, otherwise the board-derived fallback (`pwr_limits_for_board`).
#[inline]
pub(crate) fn gpu_default_power_limit_mw(gpu_id: u32, arch: [u32; 3], pci_device_id: u32) -> u32 {
    gpu_vbios_power_limits(gpu_id)
        .map(|l| l.default_mw)
        .unwrap_or_else(|| {
            nv_rs_core::rmapi::nvml_ctrl::pwr_limits_for_board(arch, pci_device_id).default_mw
        })
}

#[inline]
pub(crate) fn signal_gpu_activity(gpu_id: u32) {
    if let Some(slot) = power_limit_slot(gpu_id, true) {
        slot.activity_epoch.fetch_add(1, Ordering::Release);
    }
}

#[inline]
pub(crate) fn gpu_activity_epoch(gpu_id: u32) -> u32 {
    power_limit_slot(gpu_id, false)
        .map(|slot| slot.activity_epoch.load(Ordering::Acquire))
        .unwrap_or(0)
}

#[cfg(not(nv_rs_edu_guest))]
#[inline]
fn snapshot_e0af_locked_range(
    node: &Node,
    escape: u32,
    top: &[u8],
    params: &[u8],
) -> Option<nv_rs_core::gpu::gv100_p0_boost::LockedGpcRange> {
    if escape == 0x2a && top.len() >= 32 && nv_rs_core::le::idx::u32(top, 8) == 0x2080_e0af {
        node.escape_target_gpu_id(escape, top, params)
            .and_then(|gid| node.gpus.facts(gid))
            .map(|f| f.locked_gpc_range)
    } else {
        None
    }
}

#[cfg(not(nv_rs_edu_guest))]
#[inline]
fn publish_e0af_locked_range(
    node: &mut Node,
    escape: u32,
    top: &mut [u8],
    params: &[u8],
    value: i32,
    prev_locked_gpc_range: Option<nv_rs_core::gpu::gv100_p0_boost::LockedGpcRange>,
) {
    if value != 0 || escape != 0x2a || top.len() < 32 {
        return;
    }
    let cmd = nv_rs_core::le::idx::u32(top, 8);
    let st = nv_rs_core::le::idx::u32(top, 28);
    if cmd != 0x2080_e0af || st != 0 {
        return;
    }
    let Some(gid) = node.escape_target_gpu_id(escape, top, params) else {
        return;
    };
    let Some(f) = node.gpus.facts_mut(gid) else {
        return;
    };
    let lock = f.locked_gpc_range.to_ndiv_lock();
    if set_gpu_locked_gpc_clocks(gid, lock) {
        if lock.prevent_low_power_idle() {
            signal_gpu_activity(gid);
        }
    } else {
        if let Some(prev) = prev_locked_gpc_range {
            f.locked_gpc_range = prev;
        }
        nv_rs_core::le::idx::put_u32(top, 28, nv_rs_core::rmapi::status::INSUFFICIENT_RESOURCES.0);
    }
}

#[inline]
pub(crate) fn set_gpu_locked_gpc_clocks(
    gpu_id: u32,
    lock: nv_rs_core::gpu::gv100_p0_boost::GpcClockLock,
) -> bool {
    let Some(slot) = power_limit_slot(gpu_id, true) else {
        return false;
    };
    slot.locked_gpc_packed.store(lock.pack(), Ordering::Relaxed);
    slot.locked_gpc_epoch.fetch_add(1, Ordering::Release);
    true
}

#[inline]
pub(crate) fn gpu_locked_gpc_clocks(
    gpu_id: u32,
) -> (nv_rs_core::gpu::gv100_p0_boost::GpcClockLock, u32) {
    power_limit_slot(gpu_id, false)
        .map(|slot| {
            let epoch = slot.locked_gpc_epoch.load(Ordering::Acquire);
            let packed = slot.locked_gpc_packed.load(Ordering::Relaxed);
            (
                nv_rs_core::gpu::gv100_p0_boost::GpcClockLock::unpack(packed),
                epoch,
            )
        })
        .unwrap_or((nv_rs_core::gpu::gv100_p0_boost::GpcClockLock::UNLOCKED, 0))
}

/// `error_notifier`. Returns the number of channels notified.
///
#[cfg(not(nv_rs_edu_guest))]
#[allow(clippy::too_many_arguments)]
unsafe fn rc_recover_fault_inner(
    gpu_id: u32,
    deferred: bool,
    mmu_already_cancelled: bool,
    expected_runtime_gen: u64,
    inst_ptr: u64,
    xid_code: u32,
    fault_word: u32,
    restarts: u64,
    ch_out: *mut u32,
    tsg_out: *mut u32,
    diag_out: *mut u32,
    stale_out: *mut bool,
    retry_out: *mut bool,
) -> u32 {
    // SAFETY: the caller holds `nv_rs_rmapi_lock`, which serializes the node and the engine pool, and each
    // out pointer is null or writable.
    unsafe {
        if !stale_out.is_null() {
            ptr::write(stale_out, false);
        }
        if !retry_out.is_null() {
            ptr::write(retry_out, false);
        }
        let ptr = RMAPI_NODE_PTR;
        if ptr.is_null() || inst_ptr == 0 {
            return 0;
        }
        // The cancel of an MMU fault makes the SM raise MMU_NACK, and the interrupt can queue that before
        // the recovery of the fault masks it. Such a request holds no other error
        // (`requested_warp_esr`). It is dropped with a log line that is no Xid if the channel is gone
        // or a recovery already confirmed its stop, also if the channel started again since. While the recovery of the MMU fault is still to come it
        // waits in the queue: another GPU's fault can go first, with the lock released between the two.
        // Else it stops the channel.
        // SAFETY: the lock serializes the node and the engine pool; both borrows are shared and end
        // with this block.
        if deferred
            && xid_code == nv_rs_core::gpu::rc_recovery::xid::GR_EXCEPTION
            && nv_rs_core::gpu::gv100_irq_service::is_mmu_nack(fault_word)
        {
            let table = &(*ptr).classes.channels;
            let member = |inst| table.same_group_instance(gpu_id, inst, inst_ptr);
            if let Some(engine) = (&*ptr::addr_of!(LIVE_ENGINES)).by_gpu(gpu_id)
                && engine.arch_mode == crate::rmapi_engine::EngineArchMode::VoltaGv100
            {
                let drop = !table.has_live_instance(gpu_id, inst_ptr)
                    || table.stop_confirmed(gpu_id, inst_ptr)
                    || table.restarted_since(gpu_id, inst_ptr, restarts);
                let wait = !drop
                    && engine.runtime_gen == expected_runtime_gen
                    && engine.has_cancelled_fault(&member);
                if drop || wait {
                    if !stale_out.is_null() {
                        ptr::write(stale_out, true);
                    }
                    if wait && !retry_out.is_null() {
                        ptr::write(retry_out, true);
                    }
                    return 0;
                }
            }
        }
        // A second MMU fault of a run that the first one stopped (returns 1), or (Maxwell and Pascal) one from before a
        // confirmed stop: the C side logs it.
        // SAFETY: the lock serializes the node, and the shared borrow ends with this block.
        if (deferred || mmu_already_cancelled)
            && xid_code == nv_rs_core::gpu::rc_recovery::xid::FIFO_MMU_FAULT
        {
            let channels = &(*ptr).classes.channels;
            let second = channels.stopped_by_mmu_fault(gpu_id, inst_ptr);
            if second
                || (deferred && channels.error_of_ended_run(gpu_id, inst_ptr, restarts))
            {
                if !stale_out.is_null() {
                    ptr::write(stale_out, true);
                }
                return u32::from(second);
            }
        }
        // The interrupt could only guess the group of a context-switch timeout. Under this one hold
        // of the RMAPI lock neither the instance nor the hardware group id changes its owner
        // between the check and the teardown. SAFETY: the lock serializes the node and the engine
        // pool; both borrows are shared and end with this statement.
        let unproven_ctxsw_timeout = xid_code
            == nv_rs_core::gpu::gv100_irq_service::XID_FIFO_CTXSW_TIMEOUT
            && !(&(*ptr).classes.channels)
                .live_instance_tsg(gpu_id, inst_ptr)
                .zip((&*ptr::addr_of!(LIVE_ENGINES)).by_gpu(gpu_id))
                .is_some_and(|(tsg, eng)| eng.gr_ctxsw_timeout_confirmed(tsg));
        // Quiesce any bound Linux IRQ handle (`ops.mask` + `disable_irq` + `synchronize_irq`)
        // BEFORE borrowing `&mut LiveEngine` so neither an active IRQ callback nor the
        // adapter's `mask` callback can alias `&mut LiveEngine`.
        let irq_handle = crate::rmapi_engine::lookup_live_irq_handle(gpu_id);
        let irq_quiesced = if !irq_handle.is_null() {
            if quiesce_live_irq_for_gpu(gpu_id, irq_handle) != 0 {
                if !retry_out.is_null() {
                    ptr::write(retry_out, true);
                }
                return 0;
            }
            true
        } else {
            false
        };
        let mut follow_up_faults = crate::rmapi_engine::FatalFaultBatch::new(gpu_id);
        let (
            stale,
            eng_runtime_gen,
            res,
            gr_st,
            fecs_ctx,
            eng_st,
            gr_reset_in_flight,
            refresh_ok,
            pci_for_note,
        ) = {
            let Some(eng) = (&mut *ptr::addr_of_mut!(LIVE_ENGINES)).by_gpu_mut(gpu_id) else {
                if irq_quiesced {
                    let _ = crate::rmapi_engine::rearm_irq_handle(irq_handle);
                }
                if deferred && !stale_out.is_null() {
                    ptr::write(stale_out, true);
                }
                return 0;
            };
            let pre_reset_in_flight = crate::rmapi_engine::is_gr_reset_in_flight(eng.pci);
            if deferred && (expected_runtime_gen == 0 || eng.runtime_gen != expected_runtime_gen) {
                (
                    true,
                    eng.runtime_gen,
                    None,
                    0,
                    0,
                    0,
                    pre_reset_in_flight,
                    true,
                    eng.pci,
                )
            } else {
                let cur_gen = eng.runtime_gen;
                let node = &mut *ptr;
                let mut os = KernelOs;
                // Signal adaptive HBM2 stability backoff only on genuine FB/DRAM ECC Xids
                // (48/63/64/94/95) — never on deferred PGRAPH SM SRAM ECC faults or generic
                // RM/UVM/MMU page faults like Xid 31 (#260).
                if !deferred && nv_rs_core::gpu::hbm_clock::is_hbm_ecc_xid(xid_code) {
                    signal_hbm_instability(
                        gpu_id,
                        nv_rs_core::gpu::hbm_clock::HbmBackoffReason::EccPoisonXid,
                    );
                }
                // Classify ECC poison faults (Xid 94 contained vs Xid 95 uncontained) via EccPoisonController.
                if xid_code == 94 || xid_code == 95 {
                    static mut POISON_CTRL: nv_rs_core::gpu::ecc_poison::EccPoisonController =
                        nv_rs_core::gpu::ecc_poison::EccPoisonController::new(true);
                    let source = if xid_code == 95 {
                        nv_rs_core::gpu::ecc_poison::PoisonSource::NvlinkTlcRx
                    } else {
                        nv_rs_core::gpu::ecc_poison::PoisonSource::FbDram
                    };
                    let _ = (&mut *ptr::addr_of_mut!(POISON_CTRL)).handle_poison_event(
                        source,
                        Some((inst_ptr >> 12) as u32),
                        inst_ptr,
                    );
                }
                // Resolve whether the faulting channel is still live BEFORE force-clearing
                // PGRAPH ESRs or touching runlist scheduling, so a late recovery for an
                // already-closed or retiring (UVM-pinned) channel never swallows another
                // live channel's exception or disrupts shared runlist 0.
                let channel_miss = unproven_ctxsw_timeout
                    || !node.classes.channels.has_live_instance(gpu_id, inst_ptr);
                let mut refresh_ok = true;
                let (res, (gr_st, fecs_ctx, eng_st, gr_in_flight)) = if channel_miss {
                    let (gr, fecs, eng_s) = eng.rc_diag_snapshot(pre_reset_in_flight);
                    if !pre_reset_in_flight && irq_quiesced {
                        refresh_ok = eng.refresh_pgraph_irq_servicer(true, &mut follow_up_faults);
                    }
                    (None, (gr, fecs, eng_s, pre_reset_in_flight))
                } else {
                    // Check shared-GR0 occupancy BEFORE recovering the faulting channel so
                    // destructive GR0 reset / FECS ctxsw recovery never disrupts another TSG
                    // bound to shared runlist 0.
                    let allow_gr0_reset = node
                        .classes
                        .channels
                        .can_reset_shared_gr0_for_instance(gpu_id, inst_ptr);
                    // First clear only currently asserted PGRAPH SM HWW exceptions (`force_all = false`)
                    // so FECS can preempt the faulting TSG cleanly without erasing unrelated concurrent
                    // contexts' ESRs via unconditional broadcast clears, forwarding any distinct
                    // context's pending fatal fault into `follow_up_faults` (skip PGRAPH access while
                    // the runtime kthread owns an in-flight GR0 reset).
                    let pre_clear_vetoed = if !pre_reset_in_flight {
                        eng.rc_clear_pgraph_exceptions_into(
                            false,
                            inst_ptr,
                            Some(&mut follow_up_faults),
                        ) == crate::rmapi_engine::PgraphClearStatus::CaptureRefused
                    } else {
                        true
                    };
                    eng.rc_shared_gr_capture_vetoed = pre_clear_vetoed;
                    let res = node.classes.channels.rc_recover_by_instance(
                        eng, &mut os, gpu_id, inst_ptr, xid_code,
                        1, // NV2080_ENGINE_TYPE_GRAPHICS (`_nv030672rm(1) == 1`)
                    );
                    eng.rc_shared_gr_capture_vetoed = false;
                    let cancel_mmu = !deferred
                        && !mmu_already_cancelled
                        && xid_code != nv_rs_core::gpu::rc_recovery::xid::GR_EXCEPTION;
                    let rl = res.map_or(0, |(_, _, r, _)| r);
                    let has_live_owner = res.is_some();
                    let diag = {
                        let table = &node.classes.channels;
                        eng.rc_clear_engine_faults(
                            rl,
                            cancel_mmu,
                            allow_gr0_reset,
                            inst_ptr,
                            &|inst| {
                                has_live_owner && table.same_group_instance(gpu_id, inst, inst_ptr)
                            },
                            Some(&mut follow_up_faults),
                        )
                    };
                    if !diag.3 {
                        refresh_ok = if irq_quiesced {
                            eng.refresh_pgraph_irq_servicer(false, &mut follow_up_faults)
                        } else {
                            eng.arm_pgraph_irq_capturing(Some(&mut follow_up_faults))
                        };
                    }
                    node.classes.channels.keep_sm_errors(eng, gpu_id, inst_ptr);
                    if xid_code == nv_rs_core::gpu::rc_recovery::xid::FIFO_MMU_FAULT {
                        node.classes.channels.keep_mmu_fault(gpu_id, inst_ptr, fault_word);
                    }
                    (res, diag)
                };
                (
                    false,
                    cur_gen,
                    res,
                    gr_st,
                    fecs_ctx,
                    eng_st,
                    gr_in_flight,
                    refresh_ok,
                    eng.pci,
                )
            }
        };
        // Submit any distinct follow-up fatal faults captured during recovery/refresh BEFORE
        // rearming the quiesced Linux IRQ handle (both strictly AFTER `&mut LiveEngine` has
        // been dropped) so captured faults enter the ring ahead of any newly arriving IRQ.
        crate::rmapi_engine::schedule_pgraph_rc_batch(
            gpu_id,
            eng_runtime_gen,
            &mut follow_up_faults,
        );
        if irq_quiesced {
            if !refresh_ok {
                // `live_irq_mask` only masks managed PFIFO/PGRAPH bits; when refresh fails
                // before all-bank PMC masking (including Pascal `PMC_BIT_HUB`) is verified,
                // fail-close the quiesced C owner so shared INTx stays inhibited and
                // `mask_required` stays latched until recovery succeeds.
                crate::rmapi_engine::fail_closed_irq_handle(irq_handle);
                // Keep the rebuild pending, schedule a bounded delayed retry if no GR reset
                // will provide a wakeup, and skip rearming while PMC mask verification failed.
                crate::rmapi_engine::defer_irq_refresh_retry(gpu_id, pci_for_note);
            } else if gr_reset_in_flight || crate::rmapi_engine::is_gr_reset_in_flight(pci_for_note)
            {
                // Do not rearm PGRAPH IRQs while the runtime kthread still owns GR0; mask
                // all PMC sources and defer servicer refresh + IRQ rearm until
                // `nv_rs_runtime_gr_reset_complete` wakes the deferred PGRAPH worker.
                // Re-check after setting the flag so a reset that completed right before
                // the store still schedules the wakeup.
                mask_all_or_fail_close_irq_for_gpu(gpu_id, irq_handle);
                crate::rmapi_engine::mark_irq_rearm_after_gr_reset(gpu_id, pci_for_note);
                if !crate::rmapi_engine::is_gr_reset_in_flight(pci_for_note) {
                    crate::rmapi_engine::notify_gr_reset_complete(pci_for_note);
                }
            } else {
                finish_quiesced_irq_rearm(gpu_id, irq_handle, pci_for_note);
            }
        } else if !refresh_ok {
            // Initial/recovery binding or arming failed transiently while no live IRQ
            // handle was bound: schedule a bounded delayed retry so deferred servicing
            // re-runs `arm_pgraph_irq_capturing` to complete binding and arming.
            crate::rmapi_engine::defer_irq_refresh_retry(gpu_id, pci_for_note);
        }
        if stale {
            if !stale_out.is_null() {
                ptr::write(stale_out, true);
            }
            return 0;
        }
        if !diag_out.is_null() {
            ptr::write(diag_out, gr_st);
            ptr::write(diag_out.add(1), fecs_ctx);
            ptr::write(diag_out.add(2), eng_st);
        }
        if let Some((chid, tsg_id, _rl, notified)) = res {
            static mut RC_WD: nv_rs_core::gpu::rc_watchdog::RcWatchdog =
                nv_rs_core::gpu::rc_watchdog::RcWatchdog::new();
            let _ = (&mut *ptr::addr_of_mut!(RC_WD)).poll_channel(0, chid, xid_code, false);
            if !ch_out.is_null() {
                ptr::write(ch_out, chid);
            }
            if !tsg_out.is_null() {
                ptr::write(tsg_out, tsg_id);
            }
            notified
        } else {
            0
        }
    }
}

/// # Safety
/// Caller holds `nv_rs_rmapi_lock`. `ch_out`, `tsg_out`, `diag_out`, `stale_out`, and `retry_out` are
/// optional writable pointers. `stale_out`: the Xid 31 of this channel stopped it already, so this fault
/// of the same run gives no recovery and no Xid.
#[unsafe(no_mangle)]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn nv_rs_rmapi_rc_recover_fault(
    gpu_id: u32,
    inst_ptr: u64,
    xid_code: u32,
    mmu_already_cancelled: bool,
    ch_out: *mut u32,
    tsg_out: *mut u32,
    diag_out: *mut u32,
    stale_out: *mut bool,
    retry_out: *mut bool,
) -> u32 {
    /// What a debugger session reads for an Xid 31 of this path, which has no INFO word: the same
    /// for every fault. Laid out as `kgmmuGetFaultInfoFromFaultPckt_GV100` (open-gpu-kernel-modules)
    /// does: valid (31), HUB client (20), atomic access (19:16), replayable (7), no PDE (4:0).
    const NO_MMU_FAULT_INFO: u32 = 0x8012_0080;
    if !stale_out.is_null() {
        // SAFETY: caller passed an optional writable `bool` out-pointer.
        unsafe { ptr::write(stale_out, false) };
    }
    if !retry_out.is_null() {
        // SAFETY: caller passed an optional writable `bool` out-pointer.
        unsafe { ptr::write(retry_out, false) };
    }
    #[cfg(nv_rs_edu_guest)]
    {
        let _ = (
            gpu_id,
            inst_ptr,
            xid_code,
            mmu_already_cancelled,
            ch_out,
            tsg_out,
            diag_out,
        );
        0
    }
    #[cfg(not(nv_rs_edu_guest))]
    // SAFETY: the caller keeps the contract of `rc_recover_fault_inner`: the lock and the out pointers.
    unsafe {
        rc_recover_fault_inner(
            gpu_id,
            false,
            mmu_already_cancelled,
            0,
            inst_ptr,
            xid_code,
            NO_MMU_FAULT_INFO,
            0,
            ch_out,
            tsg_out,
            diag_out,
            stale_out,
            retry_out,
        )
    }
}

/// Re-inserts a popped replayable cancelled fault identity at the front of `gpu_id`'s
/// recovery queue when RC recovery requested a retry (for example because IRQ quiesce was
/// busy).
///
/// # Safety
/// Caller holds `nv_rs_rmapi_node_lock`, serializing all `LIVE_ENGINES` access.
#[unsafe(no_mangle)]
#[inline(never)]
pub unsafe extern "C" fn nv_rs_rmapi_requeue_replayable_cancelled(
    gpu_id: u32,
    inst_ptr: u64,
    page_va: u64,
) {
    #[cfg(nv_rs_edu_guest)]
    {
        let _ = (gpu_id, inst_ptr, page_va);
    }
    #[cfg(not(nv_rs_edu_guest))]
    {
        // SAFETY: caller holds `nv_rs_rmapi_node_lock`, serializing `LIVE_ENGINES`.
        let _ = unsafe {
            (&mut *ptr::addr_of_mut!(LIVE_ENGINES))
                .requeue_replayable_cancelled(gpu_id, inst_ptr, page_va)
        };
    }
}

/// Whether a cancelled replayable fault of any GPU still waits for its delivery: the fault worker
/// asks before it drops that reason to run.
///
/// # Safety
/// Caller holds `nv_rs_rmapi_node_lock`, serializing all `LIVE_ENGINES` access.
#[unsafe(no_mangle)]
#[inline(never)]
pub unsafe extern "C" fn nv_rs_rmapi_has_ready_cancelled() -> bool {
    #[cfg(nv_rs_edu_guest)]
    {
        false
    }
    #[cfg(not(nv_rs_edu_guest))]
    {
        // SAFETY: caller holds `nv_rs_rmapi_node_lock`, serializing `LIVE_ENGINES`.
        unsafe { (&*ptr::addr_of!(LIVE_ENGINES)).has_ready_cancelled() }
    }
}

/// Whether the take of any GPU still owes managed pages ([`retry_take_backfills`]): the fault worker asks before it
/// drops that reason to run.
///
/// # Safety
/// Caller holds `nv_rs_rmapi_node_lock`, serializing all `LIVE_ENGINES` access.
#[unsafe(no_mangle)]
#[inline(never)]
pub unsafe extern "C" fn nv_rs_rmapi_owes_take_backfill() -> bool {
    #[cfg(nv_rs_edu_guest)]
    {
        false
    }
    #[cfg(not(nv_rs_edu_guest))]
    {
        // SAFETY: caller holds `nv_rs_rmapi_node_lock`, serializing `LIVE_ENGINES`.
        unsafe { (*ptr::addr_of!(LIVE_ENGINES)).owed_take_backfills().len != 0 }
    }
}

/// Clears `fault_rc_queued` on terminal RC worker abandonment (caller holds `nv_rs_rmapi_lock`).
#[unsafe(no_mangle)]
#[inline(never)]
pub unsafe extern "C" fn nv_rs_rmapi_rc_abandon_pgraph_fault(gpu_id: u32, runtime_gen: u64, inst_ptr: u64, xid_code: u32) {
    #[cfg(nv_rs_edu_guest)]
    let _ = (gpu_id, runtime_gen, inst_ptr, xid_code);
    #[cfg(not(nv_rs_edu_guest))]
    // SAFETY: caller holds `nv_rs_rmapi_lock`, serializing `LIVE_ENGINES` and `RMAPI_NODE_PTR`.
    unsafe {
        let live = (&*ptr::addr_of!(LIVE_ENGINES)).by_gpu(gpu_id).is_some_and(|e| e.runtime_gen == runtime_gen);
        if runtime_gen != 0 && live && let Some(node) = RMAPI_NODE_PTR.as_mut() {
            node.classes.channels.clear_fault_rc_queued(gpu_id, inst_ptr, xid_code);
        }
    }
}

/// `fault_word` is the INFO word of the fault for an Xid 31 and the warp ESR of the SM for an Xid 13;
/// the other Xids do not use it. `restarts`: [`nv_rs_core::rmapi::channel::restarts`] after the
/// interrupt read the error. `stale_out` and `retry_out` both set: an MMU_NACK that waits for the
/// recovery of a cancelled MMU fault, to be asked again. `retry_out` alone: the IRQ handle did not
/// quiesce. `stale_out` alone: no channel is stopped, and 1 instead of 0 is returned for another MMU
/// fault of a channel that its Xid 31 stopped.
///
/// # Safety
/// Caller holds `nv_rs_rmapi_lock`. `ch_out`, `tsg_out`, `diag_out`, `stale_out`, and `retry_out`
/// are optional writable pointers.
#[unsafe(no_mangle)]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn nv_rs_rmapi_rc_recover_pgraph_fault(
    gpu_id: u32,
    runtime_gen: u64,
    inst_ptr: u64,
    xid_code: u32,
    fault_word: u32,
    restarts: u64,
    ch_out: *mut u32,
    tsg_out: *mut u32,
    diag_out: *mut u32,
    stale_out: *mut bool,
    retry_out: *mut bool,
) -> u32 {
    #[cfg(nv_rs_edu_guest)]
    {
        let _ = (
            gpu_id,
            runtime_gen,
            inst_ptr,
            xid_code,
            fault_word,
            restarts,
            ch_out,
            tsg_out,
            diag_out,
            stale_out,
            retry_out,
        );
        0
    }
    // SAFETY: the caller keeps the contract of `rc_recover_fault_inner`: the lock and the out pointers.
    #[cfg(not(nv_rs_edu_guest))]
    unsafe {
        rc_recover_fault_inner(
            gpu_id,
            true,
            false,
            runtime_gen,
            inst_ptr,
            xid_code,
            fault_word,
            restarts,
            ch_out,
            tsg_out,
            diag_out,
            stale_out,
            retry_out,
        )
    }
}

/// Writes the log text of an MMU fault at `va` into `out` and ends it with a zero. The words come from
/// `info`, the INFO word of the fault, on a Pascal GPU; other GPUs lay it out in another way and get
/// the address only.
///
/// # Safety
/// Caller holds `nv_rs_rmapi_lock`. `out` is writable for `len` bytes.
#[unsafe(no_mangle)]
#[inline(never)]
pub unsafe extern "C" fn nv_rs_rmapi_mmu_fault_text(
    gpu_id: u32,
    va: u64,
    info: u32,
    out: *mut u8,
    len: usize,
) {
    #[cfg(nv_rs_edu_guest)]
    let architecture = {
        let _ = gpu_id;
        0
    };
    // SAFETY: the caller holds the lock of the node.
    #[cfg(not(nv_rs_edu_guest))]
    let architecture = unsafe {
        let ptr = RMAPI_NODE_PTR;
        if ptr.is_null() { None } else { (&*ptr).gpus.facts(gpu_id) }
    }
    .map_or(0, |facts| facts.arch()[0]);
    // SAFETY: the caller hands `len` writable bytes.
    let out = unsafe { slice::from_raw_parts_mut(out, len) };
    if let Some((end, out)) = out.split_last_mut() {
        *end = 0;
        let info = (architecture == 0x130).then_some(info);
        let used = nv_rs_core::gpu::pascal_mmu_fault::text(out, va, info);
        if let Some(end) = out.get_mut(used) {
            *end = 0;
        }
    }
}

/// Services pending PFIFO/PGRAPH interrupts on `gpu_id` under the RM API node lock, without
/// the IRQ quiesce of `nv_rs_rmapi_service_interrupts_for_gpu`: the GP100 IRQ thread already
/// owns the stall service (`gp100_events.rs`) and only needs the engine-side service.
///
/// # Safety
/// Caller holds `nv_rs_rmapi_lock`.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn service_gpu_interrupts(gpu_id: u32) {
    let engines = unsafe { &mut *ptr::addr_of_mut!(LIVE_ENGINES) };
    engines.service_interrupts_for_gpu(gpu_id);
}

/// Services pending PFIFO/PGRAPH interrupts on `gpu_id` (used by the deferred PGRAPH RC
/// worker to drain a polling-mode exception once ring capacity becomes available).
/// Quiesces any bound live PCI IRQ handle before borrowing `LIVE_ENGINES` and rearms it
/// only after dropping the mutable borrow so polling and IRQ threads never alias.
///
/// # Safety
/// Caller holds `nv_rs_rmapi_lock`.
#[unsafe(no_mangle)]
#[inline(never)]
pub unsafe extern "C" fn nv_rs_rmapi_service_interrupts_for_gpu(gpu_id: u32) {
    #[cfg(nv_rs_edu_guest)]
    {
        let _ = gpu_id;
    }
    #[cfg(not(nv_rs_edu_guest))]
    // SAFETY: Caller holds `nv_rs_rmapi_lock`; `LIVE_ENGINES` access does not alias IRQ callbacks.
    unsafe {
        if gpu_id == 0 {
            return;
        }
        let pci_precheck = {
            let engines = &*ptr::addr_of!(LIVE_ENGINES);
            engines
                .by_gpu(gpu_id)
                .map_or(core::ptr::null_mut(), |e| e.pci)
        };
        if !pci_precheck.is_null() && crate::rmapi_engine::is_gr_reset_in_flight(pci_precheck) {
            // Do not silently drop `0x2080_1702` / deferred poll requests while the runtime
            // kthread owns GR0: record a deferred poll and replay as soon as GR0 reset ends.
            crate::rmapi_engine::mark_poll_after_gr_reset(gpu_id, pci_precheck);
            if !crate::rmapi_engine::is_gr_reset_in_flight(pci_precheck) {
                crate::rmapi_engine::notify_gr_reset_complete(pci_precheck);
            }
            return;
        }
        let irq_handle = crate::rmapi_engine::lookup_live_irq_handle(gpu_id);
        let irq_quiesced = if !irq_handle.is_null() {
            if quiesce_live_irq_for_gpu(gpu_id, irq_handle) != 0 {
                // The worker has already consumed this poll request and a fail-closed
                // quiesce failure disarms the C owner with `mask_required` set; schedule
                // delayed retries (fast then slow backoff while present) so servicing
                // and rearm recover automatically without an external event.
                crate::rmapi_engine::defer_irq_refresh_retry(gpu_id, pci_precheck);
                return;
            }
            true
        } else {
            false
        };
        let mut follow_up_faults = crate::rmapi_engine::FatalFaultBatch::new(gpu_id);
        let (eng_runtime_gen, pci_for_note, refresh_ok, poll_outcome) = {
            let engines = &mut *ptr::addr_of_mut!(LIVE_ENGINES);
            let deferred_rearm = crate::rmapi_engine::take_irq_rearm_after_gr_reset(gpu_id);
            let mut refresh_ok = true;
            if let Some(eng) = engines.by_gpu_mut(gpu_id) {
                if eng.retry_pending_rc_sched_restores() {
                    crate::uvm_interface_ffi::queue_backing_reclaim();
                }
                if deferred_rearm && irq_quiesced {
                    refresh_ok = eng.refresh_pgraph_irq_servicer(false, &mut follow_up_faults);
                }
            }
            let poll_outcome =
                engines.service_interrupts_for_gpu_outcome(gpu_id, &mut follow_up_faults);
            if deferred_rearm
                && !irq_quiesced
                && let Some(eng) = engines.by_gpu_mut(gpu_id)
            {
                // Run after `service_interrupts_for_gpu` so binding and arming the
                // Linux IRQ owner never races with polled PFIFO/PGRAPH servicing.
                refresh_ok = eng.arm_pgraph_irq_capturing(Some(&mut follow_up_faults));
            }
            let (gen_val, pci_val) = engines
                .by_gpu_mut(gpu_id)
                .map_or((0, core::ptr::null_mut()), |e| (e.runtime_gen, e.pci));
            (gen_val, pci_val, refresh_ok, poll_outcome)
        };
        crate::rmapi_engine::schedule_pgraph_rc_batch(
            gpu_id,
            eng_runtime_gen,
            &mut follow_up_faults,
        );
        match poll_outcome {
            crate::rmapi_engine::PfifoPollOutcome::BudgetExhausted => {
                // Yield via a 1 ms delayed poll so a continuously reasserting PGRAPH source
                // with `live_pci_irq=0` cannot spin the RC worker unboundedly.
                crate::rmapi_engine::request_pgraph_rc_poll(gpu_id, Some(1));
            }
            crate::rmapi_engine::PfifoPollOutcome::Deferred => {
                // Capacity-aware follow-up: `nv_rs_pgraph_rc_work_fn` only polls when
                // `(count + reserved) < RING_CAP`, so a full RC ring waits until capacity
                // frees while a full local 8-entry batch resumes cleanly after flushing.
                crate::rmapi_engine::request_pgraph_rc_poll(gpu_id, None);
            }
            crate::rmapi_engine::PfifoPollOutcome::RetryableIoError => {
                crate::rmapi_engine::request_pgraph_rc_poll(gpu_id, Some(5));
            }
            crate::rmapi_engine::PfifoPollOutcome::Complete => {}
        }
        if !refresh_ok {
            if irq_quiesced {
                // `live_irq_mask` only masks managed PFIFO/PGRAPH bits; when refresh fails
                // before all-bank PMC masking (including Pascal `PMC_BIT_HUB`) is verified,
                // fail-close the quiesced C owner so shared INTx stays inhibited and
                // `mask_required` stays latched until recovery succeeds.
                crate::rmapi_engine::fail_closed_irq_handle(irq_handle);
            }
            // Requeue the deferred rebuild, schedule a bounded delayed retry if no GR reset
            // will provide a wakeup, and skip rearming until PMC mask verification succeeds.
            crate::rmapi_engine::defer_irq_refresh_retry(gpu_id, pci_for_note);
        } else if irq_quiesced {
            finish_quiesced_irq_rearm(gpu_id, irq_handle, pci_for_note);
        }
    }
}

/// Recovers any latched `all_bank_fail_closed` state on `irq_handle` (verifying
/// all PMC interrupt banks are masked under `LIVE_ENGINES`) and then quiesces
/// `irq_handle` with `&mut LiveEngine` dropped so IRQ callbacks never alias
/// `&mut LiveEngine`.
///
/// # Safety
/// Caller holds `nv_rs_rmapi_lock` with no active `LIVE_ENGINES` borrow, and
/// `irq_handle` is the live IRQ owner published for `gpu_id`.
#[cfg(not(nv_rs_edu_guest))]
unsafe fn quiesce_live_irq_for_gpu(gpu_id: u32, irq_handle: *mut core::ffi::c_void) -> i32 {
    if irq_handle.is_null() {
        return 0;
    }
    // SAFETY: Caller holds `nv_rs_rmapi_lock` with no active `LIVE_ENGINES` borrow,
    // and `all_bank_fail_closed` guarantees the C IRQ owner is already disarmed and
    // synchronized (`nv_rs_irq_arm` refuses rearm while the latch is set).
    if unsafe { crate::rmapi_engine::is_irq_all_bank_fail_closed(irq_handle) } {
        let recovered = {
            // SAFETY: Serialized by `nv_rs_rmapi_lock`; borrow ends before `quiesce_irq_handle`.
            let engines = unsafe { &mut *ptr::addr_of_mut!(LIVE_ENGINES) };
            engines
                .by_gpu_mut(gpu_id)
                .is_none_or(|eng| eng.recover_all_bank_fail_closed(irq_handle))
        };
        if !recovered {
            return -5;
        }
    }
    // SAFETY: Any `&mut LiveEngine` borrow above has ended; `irq_handle` is live.
    unsafe { crate::rmapi_engine::quiesce_irq_handle(irq_handle) }
}

/// Masks all PMC interrupt banks for `gpu_id` (dropping `&mut LiveEngine` before
/// calling C IRQ teardown helpers) and fail-closes `irq_handle` if masking cannot
/// be verified.
///
/// # Safety
/// Caller holds `nv_rs_rmapi_lock` with no active `LIVE_ENGINES` borrow, and
/// `irq_handle` belongs to `gpu_id`.
#[cfg(not(nv_rs_edu_guest))]
unsafe fn mask_all_or_fail_close_irq_for_gpu(gpu_id: u32, irq_handle: *mut core::ffi::c_void) {
    let masked_ok = {
        // SAFETY: Caller holds `nv_rs_rmapi_lock` with no active `LIVE_ENGINES` borrow.
        let engines = unsafe { &mut *ptr::addr_of_mut!(LIVE_ENGINES) };
        engines
            .by_gpu_mut(gpu_id)
            .is_none_or(crate::rmapi_engine::LiveEngine::mask_all_after_rearm_failure)
    };
    if !masked_ok {
        // SAFETY: `irq_handle` is the live IRQ owner and `&mut LiveEngine` is dropped.
        unsafe { crate::rmapi_engine::fail_closed_irq_handle(irq_handle) };
    }
}

/// Rearms a quiesced live IRQ handle and resets refresh retry accounting on
/// success. On rearm failure, verifies all PMC banks are masked (fail-closing
/// `irq_handle` if masking fails) and schedules a bounded delayed retry.
///
/// # Safety
/// Caller holds `nv_rs_rmapi_lock` with no `&mut LiveEngine` borrow active,
/// and `irq_handle` / `pci_for_note` belong to `gpu_id`.
#[cfg(not(nv_rs_edu_guest))]
unsafe fn finish_quiesced_irq_rearm(
    gpu_id: u32,
    irq_handle: *mut core::ffi::c_void,
    pci_for_note: *mut core::ffi::c_void,
) {
    // SAFETY: Caller holds `nv_rs_rmapi_lock` with no `&mut LiveEngine` borrow active.
    let rearm_err = unsafe { crate::rmapi_engine::rearm_irq_handle(irq_handle) };
    if rearm_err != 0 {
        // SAFETY: Caller guarantees `pci_for_note` is the GPU's live PCI handle or null.
        unsafe { crate::rmapi_engine::note_irq_rearm_failure(pci_for_note, rearm_err) };
        // SAFETY: Caller holds `nv_rs_rmapi_lock` and `rearm_irq_handle` has returned.
        unsafe { mask_all_or_fail_close_irq_for_gpu(gpu_id, irq_handle) };
        crate::rmapi_engine::defer_irq_refresh_retry(gpu_id, pci_for_note);
        return;
    }
    crate::rmapi_engine::reset_irq_refresh_retries(gpu_id);
}

/// Retries any pending RC `SCHED_DISABLE` restore holds across active engines, and the channel
/// enables that a stop of their group left owed, under the RMAPI lock (invoked by the UVM
/// deferred reclaim worker so occupied runlists do not wait for fresh workload submissions).
///
/// # Safety
/// Caller holds `nv_rs_rmapi_lock`.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn retry_pending_restores() -> bool {
    // SAFETY: the caller's lock serialises every use of the live engines and of the RMAPI node.
    let (engines, node) = unsafe {
        (
            &mut *ptr::addr_of_mut!(LIVE_ENGINES),
            RMAPI_NODE_PTR.as_mut(),
        )
    };
    let sched = engines.retry_pending_rc_sched_restores();
    let enables = node.is_some_and(|node| node.classes.channels.retry_owed_enables(engines));
    sched || enables
}

/// PCI facts of a GPU this driver has bound, as the PCI probe saw them.
#[repr(C)]
pub struct RmapiGpu {
    pub domain: u32,
    pub bus: u8,
    pub slot: u8,
    pub function: u8,
    /// Bit 0: the primary device (boot VGA or firmware console on the GPU; `nv_rs_rmapi_gpu_desc.primary`).
    /// Bit 1: the device sits behind a translating IOMMU (non-identity domain).
    pub reserved: u8,
    pub vendor: u16,
    pub device: u16,
    pub irq: u32,
    pub bar0: u64,
    pub bar0_size: u64,
    pub bar1: u64,
    pub bar1_size: u64,
    pub bar2: u64,
    pub bar2_size: u64,
    pub subsystem_vendor: u16,
    pub subsystem: u16,
    pub revision: u8,
    /// PMC_BOOT_0 as the PCI probe read it.
    pub boot0: u32,
    /// PCI class code (`pdev->class`: base, sub, programming interface).
    pub pci_class: u32,
    /// Bitmask of minor numbers still draining on the C side; skipped when assigning a minor.
    pub reserved_minors: u32,
}

/// One buffer the C side writes to user memory after `nv_rs_rmapi_execute`.
#[repr(C)]
pub struct RmapiWrite {
    pub address: u64,
    pub data: *const u8,
    pub length: usize,
    pub inline_data: [u8; 64],
    pub use_inline: bool,
}

#[inline]
fn is_aligned(node: *mut Node) -> bool {
    (node as usize).is_multiple_of(mem::align_of::<Node>())
}

fn valid(node: *mut Node) -> bool {
    !node.is_null() && is_aligned(node)
}

/// Returns a shared reference to the initialized, aligned global RM API node.
/// Separate from [`live_rmapi_node_mut`] so shared readers never form `&mut Node`.
///
/// # Safety
/// Caller holds the RM API node lock (or otherwise prevents concurrent `&mut Node`).
#[inline]
unsafe fn live_rmapi_node_ref<'a>() -> Option<&'a Node> {
    #[cfg(not(nv_rs_edu_guest))]
    unsafe {
        let node = RMAPI_NODE_PTR;
        if node.is_null() {
            return None;
        }
        if !is_aligned(node) {
            return None;
        }
        Some(&*node)
    }
    #[cfg(nv_rs_edu_guest)]
    {
        None
    }
}

/// Returns an exclusive reference to the initialized, aligned global RM API node.
///
/// # Safety
/// Caller holds exclusive access to the RM API node (e.g. `nv_rs_rmapi_lock`).
#[inline]
unsafe fn live_rmapi_node_mut<'a>() -> Option<&'a mut Node> {
    #[cfg(not(nv_rs_edu_guest))]
    unsafe {
        let node = RMAPI_NODE_PTR;
        if node.is_null() {
            return None;
        }
        if !is_aligned(node) {
            return None;
        }
        Some(&mut *node)
    }
    #[cfg(nv_rs_edu_guest)]
    {
        None
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_rmapi_state_size() -> usize {
    mem::size_of::<Node>()
}
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_rmapi_state_align() -> usize {
    mem::align_of::<Node>()
}

/// # Safety
/// `node` is exclusive writable storage of `nv_rs_rmapi_state_size()` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rmapi_init(node: *mut Node) -> i32 {
    unsafe {
        if !valid(node) {
            return EINVAL;
        }
        // Byte copy of the constant initial value: no large temporary, no memcpy call.
        let source = ptr::addr_of!(EMPTY).cast::<mem::MaybeUninit<u8>>();
        let target = node.cast::<mem::MaybeUninit<u8>>();
        for index in 0..mem::size_of::<Node>() {
            ptr::write_volatile(target.add(index), ptr::read_volatile(source.add(index)));
        }
        // `sysConstruct` (620.85.02 `system.c:202-204`): the load's wall-clock time names this RM instance (0x139).
        let now = crate::clock::LinuxClock.system_time();
        (&mut *node).gpus.props.rm_instance_id =
            nv_rs_core::rmapi::client::rm_instance_id_at(now.seconds, now.microseconds);
        #[cfg(not(nv_rs_edu_guest))]
        {
            RMAPI_NODE_PTR = node;
        }
        0
    }
}

#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
pub(crate) fn test_rmapi_node() -> TestRmapiNode {
    let node = std::boxed::Box::into_raw(std::boxed::Box::<Node>::new_uninit()).cast::<Node>();
    let previous = unsafe { RMAPI_NODE_PTR };
    assert_eq!(unsafe { nv_rs_rmapi_init(node) }, 0);
    TestRmapiNode { node, previous }
}

#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
pub(crate) struct TestRmapiNode {
    pub(crate) node: *mut Node,
    previous: *mut Node,
}

#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
impl Drop for TestRmapiNode {
    fn drop(&mut self) {
        unsafe {
            RMAPI_NODE_PTR = self.previous;
            drop(std::boxed::Box::from_raw(self.node));
        }
    }
}

/// Checks a UVM path that maps memory on GPU `target`: `kind_on(client, handle, format_type)` maps the object there and returns the
/// PTE kind it wrote, `None` for an empty entry. `target` is in turn a GB20x, a TU104 and a GPU before Turing; the
/// memory is its own, a TU104's or that of a Volta with GPU id 0. What the path makes of the Volta's kinds:
/// `block_linear` of 0xfe on the TU104, `depth` of 0x11 (S8Z24) on the GB20x.
#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
pub(crate) fn check_uvm_kinds(
    target: u32,
    block_linear: u8,
    depth: Option<u8>,
    mut kind_on: impl FnMut(u32, u32, u32) -> Option<u8>,
) {
    use nv_rs_core::{
        gpu::chip_arch::BootId,
        rmapi::{
            memory::{Backing, Object},
            server::{Alloc, NoObjects},
            status,
        },
    };
    const VOLTA: u32 = 0;
    const TURING: u32 = 0x200;
    const DEVICE: u32 = 0x2000;
    const PAGES: u64 = 0x9000_0000;
    let pinned = Backing::UserPages {
        lock: PAGES,
        pages: PAGES,
        writable: true,
        gpu_cacheable: false,
        pte_kind: 0,
    };
    let system = |pte_kind| Backing::System {
        pages: PAGES,
        contiguous: true,
        cache: 0,
        gpu_cacheable: false,
        kernel_mapped: false,
        shared: false,
        pte_kind,
        spilled: false,
    };
    let video = |pte_kind| Backing::Video {
        offset: 0x1_0000,
        bytes: 0x1000,
        page: 0x1000,
        pte_kind,
        scatter_id: 0,
    };

    let test_node = test_rmapi_node();
    let caller = Caller {
        owner: 1,
        pid: std::process::id(),
        admin: true,
        gpu_access: u32::MAX,
        pinned: false,
    };
    let mut root = Alloc {
        root: 0,
        parent: 0,
        new: 0,
        class: 0x41,
        flags: 0,
    };
    {
        // SAFETY: `test_node` owns the node, and nothing else refers to it before `kind_on` runs.
        let server = unsafe { &mut (*test_node.node).server };
        assert_eq!(
            server.alloc(&caller, &mut root, false, &mut [], &mut NoObjects),
            status::OK
        );
        server
            .import_resource(
                &caller,
                root.new,
                root.new,
                &mut { DEVICE },
                0x80,
                0xe0ac20,
                false,
            )
            .unwrap();
    }
    let client = root.new;
    let mut handle = 0x3000;
    let mut check = |cases: &[(u32, Backing, Option<u8>)], format_type| {
        for &(gpu, backing, expected) in cases {
            handle += 1;
            {
                // SAFETY: as above; the reference ends before `kind_on` looks the object up.
                let node = unsafe { &mut *test_node.node };
                assert_eq!(
                    node.register_external_user_pages(client, DEVICE, handle, gpu, PAGES, 0x1000),
                    status::OK
                );
                let object = node.classes.memory.remove(client, handle).unwrap();
                node.classes
                    .memory
                    .insert(Object { backing, ..object })
                    .unwrap();
            }
            assert_eq!(
                kind_on(client, handle, format_type),
                expected,
                "{backing:x?} of GPU {gpu:#x}"
            );
        }
    };
    // GB20x: its own depth kinds become the generic ones, a TU104's stay
    let gb20x = [
        (VOLTA, system(0), Some(6)),
        (VOLTA, pinned, Some(6)),
        (VOLTA, system(0x11), depth),
        (TURING, system(6), Some(6)),
        (TURING, system(1), Some(1)),
        (target, system(1), Some(6)),
        (target, video(1), Some(6)),
        (target, video(0x0b), Some(9)),
    ];
    let tu104 = [
        (VOLTA, system(0), Some(6)),
        (VOLTA, system(0x11), Some(0x11)),
        (VOLTA, system(0xfe), Some(block_linear)),
        (target, video(1), Some(1)),
    ];
    let before_turing = [
        (TURING, system(6), Some(0)),
        (TURING, pinned, Some(0)),
        (TURING, system(1), Some(1)),
        (target, system(0xfe), Some(0xfe)),
        (target, video(0xfe), Some(0xfe)),
    ];
    crate::gsp_bringup::with_test_session(TURING, || {
        for (boot0, cases) in [(0x1b20_00a1, &gb20x[..]), (0x1640_00a1, &tu104[..])] {
            crate::ga10x_gsp::with_test_enodev_transport(false, |gsp| {
                gsp.boot_id = BootId::from_pmc_boot(boot0, boot0);
                crate::ga10x::with_test_control_gpu(target, gsp, || {
                    let gpu = crate::ga10x::get(target).unwrap();
                    gpu.mem.v3 = gpu.gmk_only_kinds();
                    check(cases, 0);
                    check(&[(VOLTA, system(1), Some(6))], 1);
                });
            });
        }
        check(&before_turing, 0);
        check(&[(TURING, system(1), Some(0xfe))], 1);
    });
}

#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
pub(crate) fn lock_test_engine_pool() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    // A failed test poisons the lock; the tests after it must still run their own checks.
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn rmapi_shutdown_refuses_to_drop_the_node_with_unresolved_engine_retirement() {
    const GPU_ID: u32 = 0xec00_0111;
    let _lock = lock_test_engine_pool();
    let node = test_rmapi_node();
    let engines = test_engine_pool();
    unsafe { (&mut *engines).set_test_unmap_recovery(GPU_ID) };
    let result = unsafe { nv_rs_rmapi_close(node.node, CLOSE_SHUTDOWN_OWNER) };
    assert_eq!(result, EBUSY);
    assert_eq!(unsafe { RMAPI_NODE_PTR }, node.node);
    assert!(unsafe { (&*engines).has_retained_recovery(GPU_ID) });
    unsafe { (&mut *engines).clear_test_engine() };
}

/// The words of the INFO word are for Pascal only; every text ends with a zero inside its buffer.
#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn an_mmu_fault_is_put_in_words_on_a_pascal_gpu_only() {
    const VA: u64 = 0xde_adbe_0000;
    const INFO: u32 = 0x0001_0100;
    let _lock = lock_test_engine_pool();
    let node = test_rmapi_node();
    let p100 = add_test_gpu(node.node, 0x5f, 0x15f8, 0x1300_00a1);
    let m40 = add_test_gpu(node.node, 0x60, 0x17fd, 0x1200_00a1);
    let text = |gpu_id: u32, len: usize| {
        let mut out = [0xffu8; 160];
        // SAFETY: the test owns the node; `out` has at least `len` bytes.
        unsafe { nv_rs_rmapi_mmu_fault_text(gpu_id, VA, INFO, out.as_mut_ptr(), len) };
        assert!(out[len..].iter().all(|&byte| byte == 0xff));
        let text = core::ffi::CStr::from_bytes_until_nul(&out[..len]).unwrap();
        std::string::String::from(text.to_str().unwrap())
    };
    let whole = "MMU Fault: ENGINE GRAPHICS GPC0 GPCCLIENT_T1_0 faulted @ 0xde_adbe0000. \
                 Fault is of type FAULT_PDE ACCESS_TYPE_WRITE";
    assert_eq!(text(p100, 160), whole);
    assert_eq!(text(p100, 11), &whole[..10]);
    for other in [m40, 0x6100] {
        assert_eq!(text(other, 160), "MMU Fault: faulted @ 0xde_adbe0000");
    }
}

/// The end of a runtime takes the GPU's NVLinks out of the facts, also when the GPU was removed
/// before it, and leaves a link between two other GPUs alone.
#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn a_stopped_runtime_leaves_no_nvlink_in_the_facts() {
    use nv_rs_core::gpu::nvlink::NvlinkLiveLinkInfo;
    let _lock = lock_test_engine_pool();
    let _quarantine = crate::gsp_quarantine::test_quarantine_lock();
    crate::gsp_bringup::reset_native_quarantine_for_test();
    let test_node = test_rmapi_node();
    let node = test_node.node;
    let [a, b, c] = [4, 5, 6].map(|bus| add_test_gpu(node, bus, 0x1db5, 0x1400_00a1));
    let down = NvlinkLiveLinkInfo::default();
    let to = |remote_gpu_id| NvlinkLiveLinkInfo {
        active: true,
        remote_gpu_id,
        remote_link: 1,
    };
    // SAFETY: the test owns the node, and no reference into it is held across a call.
    let links = |gpu_id| unsafe { (*node).gpus.facts(gpu_id).unwrap().nvlink_links };
    for (gpu_id, first, second) in [(a, b, c), (b, a, c), (c, a, b)] {
        // SAFETY: as above.
        let facts = unsafe { (*node).gpus.facts_mut(gpu_id).unwrap() };
        facts.nvlink_links = [to(first), to(second), down, down, down, down];
        facts.active_nvlink_mask = 3;
    }
    let stop = |gpu_id| {
        nv_rs_test_pci_gpu_id_set(gpu_id);
        // SAFETY: the lock and PCI stubs do not read the handle; no engine is active.
        let result = unsafe { deactivate_runtime(ptr::dangling_mut()) };
        nv_rs_test_pci_gpu_id_set(u32::MAX);
        assert_eq!(result, Ok(()));
    };

    stop(a);
    assert_eq!(links(a), [down; 6]);
    // SAFETY: as above.
    let mask = |gpu_id| unsafe { (*node).gpus.facts(gpu_id).unwrap().active_nvlink_mask };
    assert_eq!((mask(a), mask(b), mask(c)), (0, 3, 3));
    assert_eq!(links(b), [down, to(c), down, down, down, down]);
    assert_eq!(links(c), [down, to(b), down, down, down, down]);

    // The removal takes the facts of B away before its runtime stops.
    // SAFETY: as above.
    assert_eq!(unsafe { nv_rs_rmapi_gpu_remove(node, 0, 5, 0) }, 0);
    stop(b);
    assert_eq!(links(c), [down; 6]);
}

/// The PES masks of a GP100 are what its runtime read: they go with it, and the next one reads
/// them again.
#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn a_stopped_runtime_leaves_no_pes_masks_in_the_facts() {
    use nv_rs_core::gpu::pascal_sm_order::PesMasks;
    let _lock = lock_test_engine_pool();
    let _quarantine = crate::gsp_quarantine::test_quarantine_lock();
    crate::gsp_bringup::reset_native_quarantine_for_test();
    let test_node = test_rmapi_node();
    let node = test_node.node;
    let gpu_id = add_test_gpu(node, 4, 0x15f8, 0x1300_00a1);
    // SAFETY: the test owns the node, and no reference into it is held across a call.
    unsafe { (*node).gpus.facts_mut(gpu_id).unwrap() }.gr_pes = Some(PesMasks {
        gpcs: 6,
        ppc_nr: 2,
        masks: [[0x15, 0x0a, 0]; 6],
    });
    nv_rs_test_pci_gpu_id_set(gpu_id);
    // SAFETY: the lock and PCI stubs do not read the handle; no engine is active.
    let result = unsafe { deactivate_runtime(ptr::dangling_mut()) };
    nv_rs_test_pci_gpu_id_set(u32::MAX);
    assert_eq!(result, Ok(()));
    // SAFETY: as above.
    assert_eq!(unsafe { (*node).gpus.facts(gpu_id).unwrap().gr_pes }, None);
}

#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn rmapi_close_invalidates_fast_nonstall_snapshot_before_gsp_route_teardown() {
    use core::sync::atomic::{AtomicU32, Ordering};
    use nv_rs_core::gpu::chip_arch::{
        execute_ga10x_top, Ga10xTopBus, Ga10xTopConfig, GspSingleMsiPolicy, Leaf0Masks,
        GA10X_INTR_LEAF0, GA10X_IRQ_HANDLED, GA10X_IRQ_NONE, GA10X_IRQ_WAKE_THREAD,
    };
    use nv_rs_core::rmapi::{escape, event, status};

    struct MockTopBus {
        gpu_id: u32,
        leaf0: u32,
        queued_pending: u32,
    }

    impl Ga10xTopBus for MockTopBus {
        fn rd32(&mut self, addr: u32) -> u32 {
            if addr == GA10X_INTR_LEAF0 {
                self.leaf0
            } else {
                0
            }
        }
        fn wr32(&mut self, addr: u32, val: u32) {
            if addr == GA10X_INTR_LEAF0 {
                self.leaf0 &= !val;
            }
        }
        fn record_seen(&mut self, _slot: usize) {}
        fn fast_post_nonstall(&mut self, engine_slots: u32) -> u32 {
            unsafe { nv_rs_rmapi_fast_post_nonstall(self.gpu_id, engine_slots) }
        }
        fn queue_pending(&mut self, rm_slots: u32) {
            self.queued_pending |= rm_slots;
        }
        fn service_fault(&mut self) -> u32 {
            GA10X_IRQ_NONE
        }
        fn ack_gsp(&mut self) {}
        fn ack_disp(&mut self) -> (bool, bool) {
            (false, false)
        }
    }

    const GPU_ID: u32 = 0x0001_0000;
    const OWNER_CLOSING: u64 = 0x1001;
    const OWNER_EVENT_DEST: u64 = 0x2002;
    const OWNER_LIVE: u64 = 0x3003;
    const OWNER_LIVE_EVENT: u64 = 0x4004;
    const CLIENT_CLOSING: u32 = 0xc1d0_0001;
    const CLIENT_LIVE: u32 = 0xc1d0_0002;
    const DEV_CLOSING: u32 = 0x0080_0001;
    const SUB_CLOSING: u32 = 0x2080_0001;
    const EV_CLOSING: u32 = 0x0079_0001;
    const DEV_LIVE: u32 = 0x0080_0002;
    const SUB_LIVE: u32 = 0x2080_0002;
    const EV_LIVE: u32 = 0x0079_0002;
    // Slot 0 = GR0 (notifier 0x0c, vector 1), Slot 1 = CE0 (notifier 0x17, vector 2).
    const GR0_NOTIFIER: u32 = 0x0c;
    const CE0_NOTIFIER: u32 = 0x17;
    const GR0_SLOT_BIT: u32 = 1u32 << 0;
    const CE0_SLOT_BIT: u32 = 1u32 << 1;
    const VECS: [u32; 2] = [1, 2];
    const LEAVES: [u32; 1] = [0];

    static HOOK_BEFORE_MUTATION_COUNT: AtomicU32 = AtomicU32::new(0);
    static HOOK_AFTER_ACTION_CLEAR_COUNT: AtomicU32 = AtomicU32::new(0);

    fn fire_leaf0_irq(leaf0_bits: u32) -> (u32, u32) {
        let cfg = Ga10xTopConfig {
            vecs: &VECS,
            leaves: &LEAVES,
            top_mask: 1,
            leaf0: Leaf0Masks {
                nonstall_bits: (1u32 << 1) | (1u32 << 2),
                other_bits: 0,
            },
            msi_policy: GspSingleMsiPolicy::ZERO,
            fault_attached: false,
            fault_top_bit: 0,
            slot_gsp: crate::ga10x_events::SLOT_GSP,
            slot_disp: crate::ga10x_events::SLOT_DISP,
        };
        let mut bus = MockTopBus {
            gpu_id: GPU_ID,
            leaf0: leaf0_bits,
            queued_pending: 0,
        };
        let rc = execute_ga10x_top(&mut bus, &cfg);
        (rc, bus.queued_pending)
    }

    fn mid_teardown_irq_hook(client: u32, after_action_clear: bool) {
        assert_eq!(client, CLIENT_CLOSING);
        if after_action_clear {
            HOOK_AFTER_ACTION_CLEAR_COUNT.fetch_add(1, Ordering::Relaxed);
        } else {
            HOOK_BEFORE_MUTATION_COUNT.fetch_add(1, Ordering::Relaxed);
        }
        // Snapshot must already be invalidated before gsp_route::close mutates routing or actions,
        // and must stay invalidated throughout teardown.
        assert!(
            unsafe { !nv_rs_test_fast_nonstall_is_ready() },
            "fast snapshot was still ready during client teardown (after_action_clear={after_action_clear})"
        );
        unsafe { nv_rs_test_fast_nonstall_clear_posts() };
        let (rc, queued) = fire_leaf0_irq((1u32 << 1) | (1u32 << 2));
        assert_eq!(rc, GA10X_IRQ_WAKE_THREAD);
        assert_eq!(queued, GR0_SLOT_BIT | CE0_SLOT_BIT);
        assert_eq!(
            unsafe { nv_rs_test_fast_nonstall_posted_count(OWNER_EVENT_DEST) },
            0
        );
        assert_eq!(
            unsafe { nv_rs_test_fast_nonstall_posted_count(OWNER_LIVE_EVENT) },
            0
        );
        assert_eq!(unsafe { nv_rs_test_fast_nonstall_total_posts() }, 0);
    }

    let _lock = lock_test_engine_pool();
    struct CleanupGuard;
    impl Drop for CleanupGuard {
        fn drop(&mut self) {
            crate::gsp_route::test_set_close_hook(None);
            crate::gsp_route::test_clear_fast_nonstall_state();
            unsafe { nv_rs_test_fast_nonstall_reset() };
        }
    }
    let _cleanup = CleanupGuard;
    unsafe { nv_rs_test_fast_nonstall_reset() };
    crate::gsp_route::test_clear_fast_nonstall_state();
    HOOK_BEFORE_MUTATION_COUNT.store(0, Ordering::Relaxed);
    HOOK_AFTER_ACTION_CLEAR_COUNT.store(0, Ordering::Relaxed);

    let test_node = test_rmapi_node();
    let gpu = RmapiGpu {
        domain: 1,
        bus: 0,
        slot: 0,
        function: 0,
        reserved: 0,
        vendor: 0x10de,
        device: 0x2204,
        irq: 0,
        bar0: 0x1000_0000,
        bar0_size: 0x0100_0000,
        bar1: 0x2000_0000,
        bar1_size: 0x1000_0000,
        bar2: 0x3000_0000,
        bar2_size: 0x0200_0000,
        subsystem_vendor: 0x10de,
        subsystem: 0x2204,
        revision: 0xa1,
        boot0: 0x1720_00a1,
        pci_class: 0x0300_00,
        reserved_minors: 0,
    };
    assert_eq!(unsafe { nv_rs_rmapi_gpu_add(test_node.node, &gpu) }, 0);
    let node = unsafe { &mut *test_node.node };
    node.gpu_open(0).unwrap();

    let exec = |node: &mut Node, owner: u64, escape: u32, top: &mut [u8], params: &mut [u8]| {
        let mut writes = UserWrites::default();
        let call = Call {
            caller: Caller {
                owner,
                pid: 4242,
                admin: false,
                gpu_access: u32::MAX,
                pinned: false,
            },
            escape,
            control_node: true,
        };
        assert_eq!(
            node.execute_full(
                &mut nv_rs_core::rmapi::memory::NoOs,
                &mut nv_rs_core::rmapi::channel::NoEngine,
                &call,
                top,
                params,
                &mut [],
                &mut writes,
            ),
            0
        );
    };

    let setup_client_with_event = |node: &mut Node,
                                   owner: u64,
                                   event_owner: u64,
                                   client: u32,
                                   dev: u32,
                                   sub: u32,
                                   h_ev: u32,
                                   fd: u32,
                                   notifier: u32| {
        // Root client
        let mut top = [0u8; 48];
        top[0..4].copy_from_slice(&client.to_le_bytes());
        top[8..12].copy_from_slice(&client.to_le_bytes());
        top[12..16].copy_from_slice(&0x0041u32.to_le_bytes());
        exec(node, owner, escape::RM_ALLOC, &mut top, &mut []);
        assert_eq!(
            u32::from_le_bytes(top[40..44].try_into().unwrap()),
            status::OK.0
        );

        // Device (0x0080)
        let mut top = [0u8; 48];
        top[0..4].copy_from_slice(&client.to_le_bytes());
        top[4..8].copy_from_slice(&client.to_le_bytes());
        top[8..12].copy_from_slice(&dev.to_le_bytes());
        top[12..16].copy_from_slice(&0x0080u32.to_le_bytes());
        top[16..24].copy_from_slice(&0x7000_0100u64.to_le_bytes());
        let mut dev_params = [0u8; 56];
        dev_params[4..8].copy_from_slice(&client.to_le_bytes());
        dev_params[48] = 2;
        exec(node, owner, escape::RM_ALLOC, &mut top, &mut dev_params);
        assert_eq!(
            u32::from_le_bytes(top[40..44].try_into().unwrap()),
            status::OK.0
        );

        // Subdevice (0x2080)
        let mut top = [0u8; 48];
        top[0..4].copy_from_slice(&client.to_le_bytes());
        top[4..8].copy_from_slice(&dev.to_le_bytes());
        top[8..12].copy_from_slice(&sub.to_le_bytes());
        top[12..16].copy_from_slice(&0x2080u32.to_le_bytes());
        top[16..24].copy_from_slice(&0x7000_0200u64.to_le_bytes());
        let mut sub_params = [0u8; 4];
        exec(node, owner, escape::RM_ALLOC, &mut top, &mut sub_params);
        assert_eq!(
            u32::from_le_bytes(top[40..44].try_into().unwrap()),
            status::OK.0
        );

        // Register OS event destination on the separate still-open file (`event_owner`).
        let mut os_ev_top = [0u8; event::ESCAPE_BYTES];
        os_ev_top[0..4].copy_from_slice(&client.to_le_bytes());
        os_ev_top[8..12].copy_from_slice(&fd.to_le_bytes());
        exec(
            node,
            event_owner,
            event::ESC_ALLOC_OS_EVENT,
            &mut os_ev_top,
            &mut [],
        );
        assert_eq!(
            u32::from_le_bytes(os_ev_top[12..16].try_into().unwrap()),
            status::OK.0
        );

        // Non-stall NV01_EVENT_OS_EVENT on subdevice pointing to `fd` (`event_owner`).
        let mut ev_top = [0u8; 48];
        ev_top[0..4].copy_from_slice(&client.to_le_bytes());
        ev_top[4..8].copy_from_slice(&sub.to_le_bytes());
        ev_top[8..12].copy_from_slice(&h_ev.to_le_bytes());
        ev_top[12..16].copy_from_slice(&event::CLASS_OS_EVENT.to_le_bytes());
        ev_top[16..24].copy_from_slice(&0x7000_0300u64.to_le_bytes());
        let mut ev_params = [0u8; event::PARAMS];
        ev_params[0..4].copy_from_slice(&client.to_le_bytes());
        ev_params[4..8].copy_from_slice(&sub.to_le_bytes());
        ev_params[8..12].copy_from_slice(&event::CLASS_OS_EVENT.to_le_bytes());
        ev_params[12..16].copy_from_slice(&(event::FLAG_NONSTALL_INTR | notifier).to_le_bytes());
        ev_params[16..24].copy_from_slice(&u64::from(fd).to_le_bytes());
        exec(node, owner, escape::RM_ALLOC, &mut ev_top, &mut ev_params);
        assert_eq!(
            u32::from_le_bytes(ev_top[40..44].try_into().unwrap()),
            status::OK.0
        );
    };

    setup_client_with_event(
        node,
        OWNER_CLOSING,
        OWNER_EVENT_DEST,
        CLIENT_CLOSING,
        DEV_CLOSING,
        SUB_CLOSING,
        EV_CLOSING,
        77,
        GR0_NOTIFIER,
    );
    setup_client_with_event(
        node,
        OWNER_LIVE,
        OWNER_LIVE_EVENT,
        CLIENT_LIVE,
        DEV_LIVE,
        SUB_LIVE,
        EV_LIVE,
        88,
        CE0_NOTIFIER,
    );
    crate::gsp_route::test_seed_client_root_and_action(
        GPU_ID,
        CLIENT_CLOSING,
        OWNER_CLOSING,
        SUB_CLOSING,
        GR0_NOTIFIER,
        2,
    );

    // Publish initial live snapshot and verify direct fast-posting to the separate event file works.
    crate::gsp_route::sync_fast_nonstall_table(node);
    assert!(unsafe { nv_rs_test_fast_nonstall_is_ready() });
    let (rc, queued) = fire_leaf0_irq(1u32 << 1);
    assert_eq!(rc, GA10X_IRQ_HANDLED);
    assert_eq!(queued, 0);
    assert_eq!(
        unsafe { nv_rs_test_fast_nonstall_posted_count(OWNER_EVENT_DEST) },
        1
    );

    // Close OWNER_CLOSING while OWNER_EVENT_DEST stays open; interrupt arrives mid-teardown.
    crate::gsp_route::test_set_close_hook(Some(mid_teardown_irq_hook));
    let freed = unsafe { nv_rs_rmapi_close(test_node.node, OWNER_CLOSING) };
    crate::gsp_route::test_set_close_hook(None);

    assert_eq!(freed, 1);
    // A failed firmware free may be retried during close. The hook checks the
    // snapshot and interrupt behavior on every attempt, not just the first.
    let before = HOOK_BEFORE_MUTATION_COUNT.load(Ordering::Relaxed);
    let after = HOOK_AFTER_ACTION_CLEAR_COUNT.load(Ordering::Relaxed);
    assert!(before >= 1);
    assert_eq!(after, before);
    assert!(!crate::gsp_route::test_has_nonstall_action(
        CLIENT_CLOSING,
        SUB_CLOSING,
        GR0_NOTIFIER
    ));

    // After close completes, the rebuilt snapshot is ready again and excludes the closed client's
    // separate OS-event destination while preserving unaffected live clients.
    assert!(unsafe { nv_rs_test_fast_nonstall_is_ready() });
    unsafe { nv_rs_test_fast_nonstall_clear_posts() };
    let (rc, queued) = fire_leaf0_irq(1u32 << 1);
    assert_eq!(rc, GA10X_IRQ_HANDLED);
    assert_eq!(queued, 0);
    assert_eq!(
        unsafe { nv_rs_test_fast_nonstall_posted_count(OWNER_EVENT_DEST) },
        0
    );
    assert_eq!(unsafe { nv_rs_test_fast_nonstall_total_posts() }, 0);

    let (rc, queued) = fire_leaf0_irq(1u32 << 2);
    assert_eq!(rc, GA10X_IRQ_HANDLED);
    assert_eq!(queued, 0);
    assert_eq!(
        unsafe { nv_rs_test_fast_nonstall_posted_count(OWNER_LIVE_EVENT) },
        1
    );
}

#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn rmapi_shutdown_invalidates_fast_nonstall_snapshot_without_republishing() {
    let _lock = lock_test_engine_pool();
    unsafe { nv_rs_test_fast_nonstall_reset() };
    crate::gsp_route::test_clear_fast_nonstall_state();

    let raw = std::boxed::Box::into_raw(std::boxed::Box::<Node>::new_uninit()).cast::<Node>();
    let previous = unsafe { RMAPI_NODE_PTR };
    assert_eq!(unsafe { nv_rs_rmapi_init(raw) }, 0);
    crate::gsp_route::sync_fast_nonstall_table(unsafe { &*raw });
    assert!(unsafe { nv_rs_test_fast_nonstall_is_ready() });

    let _guard = crate::gsp_quarantine::test_quarantine_lock();
    crate::gsp_bringup::mark_native_quarantine_for_test(91);
    // SAFETY: raw was initialized above and the fixture owns it exclusively.
    let blocked = unsafe { nv_rs_rmapi_close(raw, CLOSE_SHUTDOWN_OWNER) };
    crate::gsp_bringup::reset_native_quarantine_for_test();
    assert_eq!(blocked, EBUSY);
    // SAFETY: the refused shutdown left the initialized node intact.
    let result = unsafe { nv_rs_rmapi_close(raw, CLOSE_SHUTDOWN_OWNER) };
    assert_eq!(result, 0);
    assert!(!unsafe { nv_rs_test_fast_nonstall_is_ready() });

    unsafe {
        RMAPI_NODE_PTR = previous;
        drop(std::boxed::Box::from_raw(
            raw.cast::<mem::MaybeUninit<Node>>(),
        ));
        nv_rs_test_fast_nonstall_reset();
    }
    crate::gsp_route::test_clear_fast_nonstall_state();
}

#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn rmapi_close_retains_client_with_unconfirmed_gsp_free_and_channel_userd() {
    use nv_rs_core::rmapi::{escape, status};

    let _lock = lock_test_engine_pool();
    // SAFETY: the fixture holds the test engine lock across the reset.
    unsafe { nv_rs_test_fast_nonstall_reset() };
    crate::gsp_route::test_clear_fast_nonstall_state();

    const OWNER: u64 = 0xdead_1781_0001;
    const CLIENT: u32 = 0xc100_1783;
    const DEV: u32 = 0x0080_1783;
    const CHAN: u32 = 0xc56f_1783;
    const USERD_MEM: u32 = 0x5100_1783;

    let test_node = test_rmapi_node();
    let gpu_id = add_test_gpu(test_node.node, 7, 0x2684, 0x1920_00a1);
    // SAFETY: test_node owns this initialized node exclusively under the test engine lock.
    let node = unsafe { &mut *test_node.node };
    node.gpu_open(0).unwrap();

    let mut writes = UserWrites::default();
    let call = Call {
        caller: Caller {
            owner: OWNER,
            pid: 4243,
            admin: false,
            gpu_access: u32::MAX,
            pinned: false,
        },
        escape: escape::RM_ALLOC,
        control_node: true,
    };
    let mut top = [0u8; 48];
    top[0..4].copy_from_slice(&CLIENT.to_le_bytes());
    top[8..12].copy_from_slice(&CLIENT.to_le_bytes());
    top[12..16].copy_from_slice(&0x0041u32.to_le_bytes());
    assert_eq!(
        node.execute_full(
            &mut nv_rs_core::rmapi::memory::NoOs,
            &mut nv_rs_core::rmapi::channel::NoEngine,
            &call,
            &mut top,
            &mut [],
            &mut [],
            &mut writes,
        ),
        0
    );
    assert_eq!(
        u32::from_le_bytes(top[40..44].try_into().unwrap()),
        status::OK.0
    );

    let mut top = [0u8; 48];
    top[0..4].copy_from_slice(&CLIENT.to_le_bytes());
    top[4..8].copy_from_slice(&CLIENT.to_le_bytes());
    top[8..12].copy_from_slice(&DEV.to_le_bytes());
    top[12..16].copy_from_slice(&0x0080u32.to_le_bytes());
    top[16..24].copy_from_slice(&0x7000_0100u64.to_le_bytes());
    let mut dev_params = [0u8; 56];
    dev_params[4..8].copy_from_slice(&CLIENT.to_le_bytes());
    dev_params[48] = 2;
    assert_eq!(
        node.execute_full(
            &mut nv_rs_core::rmapi::memory::NoOs,
            &mut nv_rs_core::rmapi::channel::NoEngine,
            &call,
            &mut top,
            &mut dev_params,
            &mut [],
            &mut writes,
        ),
        0
    );
    assert_eq!(
        u32::from_le_bytes(top[40..44].try_into().unwrap()),
        status::OK.0
    );

    let _guard = crate::gsp_quarantine::test_quarantine_lock();
    crate::gsp_bringup::mark_native_quarantine_for_test(gpu_id + 1);
    reconcile_gsp_clients(node, OWNER);
    assert!(node.client_owned_by(CLIENT, OWNER));
    crate::gsp_bringup::mark_native_quarantine_for_test(gpu_id);
    reconcile_gsp_clients(node, OWNER);
    crate::gsp_bringup::reset_native_quarantine_for_test();
    assert!(node.client_owned_by(CLIENT, RETAINED_GSP_CLOSE_OWNER));
    assert!(node.server.set_client_owner(CLIENT, OWNER));
    drop(_guard);

    crate::gsp_route::test_seed_client_root_and_action(gpu_id, CLIENT, OWNER, DEV, 0, 1);

    let freed = crate::ga10x_gsp::with_test_enodev_transport(false, |gsp| {
        crate::ga10x::with_test_control_gpu(gpu_id, gsp, || {
            let g = crate::ga10x::get(gpu_id).unwrap();
            crate::ga10x_objects::test_seed_channel_userd(g, CLIENT, CHAN, USERD_MEM);
            assert!(client_device_pinned(gpu_id, CLIENT, Some(OWNER)));
            assert!(!client_device_pinned(gpu_id, CLIENT + 1, Some(OWNER)));
            // SAFETY: this fixture serializes node access with the test engine lock.
            let freed = unsafe { nv_rs_rmapi_close(node, OWNER) };
            reconcile_gsp_clients(node, RETAINED_GSP_CLOSE_OWNER);
            assert!(node.client_owned_by(CLIENT, RETAINED_GSP_CLOSE_OWNER));
            // SAFETY: the same live test node and engine lock cover device release.
            assert_eq!(unsafe { nv_rs_rmapi_gpu_release(node, 0) }, 0);
            assert!(node.classes.find(CLIENT, DEV).is_some());
            freed
        })
    });
    assert_eq!(
        freed, 0,
        "client with live channel USERD must stay retained across failed GSP close"
    );
    assert!(node.client_owned_by(CLIENT, RETAINED_GSP_CLOSE_OWNER));

    // The fixture has now unpublished the last GPU slot.
    reconcile_gsp_clients(node, RETAINED_GSP_CLOSE_OWNER);
    assert!(!node.client_owned_by(CLIENT, RETAINED_GSP_CLOSE_OWNER));
    // SAFETY: the fixture holds the test engine lock across the reset.
    unsafe { nv_rs_test_fast_nonstall_reset() };
    crate::gsp_route::test_clear_fast_nonstall_state();
}

/// Gives the GPU the lowest minor number that no listed GPU has and that is not reserved, and returns it.
/// Returns `-ENOSPC` if there is none.
///
/// # Safety
/// `node` was initialized; the caller holds the node mutex; `gpu` is readable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rmapi_gpu_add(node: *mut Node, gpu: *const RmapiGpu) -> i32 {
    // SAFETY: the caller holds the node mutex over an initialized node and passes a readable `gpu`;
    // the check covers null and the node's alignment.
    unsafe {
        if !valid(node) || gpu.is_null() {
            return EINVAL;
        }
        let (node, gpu) = (&mut *node, &*gpu);
        if gpu.slot > 31 || gpu.function > 7 || gpu.irq > u32::from(u16::MAX) {
            return EINVAL;
        }
        let mut minor = 0u32;
        while (minor as usize) < nv_rs_core::rmapi::client::MAX_GPUS
            && ((gpu.reserved_minors & (1u32 << minor)) != 0
                || (0..node.gpus.len())
                    .filter_map(|index| node.gpus.card(index))
                    .any(|card| card.info.minor_number == minor))
        {
            minor += 1;
        }
        if (minor as usize) >= nv_rs_core::rmapi::client::MAX_GPUS {
            return ENOSPC;
        }
        let card = CardInfo {
            valid: 0,
            pci_info: PciInfo {
                domain: gpu.domain,
                bus: gpu.bus,
                slot: gpu.slot,
                function: gpu.function,
                vendor_id: gpu.vendor,
                device_id: gpu.device,
            },
            // gpuGenerate32BitId: the function number is not part of the id.
            gpu_id: (gpu.domain & 0xffff) << 16 | u32::from(gpu.bus) << 8 | u32::from(gpu.slot),
            interrupt_line: gpu.irq as u16,
            reg_address: gpu.bar0,
            reg_size: gpu.bar0_size,
            fb_address: gpu.bar1,
            fb_size: gpu.bar1_size,
            minor_number: minor,
            dev_name: [0; 10],
        };
        let gpu_id = card.gpu_id;
        match node.gpus.add(Gpu {
            card,
            extra: 0,
            excluded: false,
            // Attached while the GPU's device node is open (`GpuTable::open`).
            attached: None,
            facts: Some({
                let mut facts = GpuFacts::new(
                    gpu.boot0,
                    u32::from(gpu.device) << 16 | u32::from(gpu.vendor),
                    u32::from(gpu.subsystem) << 16 | u32::from(gpu.subsystem_vendor),
                    gpu.revision,
                );
                facts.primary_device = gpu.reserved & 1 != 0;
                facts.pci_class = gpu.pci_class;
                #[cfg(nv_rs_edu_guest)]
                {
                    // The second EDU pass has a heap too small for the spill request.
                    if vm_small_video_heap() {
                        facts.video = Some(nv_rs_core::rmapi::memory::VideoRegion {
                            base: 0x1000_0000,
                            last: 0x1000_ffff,
                        });
                    }
                }
                #[cfg(not(nv_rs_edu_guest))]
                {
                    facts.props.unlock_nvenc_sessions = crate::gsp_route::unlock_nvenc_sessions();
                }
                let passthru_capable = crate::software_manager::passthru_capable();
                facts.props.passthru = facts.props.derive_passthru(passthru_capable);
                facts.bars = Some(PciBars {
                    bar0: gpu.bar0,
                    bar0_size: gpu.bar0_size,
                    bar1: gpu.bar1,
                    bar1_size: gpu.bar1_size,
                    bar2: gpu.bar2,
                    bar2_size: gpu.bar2_size,
                });
                facts
            }),
            opens: 0,
        }) {
            Ok(_) => {
                node.gpus
                    .set_translating_iommu(gpu_id, (gpu.reserved & 2) != 0);
                // The retired pages of a GPU that was at this address before (stock divergence
                // SD-111). An empty list needs no storage, so this cannot fail.
                let _ = node.classes.memory.set_retired_pfns(gpu_id, &[]);
                #[cfg(not(nv_rs_edu_guest))]
                if let Some(gen_id) = crate::gpu_registry::find_live_generation(|pci| {
                    // SAFETY: `find_live_generation` passes only non-null live PCI leases.
                    nv_rs_pci_gpu_id(pci) == gpu_id
                }) {
                    // SAFETY: `find_live_generation` released the registry lock; leaf
                    // `nv_rs_live_ecc_lock` pins this live unopened generation against overflow churn.
                    record_live_ecc_active_generation(gpu_id, gen_id);
                }
                // #489: `driver_version=auto` follows `gsp_abi` (620 by default), but a
                // pre-GSP GPU only ever has R580 userspace (R590+ dropped it), whose cuInit
                // reads the build version (0x101) before any 0xd2 negotiation and fails
                // with 803 on 620.73.04.
                prefer_pre_gsp_auto_version(gpu.boot0);
                minor as i32
            }
            Err(error) => error,
        }
    }
}

/// Refreshes `facts.gp100_pdi` from the chip's `0x21000` PDI fuse pair when mapped.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn refresh_live_pdi_from_fuses(
    facts: &mut nv_rs_core::rmapi::gpu::GpuFacts,
    try_rd: &impl Fn(u64) -> Option<u32>,
) {
    facts.gp100_pdi = nv_rs_core::rmapi::gpu::pdi_fuse_offsets(facts).and_then(|(low, high)| {
        try_rd(u64::from(low))
            .zip(try_rd(u64::from(high)))
            .and_then(|(lo, hi)| nv_rs_core::rmapi::gpu::gp100_pdi_from_fuses(lo, hi))
    });
}

/// Refreshes pre-GSP framebuffer, L2 cache, and DRAM bus geometry from BAR0 after Devinit/POST.
/// A failed read keeps the geometry known before, as in the attach: a fuse word of 0 is valid, so a
/// failed read must not count as one.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn refresh_live_fb_geometry(facts: &mut GpuFacts, try_rd: &impl Fn(u64) -> Option<u32>) {
    let mut words = [0u32; nv_rs_core::rmapi::gpu::FbGeometry::REGISTERS.len()];
    for (dst, &reg) in words
        .iter_mut()
        .zip(nv_rs_core::rmapi::gpu::FbGeometry::REGISTERS.iter())
    {
        let Some(word) = try_rd(u64::from(reg)) else {
            return;
        };
        *dst = word;
    }
    if let Some(mask) = nv_rs_core::rmapi::gpu::FbGeometry::active_fbpa_subp_mask_from_fuses(
        facts.boot0,
        words[1],
        words[3],
        words[4],
    ) {
        facts.ecc_active_subp_mask = Some(mask);
    }
    if let Some((geo, rests_on)) =
        nv_rs_core::rmapi::gpu::FbGeometry::decode(facts.boot0, &words)
    {
        facts.publish_fb_geo(geo, rests_on);
        if geo.active_subp_mask != 0 {
            facts.ecc_active_subp_mask = Some(geo.active_subp_mask);
        }
    }
}

/// Boards with parts fused off, with the words of `fb_geometry_decodes_pascal_p40_and_1080ti_half_fbpa`
/// and `fb_geometry_decodes_gv100_v100_and_cmp100_210`: a failed read of any register leaves the
/// geometry as it was, and does not give the board the parts that its fuses take away.
#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn fb_geometry_is_not_taken_from_a_failed_read() {
    use nv_rs_core::rmapi::gpu::FbGeometry;
    #[rustfmt::skip]
    let boards = [
        // GTX 1080 Ti: one half FBPA, 352 bits.
        (0x1320_00a1, 0x1b06_10de, 352, 6,
            [6, 6, 0, 0, 1 << 5, 11, 4 << 28, 4 << 16 | 64, 4 << 16 | 64, 8, 0xbadf_0000]),
        // CMP 100-210: two FBPs and four FBPAs off, 3072 bits.
        (0x1400_00a1, 0x1db5_10de, 3072, 6,
            [8, 16, 3, 0xf, 0, 12, 4 << 28, 0xbadf_3000, 4 << 16 | 96, 7, 0xbadf_0000]),
    ];
    for (boot0, pci, bus_width, fbps, words) in boards {
        let mut facts = GpuFacts::new(boot0, pci, 0, 0xa1);
        let word = |off: u64| {
            let at = FbGeometry::REGISTERS.iter().position(|&reg| u64::from(reg) == off);
            words[at.unwrap()]
        };
        let known = |facts: &GpuFacts| (facts.fb_geo, facts.props.l2_cache.total_l2_bytes);
        let nothing = known(&facts);
        assert!(nothing.0.is_none());
        let refresh_without = |facts: &mut GpuFacts, failed: u32| {
            refresh_live_fb_geometry(facts, &|off| (off != u64::from(failed)).then(|| word(off)));
        };
        for failed in FbGeometry::REGISTERS {
            refresh_without(&mut facts, failed);
            assert_eq!(known(&facts), nothing, "{failed:#x}");
        }
        refresh_without(&mut facts, 0);
        let all = known(&facts);
        let geo = all.0.unwrap();
        assert_eq!((geo.bus_width, geo.fbp_count), (bus_width, fbps));
        for failed in FbGeometry::REGISTERS {
            refresh_without(&mut facts, failed);
            assert_eq!(known(&facts), all, "{failed:#x}");
        }
    }
}

/// #489: with `driver_version=auto` and a pre-GSP GPU (Maxwell, Pascal, Volta; PMC_BOOT_0
/// architecture 0x110..0x140 as in `GpuFacts::arch`), report 580.178.04 instead of the
/// `gsp_abi` default. R590+ userspace dropped these GPUs, and R580's `cuInit` reads the
/// build version (0x101) before any 0xd2 negotiation, so 620.73.04 fails it with 803.
#[inline(never)]
fn prefer_pre_gsp_auto_version(boot0: u32) {
    // a driver profile is the userspace ABI of every GPU (`auto_default_version_for_abi`): its version stays
    if nv_rs_core::rmapi::abi::current() == nv_rs_core::rmapi::abi::Abi::Gmc {
        return;
    }
    let architecture = (boot0 >> 3 & 0x20 | boot0 >> 24 & 0x1f) << 4;
    if matches!(architecture, 0x110 | 0x120 | 0x130 | 0x140) {
        let _ver_guard = VersionLockGuard::acquire();
        nv_rs_core::rmapi::client::prefer_pre_gsp_auto_driver_version();
    }
}

/// # Safety
/// As for `nv_rs_rmapi_gpu_add`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rmapi_gpu_remove(
    node: *mut Node,
    domain: u32,
    bus: u8,
    slot: u8,
) -> i32 {
    // SAFETY: The caller holds the node mutex and valid() checks the node before use.
    unsafe {
        if !valid(node) {
            return EINVAL;
        }
        let gpu_id = (domain & 0xffff) << 16 | u32::from(bus) << 8 | u32::from(slot);
        #[cfg(not(nv_rs_edu_guest))]
        let _fast_sync_guard = FastNonstallSyncGuard::enter_invalidated(node as *const Node);
        // a GA10x GPU's GSP-RM ends while the PCI lease (BAR0, DMA) still exists
        #[cfg(not(nv_rs_edu_guest))]
        {
            // Revoke user/kernel dynamic BAR1 mappings while GSP-RM is still live so
            // `DynamicBar1Hw::teardown_and_free` can re-sparsify and return all PT pages.
            (*node)
                .classes
                .memory
                .release_bar1_mappings_for_gpu(&mut KernelOs, gpu_id);
            let _ = crate::ga10x::end(gpu_id, true);
            // A waited teardown already dropped the channel without closing. Closing
            // again would leave scrub-on-free off for the rest of this load.
            if ga10x_scrub_armed(gpu_id) {
                ga10x_disarm_scrub(gpu_id);
            }
            (*node).classes.memory.forget_heap_zeroed(gpu_id);
            // A later GPU at this BDF must not inherit a hold. While DMA is
            // quarantined the CE may still write, so the hold stays.
            if !crate::ga10x::dma_quarantined(gpu_id) {
                ga10x_clear_video_hold(gpu_id);
            }
            crate::gsp_route::forget_gpu(gpu_id, Some(&mut (*node).gpu_nice));
        }
        // Devices bound to the GPU go first; keep all GSP clients pinned while DMA is quarantined.
        #[cfg(not(nv_rs_edu_guest))]
        {
            (&mut *node).detach_full_except(
                &mut KernelOs,
                &mut *ptr::addr_of_mut!(LIVE_ENGINES),
                gpu_id,
                |client, owner| client_device_pinned(gpu_id, client, owner),
            );
        }
        #[cfg(not(nv_rs_edu_guest))]
        reconcile_gsp_clients(&mut *node, RETAINED_GSP_CLOSE_OWNER);
        // Retire internal modeset VRAM objects bound to this GPU instance (already revoked
        // and drained by `nv_rs_modeset_unregister_gpu` above) so surviving GEM objects cannot
        // leak VRAM extents across removal + reprobe while deferred frees remain gated by
        // GPU instance generation (#1525).
        #[cfg(not(nv_rs_edu_guest))]
        (&mut *node)
            .classes
            .memory
            .remove_client_gpu(&mut KernelOs, MODESET_VRAM_CLIENT, gpu_id);
        // and the client-heap chunks lent to its kernel-side area (#2489)
        #[cfg(not(nv_rs_edu_guest))]
        spill_return_all(&mut *node, gpu_id);
        // and the HMM device-page roots of that GPU (HMM H4b): GA10x end moved its device pages back to system
        // memory and retired its range first (`nv_rs_uvm_hmm_gpu_evict`), so no page left reaches these objects. A
        // page it could not move, a PTE whose retirement or a copy that was not confirmed, can still be reached by
        // the GPU until its stop is confirmed: while its DMA is quarantined (`ga10x::end` did not confirm it), the
        // roots stay reserved, as the GSP clients and the video hold above, so no allocation of a GPU added later at
        // this address is placed in them.
        #[cfg(not(nv_rs_edu_guest))]
        if !crate::ga10x::dma_quarantined(gpu_id) {
            (&mut *node)
                .classes
                .memory
                .remove_client_gpu(&mut KernelOs, HMM_VRAM_CLIENT, gpu_id);
        }
        // then the GPU's RUSD buffer, unless GSP-RM was not confirmed stopped and may still write it
        #[cfg(not(nv_rs_edu_guest))]
        (&mut *node).rusd_release(
            &mut KernelOs,
            gpu_id,
            !crate::ga10x::dma_quarantined(gpu_id),
        );
        #[cfg(nv_rs_edu_guest)]
        (&mut *node).detach_with(&mut KernelOs, gpu_id);
        // and the control files' attachments of it, which a GPU added later at this address would inherit
        (&mut *node).forget_attachments(gpu_id);
        (&mut *node).classes.memory.set_bar1_mappable_end(gpu_id, 0);
        match (&mut *node).gpus.remove(gpu_id) {
            Ok(()) => {
                #[cfg(not(nv_rs_edu_guest))]
                {
                    clear_live_fan_slot(None, gpu_id);
                    reset_vbios_thermal_device_slot_locked(gpu_id);
                    reset_vbios_thermal_policy_slot_locked(gpu_id);
                    reset_vbios_thermal_channel_slot_locked(gpu_id);
                    release_inforom_slots(gpu_id);
                    release_live_ecc_slot(gpu_id);
                }
                0
            }
            Err(error) => error,
        }
    }
}

/// Reclaims a removed GPU's retained HBM instability/PFIFO-pause slot ONLY AFTER
/// `nv_rs_gpu_owner_runtime_stop` has completed cleanly AND teardown verified both
/// the HBM clock and PFIFO scheduler restoration (`clock_unknown == false` and
/// `sched_pause_mask == 0 && sched_guard_mask == 0`). If either remains unverified,
/// the slot is preserved for the next probe of the same GPU.
///
/// # Safety
/// Caller holds `nv_rs_rmapi_lock` and `node` is either null or the live RMAPI node.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rmapi_hbm_slot_reclaim(node: *mut Node, gpu_id: u32) {
    // SAFETY: the caller holds the node lock and valid() guards the node access.
    unsafe {
        if valid(node) && (&*node).gpus.facts(gpu_id).is_some() {
            return;
        }
        reset_hbm_instability_slot(gpu_id);
    }
}

/// Minor number of a listed GPU, or a negative errno.
///
/// # Safety
/// As for `nv_rs_rmapi_gpu_add`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rmapi_gpu_minor(
    node: *mut Node,
    domain: u32,
    bus: u8,
    slot: u8,
) -> i32 {
    unsafe {
        if !valid(node) {
            return EINVAL;
        }
        let gpu_id = (domain & 0xffff) << 16 | u32::from(bus) << 8 | u32::from(slot);
        (&*node)
            .gpus
            .minor_of(gpu_id)
            .map_or(-2, |minor| minor as i32)
    }
}

/// The name stock prints as `Model:` in `/proc/driver/nvidia/gpus/<bdf>/information`
/// (`rm_get_device_name`, see `nv_rs_core::hardware::device_name`), or the overlay name of a
/// Kepler board (`procfs_model_name`). Returns the start of the name, which is static and not NUL-terminated, and stores its length in `*out_len`.
///
/// # Safety
/// `out_len` points to a writable `usize`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_device_name(
    device: u16,
    subvendor: u16,
    subdevice: u16,
    out_len: *mut usize,
) -> *const u8 {
    let name = nv_rs_core::hardware::procfs_model_name(device, subvendor, subdevice);
    if !out_len.is_null() {
        unsafe { ptr::write_volatile(out_len, name.len()) };
    }
    name.as_ptr()
}

/// The two words stock prints as `Video BIOS:` in `/proc/driver/nvidia/gpus/<bdf>/information`.
/// `rm_get_vbios_version` (580.178.04 `0x06ed4db0`) [D] issues `BIOS_GET_INFO_V2` for
/// REVISION (0) and OEM_REVISION (1) and formats them only when the control returns `NV_OK`;
/// this asks `nvml_ctrl::bios_info_v2_entry`, the per-entry rule of the native `0x20800810`
/// handler, for the same two indices. Only for the native PROM-backed chips (Maxwell, Pascal,
/// GV100): GSP-RM GPUs route the control to GSP-RM and GV11B has no PROM, so those keep the
/// unknown string.
///
/// Returns 1 with both words stored, 0 when there is nothing to print, or a negative errno.
///
/// # Safety
/// `node` was initialized, the caller holds the node mutex, and `out_revision` / `out_oem`
/// point to writable `u32`s.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rmapi_gpu_vbios_version(
    node: *mut Node,
    gpu_id: u32,
    out_revision: *mut u32,
    out_oem: *mut u32,
) -> i32 {
    unsafe {
        if !valid(node) || out_revision.is_null() || out_oem.is_null() {
            return EINVAL;
        }
        let Some(facts) = (&*node).gpus.facts(gpu_id) else {
            return 0;
        };
        // Before activation has tried the PROM read (and on GV11B), the facts hold the
        // registration seed or nothing to print.
        if facts.is_gv11b() || !facts.bios_version_read {
            return 0;
        }
        let entry = |index| {
            nv_rs_core::rmapi::nvml_ctrl::bios_info_v2_entry(
                facts.bios_version,
                facts.bios_oem_version,
                index,
            )
        };
        let (Some(revision), None) = entry(0) else {
            return 0;
        };
        let (Some(oem), None) = entry(1) else {
            return 0;
        };
        ptr::write_volatile(out_revision, revision);
        ptr::write_volatile(out_oem, oem);
        1
    }
}

/// Registers a test GPU at `bus` (slot 0) and returns its id.
#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
pub(crate) fn add_test_gpu(node: *mut Node, bus: u8, device: u16, boot0: u32) -> u32 {
    add_test_gpu_with_function(node, bus, device, boot0, 0)
}

#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
fn add_test_gpu_with_function(
    node: *mut Node,
    bus: u8,
    device: u16,
    boot0: u32,
    function: u8,
) -> u32 {
    let gpu = RmapiGpu {
        domain: 0,
        bus,
        slot: 0,
        function,
        reserved: 0,
        vendor: 0x10de,
        device,
        irq: 0,
        bar0: 0,
        bar0_size: 0,
        bar1: 0,
        bar1_size: 0,
        bar2: 0,
        bar2_size: 0,
        subsystem_vendor: 0x10de,
        subsystem: 0,
        revision: 0xa2,
        boot0,
        pci_class: 0x30000,
        reserved_minors: 0,
    };
    assert!(unsafe { nv_rs_rmapi_gpu_add(node, &gpu) } >= 0);
    u32::from(bus) << 8
}

#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn nv_rs_rmapi_gpu_add_skips_reserved_minors_until_released() {
    let _lock = lock_test_engine_pool();
    let test_node = test_rmapi_node();
    let make_gpu = |bus: u8, reserved_minors: u32| RmapiGpu {
        domain: 0,
        bus,
        slot: 0,
        function: 0,
        reserved: 0,
        vendor: 0x10de,
        device: 0x1db4,
        irq: 0,
        bar0: 0,
        bar0_size: 0,
        bar1: 0,
        bar1_size: 0,
        bar2: 0,
        bar2_size: 0,
        subsystem_vendor: 0x10de,
        subsystem: 0,
        revision: 0xa1,
        boot0: 0x1400_00a1,
        pci_class: 0x30000,
        reserved_minors,
    };
    // SAFETY: `test_node.node` is initialized and owned by this test under the test engine lock.
    unsafe {
        assert_eq!(nv_rs_rmapi_gpu_add(test_node.node, &make_gpu(1, 0)), 0);
        assert_eq!(nv_rs_rmapi_gpu_remove(test_node.node, 0, 1, 0), 0);
        // While minor 0 stays reserved for drain/teardown, a new probe takes minor 1.
        assert_eq!(nv_rs_rmapi_gpu_add(test_node.node, &make_gpu(2, 1 << 0)), 1);
        // Once minor 0 is released, a subsequent probe may reuse it.
        assert_eq!(nv_rs_rmapi_gpu_add(test_node.node, &make_gpu(3, 0)), 0);
        // When every minor is reserved (with minor 31 unoccupied), adding fails with -ENOSPC.
        assert_eq!(
            nv_rs_rmapi_gpu_add(test_node.node, &make_gpu(4, u32::MAX)),
            ENOSPC
        );
        // Minor 31 remains selectable when minors 0..30 are reserved.
        assert_eq!(
            nv_rs_rmapi_gpu_add(test_node.node, &make_gpu(5, u32::MAX ^ (1u32 << 31))),
            31
        );
        assert_eq!(nv_rs_rmapi_gpu_remove(test_node.node, 0, 2, 0), 0);
        assert_eq!(nv_rs_rmapi_gpu_remove(test_node.node, 0, 3, 0), 0);
        assert_eq!(nv_rs_rmapi_gpu_remove(test_node.node, 0, 5, 0), 0);
        nv_rs_rmapi_gpu_release_power_slot(0x0100);
        nv_rs_rmapi_gpu_release_power_slot(0x0200);
        nv_rs_rmapi_gpu_release_power_slot(0x0300);
        nv_rs_rmapi_gpu_release_power_slot(0x0500);
    }
}

/// An escape or parameter block: its size and the words that are not 0.
#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
fn test_block(len: usize, words: &[(usize, u32)]) -> std::vec::Vec<u8> {
    let mut block = std::vec![0u8; len];
    for &(at, value) in words {
        nv_rs_core::le::idx::put_u32(&mut block, at, value);
    }
    block
}

/// Opens the GPU with device instance `gpu` and gives file `owner` the client `root` (0: the driver picks its handle)
/// with a device (handle `client ^ 0x80_0000`) and the subdevice `sub` on it. Returns the client.
///
/// # Safety
/// The test owns `node`, and no reference into it lives.
#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
unsafe fn test_client(node: *mut Node, gpu: u32, owner: u64, root: u32, sub: u32) -> u32 {
    use nv_rs_core::le::idx::{put_u32, u32 as rd};
    use nv_rs_core::rmapi::{channel::NoEngine, escape, memory::NoOs};
    // SAFETY: as the caller promises.
    let node = unsafe { &mut *node };
    node.gpu_open(gpu).unwrap();
    let caller = Caller { owner, pid: 0, admin: true, gpu_access: u32::MAX, pinned: false };
    let call = Call { caller, escape: escape::RM_ALLOC, control_node: true };
    let mut alloc = |words: &[(usize, u32)], params: &mut [u8]| {
        let mut top = test_block(48, words);
        put_u32(&mut top, 16, u32::from(!params.is_empty()));
        let mut writes = UserWrites::default();
        node.execute_full_kernel(&mut NoOs, &mut NoEngine, &call, &mut top, params, &mut [], &mut writes);
        assert_eq!(rd(&top, 40), 0, "{words:x?}");
        rd(&top, 8)
    };
    let client = alloc(&[(0, root), (12, 0x41)], &mut []);
    let device = client ^ 0x80_0000;
    let mut params = test_block(56, &[(0, gpu), (4, client), (48, 2)]);
    alloc(&[(0, client), (4, client), (8, device), (12, 0x80)], &mut params);
    alloc(&[(0, client), (4, device), (8, sub), (12, 0x2080)], &mut [0; 4]);
    client
}

/// [`nv_rs_rmapi_execute`] for a call through the control node, without a nested buffer.
///
/// # Safety
/// As [`test_client`].
#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
unsafe fn test_execute(node: *mut Node, owner: u64, escape: u32, top: &mut [u8], params: &mut [u8]) -> i32 {
    // SAFETY: plain old data, for which all-zero is a valid value.
    let mut writes: [RmapiWrite; 3] = unsafe { mem::zeroed() };
    let (mut count, mut major) = (0, 0);
    let (top_len, params_len, none) = (top.len(), params.len(), ptr::null_mut());
    // SAFETY: every pointer is null with length 0 or a live buffer of the stated length; the test owns the node.
    unsafe {
        nv_rs_rmapi_execute(
            node, owner, owner, false, true, u32::MAX, escape, top.as_mut_ptr(), top_len, params.as_mut_ptr(),
            params_len, none, 0, writes.as_mut_ptr(), &mut count, ptr::null_mut(), &mut major,
        )
    }
}

/// SD-182: while a GPU whose GSP-RM is not confirmed stopped may still reach the memory of a client, a program gets
/// `NV_ERR_INVALID_STATE` for a free or DMA unmap in it, and nothing goes. A client that did not use the GPU is not
/// concerned.
#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn a_client_frees_nothing_while_a_gpu_may_still_reach_its_memory() {
    use crate::gsp_bringup::{
        mark_native_quarantine_for_test, reset_native_quarantine_for_test,
    };
    use crate::gsp_quarantine::test_quarantine_lock;
    use nv_rs_core::le::idx::{put_u32, u32 as rd};
    use nv_rs_core::rmapi::{escape, status};

    const SUB: u32 = 0x2080_0073;
    const PROGRAM: u64 = 0xdead_0073;

    let _engines = lock_test_engine_pool();
    let _quarantine = test_quarantine_lock();
    reset_native_quarantine_for_test();
    let test = test_rmapi_node();
    let gpus = [0x5b, 0x5c].map(|bus| add_test_gpu(test.node, bus, 0x1db5, 0x1400_00a1));
    let block = test_block;
    // SAFETY: the test owns the node, and no other reference into it lives here.
    let client_on = |gpu: u32| unsafe { test_client(test.node, gpu, PROGRAM, 0, SUB) };
    let status_of = |owner: u64, escape: u32, mut top: std::vec::Vec<u8>, status_at: usize| {
        put_u32(&mut top, status_at, 0xeeee_eeee);
        // SAFETY: as in `client_on`.
        unsafe { test_execute(test.node, owner, escape, &mut top, &mut []) };
        rd(&top, status_at)
    };
    let free = |owner, client, object| status_of(owner, escape::RM_FREE, block(16, &[(0, client), (8, object)]), 12);
    // SAFETY: as in `client_on`; the reference ends with the call.
    let exists = |client, handle| unsafe { (*test.node).server.object(client, handle).is_some() };

    let refused = status::INVALID_STATE.0;
    let (client, other) = (client_on(0), client_on(1));
    mark_native_quarantine_for_test(gpus[0]);
    for object in [SUB, client] {
        assert_eq!(free(PROGRAM, client, object), refused, "{object:x}");
    }
    for (function, handle_at) in [(3, 0x2c), (20, 0x28)] {
        let vid_heap = block(0xb8, &[(0, client), (8, function), (0x30, 1), (handle_at, SUB)]);
        assert_eq!(status_of(PROGRAM, escape::RM_VID_HEAP_CONTROL, vid_heap, 0x14), refused, "{function}");
    }
    assert_eq!(status_of(PROGRAM, 0x58, block(0x30, &[(0, client)]), 0x28), refused);
    assert!(exists(client, SUB));
    assert_ne!(free(PROGRAM + 1, client, SUB), refused, "not the caller's client");

    assert_eq!(free(PROGRAM, other, SUB), 0, "a client of the other GPU only");
    assert!(!exists(other, SUB));

    reset_native_quarantine_for_test();
    assert_eq!(free(PROGRAM, client, client), 0);
    assert!(!exists(client, SUB));
    assert_eq!(free(PROGRAM, other, other), 0);
}

/// [`with_unlocked_scrub_wait`], most of it through whole RM_ALLOC and RM_FREE calls of two programs on a GPU with one
/// free frame of video memory and a real scrub ring.
#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
mod scrub_wait_tests {
    use super::test_locks::{AFTER_LOCK, AFTER_UNLOCK, DEPTH, INTERRUPTED, LOCKS, UNLOCKS};
    use super::*;
    use crate::ga10x_gsp::now_ns;
    use crate::ga10x_scrub::tests::{channel_made_anew, scrubs_ended, with_test_ring};
    use nv_rs_core::le::idx::u32 as word;
    use nv_rs_core::rmapi::gpu::ScrubWait;
    use nv_rs_core::rmapi::memory::{CLASS_VIDEO, PARAMS, VideoRegion};
    use nv_rs_core::rmapi::{escape::RM_ALLOC, escape::RM_FREE, status, vaspace};
    use std::boxed::Box;
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::rc::Rc;
    use std::vec::Vec;

    unsafe extern "C" {
        fn fixture_gtt_evict(on: bool);
        fn nv_rs_test_set_current_task(active: bool, tgid: u32, start: u64, uid: u32, nice: i32, desktop: bool);
    }

    const GPU: u32 = 0x5d00;
    const FRAME: u64 = 0x1_0000;
    const SUB: u32 = 0x2080_0271;
    const LIMIT_NS: u64 = crate::ga10x_scrub::SCRUB_TIMEOUT_US * 1000;

    std::thread_local! {
        static STEPS: RefCell<VecDeque<Box<dyn FnOnce()>>> = const { RefCell::new(VecDeque::new()) };
        static FREE_SINCE: Cell<u64> = const { Cell::new(0) };
        static FREE_NS: Cell<u64> = const { Cell::new(0) };
    }

    /// Each time the waiting call gives the lock up, one of `steps` happens before it gets the lock back.
    fn while_it_waits(steps: Vec<Box<dyn FnOnce()>>) {
        STEPS.set(steps.into());
        AFTER_UNLOCK.set(Some(next_step));
    }

    fn next_step() {
        assert_eq!(DEPTH.get(), 0, "the lock is free");
        let step = STEPS.with_borrow_mut(VecDeque::pop_front);
        step.expect("a step")();
        if STEPS.with_borrow(|left| !left.is_empty()) {
            AFTER_UNLOCK.set(Some(next_step));
        }
    }

    /// How long the lock was free while `call` waited.
    fn time_free(call: impl FnOnce()) -> u64 {
        fn given_up() {
            FREE_SINCE.set(now_ns());
            AFTER_LOCK.set(Some(taken));
        }
        fn taken() {
            FREE_NS.set(FREE_NS.get() + now_ns() - FREE_SINCE.get());
            AFTER_UNLOCK.set(Some(given_up));
        }
        FREE_NS.set(0);
        AFTER_UNLOCK.set(Some(given_up));
        call();
        AFTER_LOCK.set(None);
        AFTER_UNLOCK.set(None);
        FREE_NS.get()
    }

    fn end_scrubs(last: u32) {
        scrubs_ended(crate::ga10x::get(GPU).expect("test gpu"), last);
    }

    #[derive(Clone, Copy)]
    struct Program {
        node: *mut Node,
        owner: u64,
        client: u32,
    }

    #[derive(Debug, PartialEq)]
    struct Reply {
        status: u32,
        handle: u32,
        top: Vec<u8>,
        params: Vec<u8>,
    }

    impl Program {
        /// An ioctl: it takes the lock once and gives it back once.
        fn call(self, escape: u32, top: &mut [u8], params: &mut [u8]) {
            with_lock(|| {
                // SAFETY: the test owns the node, and no reference into it lives.
                assert_eq!(unsafe { test_execute(self.node, self.owner, escape, top, params) }, 0);
            });
        }

        /// The parameters for one contiguous frame. Such a request does not move on to system memory.
        fn request(self) -> Vec<u8> {
            let size = FRAME as u32;
            test_block(PARAMS, &[(0, self.client), (24, 2 << 27), (64, size), (72, size)])
        }

        fn alloc(self, handle: u32) -> Reply {
            self.alloc_class(CLASS_VIDEO, handle, self.request())
        }

        fn alloc_class(self, class: u32, handle: u32, mut params: Vec<u8>) -> Reply {
            let mut top =
                test_block(48, &[(0, self.client), (4, self.client ^ 0x80_0000), (8, handle), (12, class), (16, 1)]);
            self.call(RM_ALLOC, &mut top, &mut params);
            Reply { status: word(&top, 40), handle: word(&top, 8), top, params }
        }

        /// Another object, an address space, whose handle the driver picks. Returns the handle.
        fn address_space(self) -> u32 {
            let space = self.alloc_class(vaspace::CLASS_VASPACE, 0, std::vec![0; vaspace::PARAMS_BYTES]);
            assert_eq!(space.status, 0);
            space.handle
        }

        fn free(self, handle: u32) {
            let mut top = test_block(16, &[(0, self.client), (8, handle)]);
            self.call(RM_FREE, &mut top, &mut []);
            assert_eq!(word(&top, 12), 0);
        }

        fn has(self, handle: u32) -> bool {
            // SAFETY: as in `call`.
            let node = unsafe { &*self.node };
            let object = node.server.object(self.client, handle).is_some();
            assert_eq!(object, node.classes.memory.find(self.client, handle).is_some());
            assert_eq!(object, node.classes.find(self.client, handle).is_some());
            object
        }
    }

    fn with_lock(call: impl FnOnce()) {
        assert_eq!(DEPTH.get(), 0);
        // SAFETY: the lock stubs of `test_locks`.
        unsafe { nv_rs_rmapi_node_lock() };
        call();
        assert_eq!(DEPTH.get(), 1, "the call returns with the lock");
        // SAFETY: as above.
        unsafe { nv_rs_rmapi_node_unlock() };
    }

    /// What a failed test left behind.
    fn reset_lock() {
        DEPTH.set(0);
        INTERRUPTED.set(false);
        AFTER_LOCK.set(None);
        AFTER_UNLOCK.set(None);
        STEPS.take();
    }

    /// `test` with two programs and no scrub under way.
    fn with_one_frame(test: impl FnOnce(Program, Program)) {
        reset_lock();
        let _engines = lock_test_engine_pool();
        with_test_ring(GPU, |g| {
            scrubs_ended(g, 0);
            // SAFETY: a fixture switch.
            unsafe { nv_rs_test_set_current_task(true, 4243, 1, 1000, 0, false) };
            let rm = test_rmapi_node();
            assert_eq!(add_test_gpu(rm.node, (GPU >> 8) as u8, 0x2684, 0x1920_00a1), GPU);
            // SAFETY: the test owns the node, and each reference into it ends with its statement.
            unsafe {
                let last = FRAME - 1;
                (*rm.node).gpus.facts_mut(GPU).unwrap().video = Some(VideoRegion { base: 0, last });
                assert!((*rm.node).classes.memory.arm_scrub(GPU));
                assert!(ga10x_zero_client_heap(GPU, 0, last, &mut |_, _, _| true));
                let program = |owner| Program {
                    node: rm.node,
                    owner,
                    client: test_client(rm.node, 0, owner, 0, SUB),
                };
                test(program(0xdead_0001), program(0xdead_0002));
                assert_eq!((*rm.node).classes.scrub_wait, ScrubWait::Inside);
            }
            assert!(STEPS.with_borrow(VecDeque::is_empty), "a step did not happen");
        });
    }

    /// A deferred RM_ALLOC answers as one that found its memory clean: the same status, parameters and handle, also
    /// where the driver picks the handle. While it waits, nothing of it exists. A handle that the caller chose uses up
    /// no number, even the one that the driver picked last.
    #[test]
    fn a_deferred_allocation_ends_as_one_that_does_not_wait() {
        with_one_frame(|program, _| {
            let first = program.alloc(0);
            assert_eq!((first.status, word(&first.params, 80)), (0, 0));
            program.free(first.handle);
            end_scrubs(1);

            for (chosen, scrub) in [(0, 1), (first.handle + 2, 3)] {
                let clean = program.alloc(chosen);
                assert_eq!(clean.status, 0);
                program.free(clean.handle);

                let expected = if chosen == 0 { clean.handle + 1 } else { chosen };
                while_it_waits(std::vec![Box::new(move || {
                    assert!(!program.has(expected));
                    // SAFETY: the test owns the node.
                    assert_eq!(unsafe { (*program.node).classes.memory.scrub_pending(GPU) }, 1);
                    end_scrubs(scrub + 1);
                })]);
                let mut deferred = program.alloc(chosen);
                assert_eq!(deferred.handle, expected);
                assert!(program.has(expected));
                nv_rs_core::le::idx::put_u32(&mut deferred.top, 8, clean.handle);
                deferred.handle = clean.handle;
                assert_eq!(deferred, clean);
                program.free(expected);
                end_scrubs(scrub + 2);
            }
            assert_eq!(program.alloc(0).handle, first.handle + 3);
        });
    }

    /// While a request waits, another thread of the program lets the driver pick a handle. No number is given out
    /// twice, whether the request then fails or runs again.
    #[test]
    fn a_handle_picked_by_another_thread_during_the_wait() {
        with_one_frame(|program, _| {
            const MINE: u32 = 0x5000_0001;
            assert_eq!(program.alloc(MINE).status, 0);
            program.free(MINE);
            let space = Rc::new(Cell::new(0));
            let picked = space.clone();
            while_it_waits(std::vec![Box::new(move || picked.set(program.address_space()))]);
            let failed = program.alloc(0);
            assert_eq!(failed.status, status::INSUFFICIENT_RESOURCES.0);
            assert_eq!(space.get(), failed.handle + 1);

            while_it_waits(std::vec![Box::new(move || {
                let space = program.address_space();
                assert_eq!(space, failed.handle + 3);
                program.free(space);
                end_scrubs(1);
            })]);
            let reply = program.alloc(0);
            assert_eq!((reply.status, reply.handle), (0, failed.handle + 4));
        });
    }

    /// The program frees its client while its request waits. Another program, or another thread of this one, makes a
    /// new client with the same handle. The new client does not give out a number again.
    #[test]
    fn a_client_made_anew_during_the_wait() {
        for same_program in [false, true] {
            with_one_frame(|program, other| {
                const MINE: u32 = 0x5000_0001;
                assert_eq!(program.alloc(MINE).status, 0);
                program.free(MINE);
                let taker = if same_program { program } else { Program { client: program.client, ..other } };
                let picked = Rc::new(Cell::new(0));
                let first = picked.clone();
                while_it_waits(std::vec![Box::new(move || {
                    program.free(program.client);
                    // SAFETY: the test owns the node.
                    unsafe { test_client(taker.node, 0, taker.owner, taker.client, SUB) };
                    first.set(taker.address_space());
                    taker.free(first.get());
                    end_scrubs(1);
                })]);
                let reply = program.alloc(0);
                let next = if same_program {
                    assert_eq!(reply.status, 0, "in the new client");
                    reply.handle
                } else {
                    assert_eq!(reply.status, status::INVALID_CLIENT.0);
                    taker.address_space()
                };
                assert_eq!(next, picked.get() + 1);
            });
        }
    }

    /// Another program takes the frame before the waiting one runs again. If it keeps it, the waiting request finds no
    /// memory; if it gives it back, the request waits for the new scrub.
    #[test]
    fn memory_taken_between_the_runs() {
        with_one_frame(|program, other| {
            const MINE: u32 = 0x5000_0001;
            const OTHERS: u32 = 0x5000_0002;
            assert_eq!(program.alloc(MINE).status, 0);
            program.free(MINE);
            while_it_waits(std::vec![Box::new(move || {
                end_scrubs(1);
                assert_eq!(other.alloc(OTHERS).status, 0);
            })]);
            let refused = program.alloc(MINE);
            assert_eq!((refused.status, refused.handle), (status::NO_MEMORY.0, MINE));
            assert_eq!(refused.params, program.request());
            assert!(!program.has(MINE) && other.has(OTHERS));

            other.free(OTHERS);
            while_it_waits(std::vec![
                Box::new(move || {
                    end_scrubs(2);
                    assert_eq!(other.alloc(OTHERS).status, 0);
                    other.free(OTHERS);
                }),
                Box::new(move || assert!(!program.has(MINE), "it waits again")),
                Box::new(|| end_scrubs(3)),
            ]);
            assert_eq!(program.alloc(MINE).status, 0);
            assert!(program.has(MINE) && !other.has(OTHERS));
        });
    }

    /// The scrub channel stops during the wait, and the call of another program zeroes the frame and makes a new
    /// channel, whose numbers begin at 1 again. The waiting request does not wait for its old number, also when the new
    /// channel has a scrub with that number that hangs.
    #[test]
    fn a_scrub_channel_made_anew_during_the_wait() {
        for submitted in [1, 3] {
            with_one_frame(|program, _| {
                const MINE: u32 = 0x5000_0001;
                for scrub in 1..=3 {
                    assert_eq!(program.alloc(MINE).status, 0);
                    program.free(MINE);
                    end_scrubs(scrub.min(2));
                }
                while_it_waits(std::vec![Box::new(move || {
                    // SAFETY: the test owns the node.
                    let memory = unsafe { &mut (*program.node).classes.memory };
                    assert_eq!(memory.scrub_pending(GPU), 1);
                    assert!(memory.sync_zero_pending(GPU, u64::MAX, &mut |_, _| true));
                    channel_made_anew(crate::ga10x::get(GPU).expect("test gpu"), submitted);
                })]);
                let start = now_ns();
                assert_eq!(program.alloc(MINE).status, 0, "{submitted}");
                assert!(now_ns() - start < LIMIT_NS / 2, "waited for a scrub that never comes");
            });
        }
    }

    /// With `gtt_evict` the wait stays under the lock: every run of the request may move another program's memory away.
    #[test]
    fn with_gtt_evict_the_wait_keeps_the_lock() {
        struct EvictOff;
        impl Drop for EvictOff {
            fn drop(&mut self) {
                // SAFETY: a fixture switch.
                unsafe { fixture_gtt_evict(false) };
            }
        }
        with_one_frame(|program, _| {
            const MINE: u32 = 0x5000_0001;
            let _off = EvictOff;
            // SAFETY: a fixture switch.
            unsafe { fixture_gtt_evict(true) };
            assert_eq!(program.alloc(MINE).status, 0);
            program.free(MINE);
            let (locks, start) = (LOCKS.get(), now_ns());
            assert_eq!(program.alloc(MINE).status, status::INSUFFICIENT_RESOURCES.0);
            assert_eq!(LOCKS.get() - locks, 1, "the one of the ioctl");
            assert!(now_ns() - start >= LIMIT_NS, "it did wait");
        });
    }

    /// A scrub that does not end fails the request after 2 s, as a wait under the lock does. The lock was free for most
    /// of that time. The channel and the frame stay as they were for the next request, which gets the next handle.
    #[test]
    fn a_scrub_that_hangs_fails_the_request_after_2_s() {
        with_one_frame(|program, _| {
            const MINE: u32 = 0x5000_0001;
            assert_eq!(program.alloc(MINE).status, 0);
            program.free(MINE);
            let (start, mut reply) = (now_ns(), None);
            let free = time_free(|| reply = Some(program.alloc(0)));
            let (waited, failed) = (now_ns() - start, reply.expect("a reply"));
            assert_eq!(failed.status, status::INSUFFICIENT_RESOURCES.0);
            assert_eq!(failed.params, program.request());
            assert!(!program.has(failed.handle));
            assert!((LIMIT_NS..LIMIT_NS * 3 / 2).contains(&waited), "{waited} ns");
            assert!(free > waited * 3 / 4, "the lock was free for {free} of {waited} ns");
            end_scrubs(1);
            let next = program.alloc(0);
            assert_eq!((next.status, next.handle), (0, failed.handle + 1));
        });
    }

    /// A signal arrives while the request waits. It gets its memory: the call never failed with `EINTR` here.
    #[test]
    fn a_signal_does_not_end_the_wait() {
        with_one_frame(|program, _| {
            const MINE: u32 = 0x5000_0001;
            assert_eq!(program.alloc(MINE).status, 0);
            program.free(MINE);
            let calls = LOCKS.get() - UNLOCKS.get();
            while_it_waits(std::vec![
                Box::new(|| INTERRUPTED.set(true)),
                Box::new(|| {}),
                Box::new(|| end_scrubs(1)),
            ]);
            let reply = program.alloc(MINE);
            INTERRUPTED.set(false);
            assert_eq!(reply.status, 0);
            assert!(program.has(MINE));
            assert_eq!(LOCKS.get() - UNLOCKS.get(), calls);
        });
    }

    /// `with_unlocked_scrub_wait` for a request that would wait in each of its first `owes` runs, `polls` polls each.
    /// Returns how often it ran and whether the last run was to wait inside.
    fn wait_for(top: &mut [u8], owes: u32, polls: u32, poll_ns: u64) -> (u32, bool) {
        reset_lock();
        let rm = test_rmapi_node();
        let node = rm.node;
        let original = top.to_vec();
        let (at, len) = (top.as_mut_ptr(), top.len());
        let (runs, asked, inside) = (Cell::new(0), Cell::new(0), Cell::new(false));
        let run = || {
            assert_eq!(DEPTH.get(), 1, "runs under the lock");
            // SAFETY: the test owns the node and the buffer.
            let (top, wait) = unsafe { (block(at, len), &mut (*node).classes.scrub_wait) };
            assert_eq!(*top, original[..], "with its original arguments");
            top[len - 1] = 0x1a;
            runs.set(runs.get() + 1);
            asked.set(0);
            inside.set(*wait == ScrubWait::Inside);
            if !inside.get() && runs.get() <= owes {
                *wait = ScrubWait::Owed { gpu: 1, seq: 5 };
            }
            7
        };
        let over = || {
            assert_eq!(DEPTH.get(), 1, "asks under the lock");
            // SAFETY: a fixture clock.
            unsafe { fixture_clock_advance(poll_ns) };
            asked.set(asked.get() + 1);
            asked.get() == polls
        };
        let waiter = |gpu, seq| {
            assert_eq!((DEPTH.get(), gpu, seq), (1, 1, 5));
            over
        };
        with_lock(|| {
            // SAFETY: the lock is held once, and no reference into the node lives.
            assert_eq!(unsafe { with_unlocked_scrub_wait(node, (at, len), run, waiter) }, 7);
        });
        assert_eq!(top[len - 1], 0x1a, "the reply of the last run");
        // SAFETY: the test owns the node.
        assert_eq!(unsafe { (*node).classes.scrub_wait }, ScrubWait::Inside);
        (runs.get(), inside.get())
    }

    fn video_request() -> Vec<u8> {
        test_block(48, &[(0, 0xc1d0_0001), (8, 0x5000_0001), (12, CLASS_VIDEO)])
    }

    /// Others take the memory again and again. A run that starts 2 s after the first wait began waits under the lock,
    /// where nobody can. A wait that began before that still has its own 2 s.
    #[test]
    fn after_2_s_the_wait_moves_under_the_lock() {
        let start = now_ns();
        let (runs, inside) = wait_for(&mut video_request(), u32::MAX, 100, 1_000_000);
        let waited = now_ns() - start;
        assert!(inside);
        assert!((15..=22).contains(&runs), "{runs} runs");
        assert!((LIMIT_NS..LIMIT_NS * 3 / 2).contains(&waited), "{waited} ns");

        let start = now_ns();
        assert_eq!(wait_for(&mut video_request(), u32::MAX, 90, 20_000_000), (3, true));
        assert!(now_ns() - start > LIMIT_NS * 3 / 2);
    }

    /// A request that need not wait runs once. A short wait keeps the lock, as before.
    #[test]
    fn a_short_wait_keeps_the_lock() {
        for (owes, polls) in [(0, 0), (1, 1), (1, 40), (3, 40)] {
            let locks = LOCKS.get();
            assert_eq!(wait_for(&mut video_request(), owes, polls, 100), (owes + 1, false));
            assert_eq!(LOCKS.get() - locks, 1, "the one of the ioctl");
        }
    }

    /// The constructors of the other classes may not run twice, so their grants wait inside.
    #[test]
    fn only_video_memory_is_deferred() {
        let mut other_class = video_request();
        nv_rs_core::le::idx::put_u32(&mut other_class, 12, 0xc96f);
        for mut top in [other_class, std::vec![0x40; 12], std::vec![0x40; 56]] {
            assert_eq!(wait_for(&mut top, u32::MAX, 1, 0), (1, true));
        }
    }
}

/// `NV2080_CTRL_CMD_BUS_GET_PEX_LANE_COUNTERS` (`0x20801816`) and
/// `NV2080_CTRL_CMD_BUS_GET_PEX_COUNTERS` (`0x20801813`) through the real control path
/// (`nv_rs_rmapi_execute`): a subdevice of a native pre-GSP GPU with a live engine
/// answers from BAR0, while a GSP GPU, a Kepler GPU, a GPU without an engine, and every
/// request the server refuses first keep the answer they had before the engine could
/// answer at all.
#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn pex_controls_are_answered_behind_the_server() {
    use core::ffi::c_void;
    use nv_rs_core::rmapi::escape;

    const OWNER: u64 = 0xdead_0001;
    const CLIENT: u32 = 0xc100_0001;
    const DEV: u32 = 0x0080_0001;
    const SUB: u32 = 0x2080_0001;
    const CLIENT_GSP: u32 = 0xc100_0002;
    const DEV_GSP: u32 = 0x0080_0002;
    const SUB_GSP: u32 = 0x2080_0002;
    const CLIENT_KEPLER: u32 = 0xc100_0003;
    const DEV_KEPLER: u32 = 0x0080_0003;
    const SUB_KEPLER: u32 = 0x2080_0003;
    const CMD: u32 = 0x2080_1816;
    const UNTOUCHED: u32 = 0xeeee_eeee;

    /// Resets the engine slot, the MMIO table and the PCI handle, also when an assertion
    /// fails. Declared after the pool lock, so it runs while the lock is still held.
    struct Fixture(*mut c_void);
    impl Drop for Fixture {
        fn drop(&mut self) {
            // SAFETY: the test holds `lock_test_engine_pool`; this drops the engine's test
            // state, then the fixture MMIO table, then the only reference to the handle.
            unsafe {
                (*test_engine_pool()).clear_test_engine();
                fixture_mmio_disable();
                let _ = fixture_pci_close(self.0);
            }
        }
    }

    let _lock = lock_test_engine_pool();
    // SAFETY: the test thread becomes the current task for the current-task stubs.
    unsafe { nv_rs_test_set_current_task(true, 4243, 1, 1000, 0, false) };
    // A fixture PCI handle whose BAR0 words the DMA-mock MMIO table answers.
    // SAFETY: fixture allocation; `Fixture` closes the handle.
    let pci = unsafe { fixture_pci_create() };
    assert!(!pci.is_null());
    let _fixture = Fixture(pci);
    // SAFETY: the MMIO table is test-only and no hardware is reached; `Fixture` resets it.
    unsafe { fixture_mmio_enable() };
    let test_node = test_rmapi_node();
    // GV100 (native pre-GSP), TU104 (GSP-RM) and GK104 (pre-GSP, not established).
    let gpu = add_test_gpu(test_node.node, 7, 0x1db4, 0x1400_00a1);
    let gsp_gpu = add_test_gpu(test_node.node, 8, 0x1eb1, 0x1640_00a1);
    let kepler_gpu = add_test_gpu(test_node.node, 9, 0x1184, 0x0e40_00a2);
    let node = unsafe { &mut *test_node.node };
    node.gpu_open(0).unwrap();
    node.gpu_open(1).unwrap();
    node.gpu_open(2).unwrap();
    {
        let mut writes = UserWrites::default();
        let call = Call {
            caller: Caller {
                owner: OWNER,
                pid: 4243,
                admin: false,
                gpu_access: u32::MAX,
                pinned: false,
            },
            escape: escape::RM_ALLOC,
            control_node: true,
        };
        let mut alloc = |client: u32, parent: u32, new: u32, class: u32, params: &mut [u8]| {
            let mut top = [0u8; 48];
            top[0..4].copy_from_slice(&client.to_le_bytes());
            top[4..8].copy_from_slice(&parent.to_le_bytes());
            top[8..12].copy_from_slice(&new.to_le_bytes());
            top[12..16].copy_from_slice(&class.to_le_bytes());
            if !params.is_empty() {
                top[16..24].copy_from_slice(&0x7000_0100u64.to_le_bytes());
            }
            assert_eq!(
                node.execute_full(
                    &mut nv_rs_core::rmapi::memory::NoOs,
                    &mut nv_rs_core::rmapi::channel::NoEngine,
                    &call,
                    &mut top,
                    params,
                    &mut [],
                    &mut writes,
                ),
                0
            );
            assert_eq!(u32::from_le_bytes(top[40..44].try_into().unwrap()), 0);
        };
        // The device instances follow the order in which the GPUs were attached.
        for (client, dev, sub, instance) in [
            (CLIENT, DEV, SUB, 0u32),
            (CLIENT_GSP, DEV_GSP, SUB_GSP, 1u32),
            (CLIENT_KEPLER, DEV_KEPLER, SUB_KEPLER, 2u32),
        ] {
            alloc(client, 0, client, 0x41, &mut []);
            let mut dp = [0u8; 56];
            dp[0..4].copy_from_slice(&instance.to_le_bytes());
            dp[4..8].copy_from_slice(&client.to_le_bytes());
            dp[48] = 2;
            alloc(client, client, dev, 0x80, &mut dp);
            alloc(client, dev, sub, 0x2080, &mut [0u8; 4]);
        }
    }

    // SAFETY: fixture-only MMIO table; no hardware is touched.
    unsafe {
        fixture_mmio_set(0x8d400, 0xabcd_1234);
        fixture_mmio_set(0x8d40c, 0x11);
        fixture_mmio_set(0x8d410, 0x22);
        fixture_mmio_set(0x8d414, 0x33);
        fixture_mmio_set(0x8d418, 0x44);
        // PEX counter id 2 (the replay counter NVML asks for).
        fixture_mmio_set(0x8d580, 0x1234_5678);
    }
    let set_engine = |gpu_id: u32| {
        // SAFETY: the test holds `lock_test_engine_pool`, and slot 0 is not used elsewhere.
        let engine = unsafe { (*test_engine_pool()).test_engine() };
        engine.gpu_id = gpu_id;
        engine.active = true;
        engine.pci = pci;
    };
    set_engine(gpu);

    let run = |client: u32,
               control_node: bool,
               object: u32,
               flags: u32,
               size: u32,
               plen: usize,
               owner: u64|
     -> (i32, u32, [u8; 64]) {
        let mut top = [0u8; 32];
        top[0..4].copy_from_slice(&client.to_le_bytes());
        top[4..8].copy_from_slice(&object.to_le_bytes());
        top[8..12].copy_from_slice(&CMD.to_le_bytes());
        top[12..16].copy_from_slice(&flags.to_le_bytes());
        top[16..24].copy_from_slice(&0x1000u64.to_le_bytes());
        top[24..28].copy_from_slice(&size.to_le_bytes());
        top[28..32].copy_from_slice(&UNTOUCHED.to_le_bytes());
        let mut params = [0u8; 64];
        // SAFETY: RmapiWrite is plain old data; all-zero is a valid value.
        let mut w: [RmapiWrite; 3] = unsafe { core::mem::zeroed() };
        let mut wc = 0u32;
        let mut bm = 0u32;
        // SAFETY: every pointer is a live local of the stated length.
        let rc = unsafe {
            nv_rs_rmapi_execute(
                test_node.node,
                owner,
                owner,
                false,
                control_node,
                u32::MAX,
                escape::RM_CONTROL,
                top.as_mut_ptr(),
                top.len(),
                params.as_mut_ptr(),
                plen,
                core::ptr::null_mut(),
                0,
                w.as_mut_ptr(),
                &mut wc,
                core::ptr::null_mut(),
                &mut bm,
            )
        };
        (
            rc,
            u32::from_le_bytes(top[28..32].try_into().unwrap()),
            params,
        )
    };
    // The answer without the parameter block, for the refusals.
    let answer = |client: u32,
                  control_node: bool,
                  object: u32,
                  flags: u32,
                  size: u32,
                  plen: usize,
                  owner: u64| {
        let (rc, st, _) = run(client, control_node, object, flags, size, plen, owner);
        (rc, st)
    };

    // The subdevice answers from BAR0: the u16 is the low half of 0x8d400.
    let (rc, st, params) = run(CLIENT, true, SUB, 0, 18, 18, OWNER);
    assert_eq!((rc, st), (0, 0));
    assert_eq!(nv_rs_core::le::idx::u16(&params, 0), 0x1234);
    assert_eq!(nv_rs_core::le::idx::u32(&params, 2), 0x11);
    assert_eq!(nv_rs_core::le::idx::u32(&params, 6), 0x22);
    assert_eq!(nv_rs_core::le::idx::u32(&params, 10), 0x33);
    assert_eq!(nv_rs_core::le::idx::u32(&params, 14), 0x44);
    // The device handle is not a subdevice.
    assert_eq!(answer(CLIENT, true, DEV, 0, 18, 18, OWNER), (0, 0x56));
    // Serialized requests never reach a native body.
    assert_eq!(answer(CLIENT, true, SUB, 4, 18, 18, OWNER), (0, 0x6a));
    // A rejected flag and a wrong parameter size fail in the plan.
    assert_eq!(answer(CLIENT, true, SUB, 1, 18, 0, OWNER), (1, 0x1f));
    assert_eq!(answer(CLIENT, true, SUB, 0, 20, 20, OWNER), (1, 0x1f));
    // Another file's client, and the client object itself.
    assert_eq!(answer(CLIENT, true, SUB, 0, 18, 18, OWNER + 1), (1, 0x23));
    assert_eq!(answer(CLIENT, true, CLIENT, 0, 18, 18, OWNER), (0, 0x56));
    // A device node refuses the control escape before the server.
    assert_eq!(
        answer(CLIENT, false, SUB, 0, 18, 18, OWNER),
        (-22, UNTOUCHED)
    );

    // The GSP-RM GPU of the same engine keeps NOT_SUPPORTED.
    set_engine(gsp_gpu);
    assert_eq!(
        answer(CLIENT_GSP, true, SUB_GSP, 0, 18, 18, OWNER),
        (0, 0x56)
    );

    // 0x20801813 PEX counters on the same objects. Mask 0x2 is the replay counter
    // NVML's nvmlDeviceGetPcieReplayCounter asks for: one read of 0x8d580, kept as its
    // low 16 bits, at pexCounters[1] (+0x10). The mask is left as sent and no other
    // field is written.
    set_engine(gpu);
    let pex_run = |client: u32, object: u32, mask: u32| -> (i32, u32, [u8; 76]) {
        let mut top = [0u8; 32];
        top[0..4].copy_from_slice(&client.to_le_bytes());
        top[4..8].copy_from_slice(&object.to_le_bytes());
        top[8..12].copy_from_slice(&0x2080_1813u32.to_le_bytes());
        top[16..24].copy_from_slice(&0x1000u64.to_le_bytes());
        top[24..28].copy_from_slice(&76u32.to_le_bytes());
        top[28..32].copy_from_slice(&UNTOUCHED.to_le_bytes());
        let mut params = [0xa5u8; 76];
        params[0..4].copy_from_slice(&mask.to_le_bytes());
        // SAFETY: RmapiWrite is plain old data; all-zero is a valid value.
        let mut w: [RmapiWrite; 3] = unsafe { core::mem::zeroed() };
        let mut wc = 0u32;
        let mut bm = 0u32;
        // SAFETY: every pointer is a live local of the stated length.
        let rc = unsafe {
            nv_rs_rmapi_execute(
                test_node.node,
                OWNER,
                OWNER,
                false,
                true,
                u32::MAX,
                escape::RM_CONTROL,
                top.as_mut_ptr(),
                top.len(),
                params.as_mut_ptr(),
                params.len(),
                core::ptr::null_mut(),
                0,
                w.as_mut_ptr(),
                &mut wc,
                core::ptr::null_mut(),
                &mut bm,
            )
        };
        (
            rc,
            u32::from_le_bytes(top[28..32].try_into().unwrap()),
            params,
        )
    };
    let (rc, st, pex) = pex_run(CLIENT, SUB, 2);
    assert_eq!((rc, st), (0, 0));
    assert_eq!(nv_rs_core::le::idx::u32(&pex, 0), 2);
    assert_eq!(nv_rs_core::le::idx::u16(&pex, 0x10), 0x5678);
    // The sum bit was not requested: +4 keeps the caller's bytes, as does +0x12 on.
    assert_eq!(nv_rs_core::le::idx::u32(&pex, 4), 0xa5a5_a5a5);
    assert_eq!(&pex[0x12..], &[0xa5u8; 76 - 0x12]);
    // Kepler: the reader is not established, so the zero reply stays (a value here
    // would mean the chip limit is gone).
    set_engine(kepler_gpu);
    let (rc, st, pex) = pex_run(CLIENT_KEPLER, SUB_KEPLER, 2);
    assert_eq!((rc, st), (0, 0));
    assert_eq!(nv_rs_core::le::idx::u32(&pex, 0), 2);
    assert_eq!(&pex[4..], &[0u8; 72]);
    set_engine(gpu);
    // The GSP-RM GPU keeps the zero reply too.
    set_engine(gsp_gpu);
    let (rc, st, pex) = pex_run(CLIENT_GSP, SUB_GSP, 2);
    assert_eq!((rc, st), (0, 0));
    assert_eq!(&pex[4..], &[0u8; 72]);
    set_engine(gpu);

    // A Kepler GPU has no established reader: it keeps NOT_SUPPORTED with a live engine.
    set_engine(kepler_gpu);
    assert_eq!(
        answer(CLIENT_KEPLER, true, SUB_KEPLER, 0, 18, 18, OWNER),
        (0, 0x56)
    );
    set_engine(gpu);

    // No engine for the GPU: the dispatcher keeps NOT_SUPPORTED.
    // SAFETY: the test holds `lock_test_engine_pool`, and slot 0 is not used elsewhere.
    unsafe { (*test_engine_pool()).test_engine().active = false };
    assert_eq!(answer(CLIENT, true, SUB, 0, 18, 18, OWNER), (0, 0x56));
}

#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn procfs_vbios_words_come_from_native_facts_only() {
    let _lock = lock_test_engine_pool();
    let node = test_rmapi_node();
    let raw = node.node;
    let gm107 = add_test_gpu(raw, 1, 0x1380, 0x1170_00a2);
    let tu104 = add_test_gpu(raw, 2, 0x1eb1, 0x1640_00a1);
    let (mut revision, mut oem) = (0u32, 0u32);
    // Registered but not activated: the facts hold the seed, so there is nothing to print.
    assert_eq!(
        unsafe { nv_rs_rmapi_gpu_vbios_version(raw, gm107, &mut revision, &mut oem) },
        0
    );
    unsafe { publish_bios_version(raw, gm107, Some((0x8210_4000, 0x7c))) };
    assert_eq!(
        unsafe { nv_rs_rmapi_gpu_vbios_version(raw, gm107, &mut revision, &mut oem) },
        1
    );
    assert_eq!((revision, oem), (0x8210_4000, 0x7c));
    // A GSP-RM GPU prints the version once activation has read the PROM; before that it
    // prints nothing, as before.
    assert_eq!(
        unsafe { nv_rs_rmapi_gpu_vbios_version(raw, tu104, &mut revision, &mut oem) },
        0
    );
    unsafe { publish_bios_version(raw, tu104, Some((0x8a40_0b00, 0x01))) };
    assert_eq!(
        unsafe { nv_rs_rmapi_gpu_vbios_version(raw, tu104, &mut revision, &mut oem) },
        1
    );
    assert_eq!((revision, oem), (0x8a40_0b00, 0x01));
    assert_eq!(
        unsafe { nv_rs_rmapi_gpu_vbios_version(raw, 0x0900, &mut revision, &mut oem) },
        0
    );
    assert_eq!(
        unsafe { nv_rs_rmapi_gpu_vbios_version(raw, gm107, ptr::null_mut(), &mut oem) },
        EINVAL
    );
    let mut len = 0usize;
    let name = unsafe { nv_rs_device_name(0x1380, 0x10de, 0x1380, &mut len) };
    let name = unsafe { core::slice::from_raw_parts(name, len) };
    assert_eq!(name, b"NVIDIA GeForce GTX 750 Ti");
}

#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn inforom_ecc_v41_slot_exhaustion_and_reclaim_on_gpu_remove() {
    let _lock = lock_test_engine_pool();
    let node = test_rmapi_node();
    let raw = node.node;

    let mut gpu_ids = [0u32; GP100_INFOROM_SLOTS];
    let mut handles = [None; GP100_INFOROM_SLOTS];
    for (idx, dst) in gpu_ids.iter_mut().enumerate() {
        let bus = (idx + 1) as u8;
        let gpu_id = add_test_gpu(raw, bus, 0x1bb3, 0x1340_00a1);
        *dst = gpu_id;
        let mut entries = [[0u32; 8]; 16];
        entries[0][0] = 0x5a5a_0000 | gpu_id;
        let handle = publish_inforom_ecc_v41(gpu_id, &entries).expect("within 32-slot pool");
        handle.with_table(|t| assert_eq!(t.map(|v| v[0][0]), Some(0x5a5a_0000 | gpu_id)));
        handles[idx] = Some(handle);
    }
    assert!(publish_inforom_ecc_v41(0x0040_0000, &[[0u32; 8]; 16]).is_none());

    // Removing one GPU drops its GpuFacts, retires its generation-checked handle, and frees its slot.
    let freed_gpu = gpu_ids[7];
    let stale_handle = handles[7].unwrap();
    // SAFETY: `raw` is the live test `Node` under `_lock`.
    let removed_rc = unsafe { nv_rs_rmapi_gpu_remove(raw, 0, (freed_gpu >> 8) as u8, 0) };
    assert_eq!(removed_rc, 0);
    stale_handle.with_table(|t| assert!(t.is_none(), "removed GPU handle must fail closed"));
    let replacement = add_test_gpu(raw, 40, 0x1bb3, 0x1340_00a1);
    let mut repl_entries = [[0u32; 8]; 16];
    repl_entries[0][0] = 0x1234;
    let repl_handle = publish_inforom_ecc_v41(replacement, &repl_entries).expect("reclaimed slot");
    repl_handle.with_table(|t| assert_eq!(t.map(|v| v[0][0]), Some(0x1234)));
    // Stale handle from the removed GPU must never observe the replacement GPU's slot.
    stale_handle.with_table(|t| assert!(t.is_none()));

    // Clean up all remaining GPUs so globals return empty for other host unit tests.
    // SAFETY: `raw` is the live test `Node` under `_lock`.
    assert_eq!(unsafe { nv_rs_rmapi_gpu_remove(raw, 0, 40, 0) }, 0);
    for (idx, &gpu_id) in gpu_ids.iter().enumerate() {
        if idx == 7 {
            continue;
        }
        // SAFETY: `raw` is the live test `Node` under `_lock`.
        let rc = unsafe { nv_rs_rmapi_gpu_remove(raw, 0, (gpu_id >> 8) as u8, 0) };
        assert_eq!(rc, 0);
    }
}

/// The activation's VBIOS publication (`publish_bios_version`) against a reader under the node
/// lock: the procfs reader `nv_rs_rmapi_gpu_vbios_version` and the raw `GpuFacts` triple that
/// the `0x20800802` / `0x20800810` controls read.
///
/// A reader under the lock can run only before the publisher takes the lock or after it drops
/// it. The test lock stubs run a reader at both points. With exactly one lock per publication,
/// a reader that sees the state before the call at the lock point, and the state after the
/// call at the unlock point, proves every store is inside the one critical section, so no
/// reader can see a mix of an old and a new value.
#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn bios_version_publication_is_one_node_lock_section() {
    use core::cell::Cell;
    /// Reader status and words, then the raw (version, OEM, read) triple.
    type Seen = (i32, u32, u32, (u32, u8, bool));
    std::thread_local! {
        static GPU: Cell<u32> = const { Cell::new(0) };
        static AT_LOCK: Cell<Option<Seen>> = const { Cell::new(None) };
        static AT_UNLOCK: Cell<Option<Seen>> = const { Cell::new(None) };
    }
    fn observe() -> Seen {
        let (node, gpu) = (unsafe { RMAPI_NODE_PTR }, GPU.get());
        let (mut revision, mut oem) = (0u32, 0u32);
        let status = unsafe { nv_rs_rmapi_gpu_vbios_version(node, gpu, &mut revision, &mut oem) };
        let facts = unsafe { (*node).gpus.facts(gpu) }.expect("facts");
        let raw = (
            facts.bios_version,
            facts.bios_oem_version,
            facts.bios_version_read,
        );
        // Ready and fallback agree: procfs prints words exactly when the read was tried.
        assert_eq!(status == 1, raw.2);
        (status, revision, oem, raw)
    }
    let _lock = lock_test_engine_pool();
    let node = test_rmapi_node();
    let raw = node.node;
    let publish = |gpu: u32, read: Option<(u32, u8)>| {
        GPU.set(gpu);
        let before = observe();
        let locks = test_node_locks();
        test_after_next_node_lock(|| AT_LOCK.set(Some(observe())));
        test_after_next_node_unlock(|| AT_UNLOCK.set(Some(observe())));
        unsafe { publish_bios_version(raw, gpu, read) };
        assert_eq!(test_node_locks(), locks + 1, "one critical section");
        let at_lock = AT_LOCK.take().expect("reader ran at lock");
        let at_unlock = AT_UNLOCK.take().expect("reader ran at unlock");
        assert_eq!(at_lock, before, "no store before the lock");
        assert_eq!(at_unlock, observe(), "no store after the unlock");
        (at_lock, at_unlock)
    };
    let ready = |version: u32, oem: u8| (1, version, u32::from(oem), (version, oem, true));

    let gm107 = add_test_gpu(raw, 1, 0x1380, 0x1170_00a2);
    GPU.set(gm107);
    let (_, _, _, (seed_version, seed_oem, _)) = observe();
    let not_read = (0, 0, 0, (seed_version, seed_oem, false));
    // First read: not ready, then the whole new pair.
    assert_eq!(
        publish(gm107, Some((0x8210_4000, 0x7c))),
        (not_read, ready(0x8210_4000, 0x7c))
    );
    // A later activation reads another pair: the whole old pair, then the whole new pair.
    assert_eq!(
        publish(gm107, Some((0x8600_2300, 0x01))),
        (ready(0x8210_4000, 0x7c), ready(0x8600_2300, 0x01))
    );
    // A later activation whose PROM and ACPI reads both fail keeps the pair.
    assert_eq!(
        publish(gm107, None),
        (ready(0x8600_2300, 0x01), ready(0x8600_2300, 0x01))
    );
    // A first activation whose reads both fail: ready, with the seed (the stated limit).
    let second = add_test_gpu(raw, 2, 0x1380, 0x1170_00a2);
    assert_eq!(
        publish(second, None),
        (not_read, ready(seed_version, seed_oem))
    );
    // No facts: the lock is still taken once and nothing changes.
    GPU.set(gm107);
    let locks = test_node_locks();
    unsafe { publish_bios_version(raw, 0x0900, Some((1, 2))) };
    assert_eq!(test_node_locks(), locks + 1);
    assert_eq!(observe(), ready(0x8600_2300, 0x01));
}

/// A GSP-RM GPU's VBIOS facts (read from the PROM before the node lock and published through
/// `ga10x_facts`) reach both `GpuFacts` and the per-GPU power-limit slot.
#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn ga10x_facts_publishes_vbios_facts_from_prom() {
    use crate::rmapi_node::{apply_ga10x_vbios_facts, read_ga10x_vbios_facts_from};
    use nv_rs_core::gpu::ga10x_gsp::GcxSupport;
    use nv_rs_core::rmapi::nvml_ctrl::{PerfTestSpec, PwrLimits, VbiosP0Clocks};

    fn put_u32(buf: &mut [u8], off: usize, value: u32) {
        buf[off..off + 4].copy_from_slice(&value.to_le_bytes());
    }
    // Write a 6-byte BIT token: id, version, u16 size, u16 data pointer.
    let token = |buf: &mut [u8], off: usize, id: u8, version: u8, size: u16, ptr: u16| {
        buf[off] = id;
        buf[off + 1] = version;
        buf[off + 2..off + 4].copy_from_slice(&size.to_le_bytes());
        buf[off + 4..off + 6].copy_from_slice(&ptr.to_le_bytes());
    };

    // 4 KiB synthetic TU102 VBIOS image: BIT header at 0x100 with B, P and i tokens.
    let mut prom = [0u8; 0x1000];
    prom[0x100..0x106].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0]);
    prom[0x108] = 12;
    prom[0x109] = 6;
    prom[0x10a] = 3;
    token(&mut prom, 0x10c, b'B', 0, 0, 0x200);
    token(&mut prom, 0x112, b'P', 2, 0x9c, 0x300);
    token(&mut prom, 0x118, b'i', 2, 0x60, 0x500);
    let mut sum = 0u8;
    for byte in &prom[0x100..0x10b] {
        sum = sum.wrapping_add(*byte);
    }
    prom[0x10b] = 0u8.wrapping_sub(sum);

    // BIOSDATA: version + OEM byte.
    put_u32(&mut prom, 0x200, 0x0102_0304);
    prom[0x204] = 0x02;

    // BIT 'P' v2 data at 0x300: dword 17 -> PERF TEST SPEC table at 0x800, slot 0x2c ->
    // PWR_POLICY table 3.x at 0x700, and dword 0 -> P-state Table 4.0 at 0x600.
    put_u32(&mut prom, 0x300, 0x600);
    put_u32(&mut prom, 0x300 + 0x44, 0x800);
    put_u32(&mut prom, 0x300 + 0x2c, 0x700);
    // P-state Table 4.0 (Maxwell layout): P0 memory clock 900 MHz in clock domain 3.
    prom[0x600..0x606].copy_from_slice(&[0x40, 6, 1, 4, 9, 1]);
    prom[0x606] = 0x0f;
    prom[0x613..0x615].copy_from_slice(&900u16.to_le_bytes());
    // PWR_POLICY table 3.x: min/default/max 150/260/260 W.
    prom[0x700..0x704].copy_from_slice(&[0x30, 0x0b, 14, 1]);
    put_u32(&mut prom, 0x70b + 2, 150_000);
    put_u32(&mut prom, 0x70b + 6, 260_000);
    put_u32(&mut prom, 0x70b + 10, 260_000);
    // PERF TEST SPEC long-form table.
    prom[0x800..0x80e].copy_from_slice(&[
        0x10, 0x0e, 0x45, 0x00, 0x00, 0x3f, 0x42, 0x0f, 0x00, 0x02, 0x82, 0x00, 0x1e, 0x47,
    ]);
    // BIT 'i' v2 data: chip SKU "1E3", ECC gate byte 0x43 = 1.
    prom[0x530..0x533].copy_from_slice(b"1E3");
    prom[0x543] = 1;

    let rd = |addr: u64| -> u32 {
        let Some(off) = addr.checked_sub(0x30_0000) else {
            return 0;
        };
        let off = off as usize;
        if off + 4 <= prom.len() {
            u32::from_le_bytes([prom[off], prom[off + 1], prom[off + 2], prom[off + 3]])
        } else {
            0
        }
    };
    let vbios = read_ga10x_vbios_facts_from(ptr::null_mut(), rd);

    let expected_clocks = VbiosP0Clocks {
        base_gpc_khz: 0,
        boost_gpc_khz: 0,
        cuda_max_gpc_khz: 0,
        p0_gpc_max_khz: 0,
        p0_mclk_khz: 900_000,
    };
    let mut expected_reply = [0u8; 20];
    expected_reply[1] = 0x45;
    expected_reply[8] = 0x3f;
    expected_reply[9] = 0x42;
    expected_reply[10] = 0x0f;
    expected_reply[12..16].copy_from_slice(&[0x02, 0x82, 0x00, 0x1e]);
    expected_reply[17] = 0x47;
    let expected_limits = PwrLimits {
        min_mw: 150_000,
        default_mw: 260_000,
        max_mw: 260_000,
    };
    assert_eq!(vbios.bios, Some((0x0102_0304, 0x02)));
    assert_eq!(vbios.clocks, Some(expected_clocks));
    assert_eq!(
        vbios.perf_test_spec,
        Some(PerfTestSpec {
            reply: expected_reply
        })
    );
    assert_eq!(vbios.ecc_capable, Some(true));
    assert_eq!(vbios.pwr_limits, Some(expected_limits));
    assert_eq!(vbios.chip_sku, *b"1E3\0");

    struct SlotReset(u32);
    impl Drop for SlotReset {
        fn drop(&mut self) {
            nv_rs_rmapi_gpu_release_power_slot(self.0);
        }
    }
    let _lock = lock_test_engine_pool();
    let node = test_rmapi_node();
    let raw = node.node;
    let gpu_id = add_test_gpu(raw, 0xee, 0x1e30, 0x1620_00a1);
    let _reset = SlotReset(gpu_id);
    unsafe {
        crate::rmapi_node::ga10x_facts(
            gpu_id,
            0x1000,
            0x2000,
            Some([7; 16]),
            false,
            None,
            GcxSupport::default(),
            &vbios,
            0,
        );
    }
    let facts = unsafe { (*raw).gpus.facts(gpu_id) }.expect("facts");
    assert_eq!(
        (facts.bios_version, facts.bios_oem_version),
        (0x0102_0304, 0x02)
    );
    assert!(facts.bios_version_read);
    assert_eq!(facts.vbios_clocks, Some(expected_clocks));
    assert_eq!(
        facts.perf_test_spec,
        Some(PerfTestSpec {
            reply: expected_reply
        })
    );
    assert_eq!(facts.vbios_ecc_capable, Some(true));
    assert_eq!(facts.vbios_pwr_limits, Some(expected_limits));
    assert_eq!(facts.power_limit_mw, 260_000);
    assert_eq!(facts.vbios_chip_sku, *b"1E3\0");
    assert_eq!(gpu_vbios_power_limits(gpu_id), Some(expected_limits));
    // The published pair also feeds the procfs Video BIOS line and the native fallback controls.
    let (mut revision, mut oem) = (0u32, 0u32);
    assert_eq!(
        unsafe { nv_rs_rmapi_gpu_vbios_version(raw, gpu_id, &mut revision, &mut oem) },
        1
    );
    assert_eq!((revision, oem), (0x0102_0304, 0x02));

    // SAFETY: the test stub returns a plain value; the kernel unit tests run single-threaded.
    let published_cap = || unsafe { nv_rs_test_last_power_cap_mw() };
    assert_eq!(
        published_cap(),
        260_000,
        "a boot publishes the VBIOS default"
    );

    // The cap GSP-RM reports replaces the default; a poll that read no cap keeps the last one.
    for (reported, expected) in [(200_000, 200_000), (0, 200_000)] {
        // SAFETY: the test holds the engine pool lock and is the only user of the node.
        unsafe {
            ga10x_publish_telemetry(gpu_id, None, None, None, None, None, None, reported, 0, 0)
        };
        assert_eq!(published_cap(), expected);
    }

    // A reopen of a running GSP-RM keeps the cap in force, whether or not the read succeeds.
    let empty = crate::rmapi_node::Ga10xVbiosFacts::default();
    let facts = unsafe { (*raw).gpus.facts_mut(gpu_id) }.expect("facts");
    facts.power_limit_mw = 180_000;
    publish_power_cap_mw(gpu_id, 180_000);
    for read in [vbios, empty] {
        let reopen = crate::rmapi_node::Ga10xVbiosFacts {
            reopened: true,
            ..read
        };
        apply_ga10x_vbios_facts(facts, gpu_id, &reopen);
        assert_eq!(facts.power_limit_mw, 180_000);
        assert_eq!(published_cap(), 180_000);
        assert_eq!(facts.vbios_pwr_limits, Some(expected_limits));
        assert_eq!(gpu_vbios_power_limits(gpu_id), Some(expected_limits));
        assert_eq!(
            (facts.bios_version, facts.bios_version_read),
            (0x0102_0304, true)
        );
    }

    // A first open whose reads all fail leaves the seed version marked as not read.
    let mut unread = GpuFacts::new(0x1620_00a1, 0x1e30_10de, 0x12ba_10de, 0xa1);
    apply_ga10x_vbios_facts(&mut unread, 0xec00_0e31, &empty);
    assert!(!unread.bios_version_read);

    // The published fields are the reader's: clearing the snapshot clears the stale record.
    apply_ga10x_vbios_facts(facts, gpu_id, &empty);
    assert_eq!(facts.vbios_clocks, None);
    assert_eq!(facts.perf_test_spec, None);
    assert_eq!(facts.vbios_ecc_capable, None);
    assert_eq!(facts.vbios_pwr_limits, None);
    assert_eq!(facts.vbios_chip_sku, [0; 4]);
    assert_eq!(gpu_vbios_power_limits(gpu_id), None);
}

/// Copy the stored 16-byte GPU UUID into `out_uuid` when present and nonzero.
/// Returns 1 if a nonzero UUID was copied, 0 if absent or all-zero, or a negative errno.
///
/// # Safety
/// `node` was initialized, the caller holds the node mutex, and `out_uuid` points to 16 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rmapi_gpu_uuid(
    node: *mut Node,
    gpu_id: u32,
    out_uuid: *mut u8,
) -> i32 {
    unsafe {
        if !valid(node) || out_uuid.is_null() {
            return EINVAL;
        }
        let Some(facts) = (&*node).gpus.facts(gpu_id) else {
            return 0;
        };
        if facts.uuid.iter().all(|&b| b == 0) {
            return 0;
        }
        let mut i = 0usize;
        while i < 16 {
            ptr::write_volatile(out_uuid.add(i), facts.uuid[i]);
            i += 1;
        }
        1
    }
}

unsafe fn block<'a>(data: *mut u8, length: usize) -> &'a mut [u8] {
    unsafe {
        if length == 0 {
            &mut []
        } else {
            slice::from_raw_parts_mut(data, length)
        }
    }
}

/// # Safety
/// Caller holds the node mutex and supplies the identity saved by NVOS32.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rmapi_rollback_os_desc(
    node: *mut Node,
    client: u32,
    handle: u32,
    created_id: u64,
) {
    if !valid(node) {
        return;
    }
    unsafe {
        (*node).rollback_os_desc(
            &mut KernelOs,
            #[cfg(not(nv_rs_edu_guest))]
            &mut *ptr::addr_of_mut!(LIVE_ENGINES),
            #[cfg(nv_rs_edu_guest)]
            &mut nv_rs_core::rmapi::channel::NoEngine,
            client,
            handle,
            created_id,
        );
    }
}

/// Decodes a copied ioctl request before the node mutex is acquired.
///
/// # Safety
/// `top` must be readable for `len` bytes and `out` must be writable for one `OsDescPin`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rmapi_os_desc_request(
    escape: u32,
    top: *const u8,
    len: usize,
    control_node: bool,
    out: *mut OsDescPin,
) -> bool {
    if top.is_null() || out.is_null() {
        return false;
    }
    unsafe {
        let top = slice::from_raw_parts(top, len);
        let Some(request) = os_desc_prepin_ioctl(escape, top, control_node) else {
            return false;
        };
        out.write(OsDescPin {
            address: request.address,
            pages: request.pages,
            token: 0,
            status: 0,
            writable: request.writable,
            taken: false,
            created_id: 0,
        });
    }
    true
}

/// Returns 1 when the request is complete (`*result` is the ioctl result, the escape block
/// is to be copied back), 0 when `*length` bytes at user address `*address` are to be
/// copied in before `nv_rs_rmapi_execute`, or a negative errno for invalid arguments.
///
/// Stateless `RM_ALLOC` (`0x2b`) parameter-copy planner; safe to call without `nv_rs_rmapi_lock`.
/// # Safety
/// `top` points to `top_length` readable bytes; `address` and `length` are writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rmapi_prepare_alloc(
    control_node: bool,
    top: *const u8,
    top_length: usize,
    address: *mut u64,
    length: *mut usize,
) -> i32 {
    unsafe {
        if (top.is_null() && top_length != 0)
            || top_length > TOP_MAX
            || address.is_null()
            || length.is_null()
        {
            return EINVAL;
        }
        let slice = if top_length == 0 {
            &[]
        } else {
            core::slice::from_raw_parts(top, top_length)
        };
        let (user, len) = Node::prepare_alloc_stateless(control_node, slice);
        ptr::write(address, user);
        ptr::write(length, len);
        0
    }
}

/// # Safety
/// `node` was initialized; the caller holds the node mutex; `top` holds `top_length`
/// copied bytes; the three out pointers are writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rmapi_prepare(
    node: *mut Node,
    owner: u64,
    file_owner: u64,
    admin: bool,
    control_node: bool,
    gpu_access: u32,
    escape: u32,
    top: *mut u8,
    top_length: usize,
    address: *mut u64,
    length: *mut usize,
    result: *mut i32,
) -> i32 {
    // SAFETY: Caller holds the RMAPI node lock; `node`, `top`, `address`, `length`, and `result` are validated below before dereference.
    unsafe {
        if !valid(node)
            || (top.is_null() && top_length != 0)
            || top_length > TOP_MAX
            || address.is_null()
            || length.is_null()
            || result.is_null()
        {
            return EINVAL;
        }
        #[cfg(not(nv_rs_edu_guest))]
        let caller_pid = nv_rs_os_tgid();
        #[cfg(nv_rs_edu_guest)]
        let caller_pid = 0u32;
        let call = Call {
            caller: Caller {
                owner,
                pid: caller_pid,
                admin,
                gpu_access,
                pinned: false,
            },
            escape,
            control_node,
        };
        let build_major = if escape == nv_rs_core::rmapi::escape::RM_ALLOC {
            current_build_major()
        } else {
            None
        };
        match (&*node).prepare_with_file_owner(
            &call,
            file_owner,
            build_major,
            block(top, top_length),
        ) {
            Step::Finish(value) => {
                ptr::write(result, value);
                1
            }
            Step::Copy { address: user, len } => {
                ptr::write(address, user);
                ptr::write(length, len);
                0
            }
        }
    }
}

/// Returns 1 and fills `(input, output, length)` when the control carries a nested buffer.
///
/// # Safety
/// `top` and `params` are readable for their lengths; output pointers are writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rmapi_nested_plan(
    top: *const u8,
    top_length: usize,
    params: *const u8,
    params_length: usize,
    input: *mut u64,
    output: *mut u64,
    length: *mut usize,
) -> i32 {
    unsafe {
        if (top.is_null() && top_length != 0)
            || (params.is_null() && params_length != 0)
            || input.is_null()
            || output.is_null()
            || length.is_null()
        {
            return EINVAL;
        }
        let top_slice = if top_length == 0 {
            &[]
        } else {
            slice::from_raw_parts(top, top_length)
        };
        let params_slice = if params_length == 0 {
            &[]
        } else {
            slice::from_raw_parts(params, params_length)
        };
        match Node::nested_plan(top_slice, params_slice) {
            Some(plan) => {
                ptr::write(input, plan.input);
                ptr::write(output, plan.output);
                ptr::write(length, plan.len);
                1
            }
            None => 0,
        }
    }
}

/// Queries probed hardware facts for `gpu_id` (used by `modeset_ffi::nv_rs_modeset_query_gpu_caps`).
///
/// # Safety
/// Caller holds `nv_rs_rmapi_lock` (acquired in strict `nv_rs_rm_api_lock` -> `nv_rs_rmapi_lock` order).
#[inline(never)]
pub(crate) unsafe fn query_gpu_hw_facts(
    gpu_id: u32,
) -> Option<(u32, u32, u64, u64, u64, u64, bool)> {
    unsafe {
        let node = live_rmapi_node_mut()?;
        let facts = node.gpus.facts_mut(gpu_id)?;
        let boot0 = facts.boot0;
        #[cfg(not(nv_rs_edu_guest))]
        let opt_display_fuse = u32::from(facts.display_ruled_out())
            | crate::ga10x::get(gpu_id).map_or(0, |g| u32::from(g.display_fused_off()));
        #[cfg(nv_rs_edu_guest)]
        let opt_display_fuse = u32::from(facts.display_ruled_out());
        let (bar0, bar0_size, bar1, bar1_size) = match facts.bars {
            Some(b) => (b.bar0, b.bar0_size, b.bar1, b.bar1_size),
            None => (0, 0, 0, 0),
        };
        let uses_gsp = facts.uses_gsp_rm();
        Some((
            boot0,
            opt_display_fuse,
            bar0,
            bar0_size,
            bar1,
            bar1_size,
            uses_gsp,
        ))
    }
}

/// Runs `f` with the RM facts of `gpu_id` (`None` when the node or the GPU is absent),
/// holding the node mutex for the whole call. The first open of a device node writes those
/// facts (`nv_rs_rmapi_gpu_open`, the attach register read) holding only that mutex, so a
/// reader under `nv_rs_rm_api_lock` alone could see a `CeState` half-stored.
///
/// # Safety
/// The caller does not hold the node mutex. It may hold `nv_rs_rm_api_lock`: the lock order
/// is `nv_rs_rm_api_lock`, then the node mutex, never the reverse.
#[inline(never)]
pub(crate) unsafe fn with_gpu_facts<T>(
    gpu_id: Option<u32>,
    f: impl FnOnce(Option<&nv_rs_core::rmapi::gpu::GpuFacts>) -> T,
) -> T {
    #[cfg(not(nv_rs_edu_guest))]
    unsafe {
        nv_rs_rmapi_node_lock();
        let facts = gpu_id.and_then(|id| live_rmapi_node_ref()?.gpus.facts(id));
        let out = f(facts);
        nv_rs_rmapi_node_unlock();
        out
    }
    #[cfg(nv_rs_edu_guest)]
    {
        let _ = gpu_id;
        f(None)
    }
}

/// Dedicated internal RM client ID owning display scanout VRAM buffers allocated by
/// `nvidia_rs_modeset.ko` out of `ControlNode.classes.memory`.
#[cfg(not(nv_rs_edu_guest))]
const MODESET_VRAM_CLIENT: u32 = nv_rs_core::rmapi::server::INTERNAL_CLIENT_MODESET_VRAM;
#[cfg(not(nv_rs_edu_guest))]
static MODESET_VRAM_NEXT_HANDLE: AtomicU32 = AtomicU32::new(1);
/// 128-byte `NV_MEMORY_ALLOCATION_PARAMS` scratch in `.bss` (guarded by `nv_rs_rmapi_lock`)
/// to keep [`kernel_vram_alloc`] stack frames small and avoid `memset`.
#[cfg(not(nv_rs_edu_guest))]
static mut MODESET_VRAM_BLOCK: [u8; nv_rs_core::rmapi::memory::PARAMS] =
    [0; nv_rs_core::rmapi::memory::PARAMS];

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
unsafe fn modeset_bar1_window(node: &mut Node, gpu_id: u32) -> Option<(u64, u64)> {
    if let Some(g) = crate::ga10x::get(gpu_id) {
        return Some((g.mem.bar1_phys, g.mem.bar1_mapped));
    }
    let facts = node.gpus.facts_mut(gpu_id)?;
    let (bar1, bar1_size) = facts.bars.map_or((0, 0), |b| (b.bar1, b.bar1_size));
    let runtime = runtime_bar1_window(gpu_id, facts.boot0);
    Some(nv_rs_core::mmu::bar1_setup::resolve_modeset_bar1_window(
        bar1, bar1_size, runtime,
    ))
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
unsafe fn modeset_vram_window(
    node: &mut Node,
    gpu_id: u32,
) -> Option<(
    u64,
    u64,
    u64,
    u64,
    bool,
    nv_rs_core::rmapi::memory::PageGeometry,
)> {
    let (bar1_phys_base, bar1_mapped) = unsafe { modeset_bar1_window(node, gpu_id)? };
    let (is_turing_plus, page_geom) = node.gpus.facts_mut(gpu_id).map_or(
        (false, nv_rs_core::rmapi::memory::PageGeometry::V2_DEFAULT),
        |f| (((f.boot0 >> 20) & 0x1ff) >= 0x160, f.page_geometry()),
    );
    if let Some(g) = crate::ga10x::get(gpu_id) {
        return Some((
            g.mem.client_base,
            g.mem.client_last,
            bar1_phys_base,
            bar1_mapped,
            is_turing_plus,
            page_geom,
        ));
    }
    let video = node.gpus.facts_mut(gpu_id)?.video?;
    Some((
        video.base,
        video.last,
        bar1_phys_base,
        bar1_mapped,
        is_turing_plus,
        page_geom,
    ))
}

/// Allocates a contiguous VRAM scanout buffer for `nvidia_rs_modeset.ko` out of the
/// authoritative `ControlNode.classes.memory` allocator so `FB_GET_INFO_V2` and CUDA/UVM
/// share the exact same VRAM heap accounting.
///
/// `flags & 1 != 0` (`BAR1_MAPPABLE`) constrains the allocation to
/// `[client_base, min(client_last, bar1_mapped - 1)]`.
/// `flags & 2 != 0` selects generic block-linear `pte_kind` (`0x06` Turing+, `0xfe` pre-Turing).
///
/// # Safety
/// Caller holds `nv_rs_rmapi_lock` (acquired in strict `nv_rs_rm_api_lock` -> `nv_rs_rmapi_lock` order).
#[cfg(not(nv_rs_edu_guest))]
fn static_bar1_mappable(
    bar1_phys_base: u64,
    bar1_mapped: u64,
    offset: u64,
    size: u64,
) -> (bool, u64) {
    let mappable = bar1_phys_base != 0
        && bar1_mapped != 0
        && offset
            .checked_add(size)
            .is_some_and(|end| end <= bar1_mapped);
    (
        mappable,
        if mappable {
            bar1_phys_base.saturating_add(offset)
        } else {
            0
        },
    )
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) unsafe fn modeset_vram_alloc(
    gpu_id: u32,
    size: u64,
    align: u64,
    flags: u32,
    out: &mut crate::modeset_ffi::NvRsModesetVramAlloc,
) -> i32 {
    unsafe {
        if size == 0 || (align != 0 && !align.is_power_of_two()) {
            return EINVAL;
        }
        let Some(node) = live_rmapi_node_mut() else {
            return -19; // -ENODEV
        };
        let Some((heap_base, client_last, bar1_phys_base, bar1_mapped, is_turing_plus, page_geom)) =
            modeset_vram_window(node, gpu_id)
        else {
            return -19; // -ENODEV
        };
        let static_prefix = bar1_allows_static_modeset_prefix(gpu_id);
        let bar1_req = (flags & 1) != 0;
        // On pure dynamic-BAR1 GPUs (GV100), fail closed on `BAR1_MAPPABLE` modeset allocations;
        // on hybrid GSP-RM dynamic BAR1 (e.g. TU106), permit the permanent 1:1 static prefix
        // `[client_base, bar1_mapped)` (e.g. display head LUTs) while leaving high VRAM dynamic.
        let region_last = if bar1_req {
            if !static_prefix || bar1_phys_base == 0 || bar1_mapped == 0 {
                return -12; // -ENOMEM
            }
            client_last.min(bar1_mapped.saturating_sub(1))
        } else {
            client_last
        };
        if heap_base > region_last {
            return -12; // -ENOMEM
        }
        let region = nv_rs_core::rmapi::memory::VideoRegion {
            base: heap_base,
            last: region_last,
        };
        let pte_kind = if (flags & 2) != 0 {
            if is_turing_plus {
                0x06
            } else {
                0xfe
            }
        } else {
            0x00
        };
        let (granted, handle, gpu_gen) = match kernel_vram_alloc(
            node,
            gpu_id,
            MODESET_VRAM_CLIENT,
            &MODESET_VRAM_NEXT_HANDLE,
            size,
            align,
            &region,
            pte_kind,
            is_turing_plus,
            page_geom,
        ) {
            Ok(v) => v,
            Err(e) => return e,
        };

        let (is_bar1, out_bar1_phys) = if static_prefix {
            static_bar1_mappable(bar1_phys_base, bar1_mapped, granted.offset, granted.size)
        } else {
            (false, 0)
        };
        *out = crate::modeset_ffi::NvRsModesetVramAlloc {
            vram_offset: granted.offset,
            bar1_phys: out_bar1_phys,
            size: granted.size,
            token: nv_rs_core::rmapi::system::GpuTable::encode_modeset_vram_token(gpu_gen, handle),
            pte_kind,
            bar1_mappable: u8::from(is_bar1),
            pad: [0; 6],
        };
        0
    }
}

/// The allocation [`modeset_vram_alloc`] and [`hmm_vram_root_alloc`] share: `size` contiguous bytes of video memory
/// aligned to `align` in `region` for the kernel-internal RM client `client`, out of `ControlNode.classes.memory`,
/// the allocator every client shares (so `FB_GET_INFO_V2` and RUSD's `pmaMemoryInfo` count it), scrubbed or zeroed
/// as a client 0x40 alloc, and recorded as memory object `client:handle` with `pte_kind`. Returns the grant, the handle and the GPU's instance
/// generation, or a negative errno: `-EINVAL` for a request the allocator refuses as invalid, `-ENODEV` for a GPU
/// gone meanwhile, else `-ENOMEM`.
///
/// # Safety
/// Caller holds `nv_rs_rmapi_lock` and no GA10x GPU.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
unsafe fn kernel_vram_alloc(
    node: &mut Node,
    gpu_id: u32,
    client: u32,
    next_handle: &AtomicU32,
    size: u64,
    align: u64,
    region: &nv_rs_core::rmapi::memory::VideoRegion,
    pte_kind: u8,
    is_turing_plus: bool,
    page_geom: nv_rs_core::rmapi::memory::PageGeometry,
) -> Result<(nv_rs_core::rmapi::memory::Video, u32, u32), i32> {
    unsafe {
        let block = &mut *ptr::addr_of_mut!(MODESET_VRAM_BLOCK);
        let eff_align = align.max(nv_rs_core::rmapi::memory::FRAME);
        contiguous_vram_params(block, client, size, eff_align);

        // Same fault latch and scrub wait as a client 0x40 alloc. `video_alloc` alone
        // neither skips a live SCRUBBING span nor sees an unclean CE retire.
        // `Fallback` is not a finished scrub: zero it before scanout can map it,
        // the way a client 0x40 alloc does.
        let granted = {
            let engine = &mut *ptr::addr_of_mut!(LIVE_ENGINES);
            match gpu::grant_client_video_for_geom(
                &mut node.classes.memory,
                engine,
                gpu_id,
                block,
                region,
                is_turing_plus,
                page_geom,
            ) {
                Ok(nv_rs_core::rmapi::memory::ScrubGrant::Clean(video)) => video,
                Ok(nv_rs_core::rmapi::memory::ScrubGrant::Fallback(video)) => {
                    if nv_rs_core::rmapi::channel::zero_granted_video(
                        &node.classes.memory,
                        engine,
                        &node.classes.channels,
                        gpu_id,
                        &video,
                        pte_kind,
                    )
                    .is_err()
                    {
                        node.classes.memory.free_scatter_id(video.scatter_id);
                        return Err(-12); // -ENOMEM
                    }
                    video
                }
                Err(st) if st == nv_rs_core::rmapi::status::INVALID_ARGUMENT => return Err(EINVAL),
                Err(_) => return Err(-12), // -ENOMEM
            }
        };

        let mut handle = 0u32;
        for _ in 0..64 {
            let cand = next_handle.fetch_add(1, Ordering::Relaxed);
            if cand != 0
                && node
                    .classes
                    .memory
                    .find(client, cand)
                    .is_none()
            {
                handle = cand;
                break;
            }
        }
        if handle == 0 {
            node.classes.memory.free_scatter_id(granted.scatter_id);
            return Err(-12); // -ENOMEM
        }
        let Some(gpu_gen) = node.gpus.instance_gen(gpu_id) else {
            node.classes.memory.free_scatter_id(granted.scatter_id);
            return Err(-19); // -ENODEV
        };
        if node
            .classes
            .memory
            .insert(nv_rs_core::rmapi::memory::Object {
                client,
                handle,
                gpu: gpu_id,
                size: granted.size,
                backing: nv_rs_core::rmapi::memory::Backing::Video {
                    offset: granted.offset,
                    bytes: granted.size,
                    page: granted.page,
                    pte_kind,
                    scatter_id: granted.scatter_id,
                },
                p2p: 0,
                device_read_only: false,
                duped: false,
            })
            .is_err()
        {
            node.classes.memory.free_scatter_id(granted.scatter_id);
            return Err(-12); // -ENOMEM
        }
        // stock's PMA runs `_memmgrPmaStatsUpdateCb` at the end of every `pmaAllocatePages`, whoever allocates; the
        // modeset and HMM callers are outside any escape, so RUSD's `pmaMemoryInfo` is written here
        crate::gsp_route::rusd_mem_refresh(node);
        Ok((granted, handle, gpu_gen))
    }
}

/// Fills `block` as the NV_MEMORY_ALLOCATION_PARAMS of a contiguous video memory allocation the driver makes for
/// itself (a scanout buffer, a chunk lent to the kernel-side area): `size` bytes at `align`, owned by `owner`.
#[cfg(not(nv_rs_edu_guest))]
fn contiguous_vram_params(
    block: &mut [u8; nv_rs_core::rmapi::memory::PARAMS],
    owner: u32,
    size: u64,
    align: u64,
) {
    for b in block.iter_mut() {
        // SAFETY: `b` is a valid byte of `block`; one store at a time, the kernel object may not call memset.
        unsafe { ptr::write_volatile(b, 0) };
    }
    use nv_rs_core::le::idx::{put_u32, put_u64};
    // owner (+0), flags (+8), attr (+24), size (+64), alignment (+72)
    put_u32(block, 0, owner);
    put_u32(block, 8, nv_rs_core::rmapi::memory::FLAG_ALIGNMENT_FORCE);
    // PHYSICALITY_CONTIGUOUS (2 << 27) | LOCATION_VIDMEM (0 << 25) | PAGE_SIZE_BIG (2 << 23).
    put_u32(block, 24, (2u32 << 27) | (2u32 << 23));
    put_u64(block, 64, size);
    put_u64(block, 72, align);
}

/// Owner of the client-heap chunks lent to a GA10x kernel-side area for context buffers (#2489).
#[cfg(not(nv_rs_edu_guest))]
const SPILL_CLIENT: u32 = nv_rs_core::gpu::kchan::kernel_client::KERNEL_SPILL;
#[cfg(not(nv_rs_edu_guest))]
static SPILL_NEXT_HANDLE: AtomicU32 = AtomicU32::new(1);
/// Every chunk lent and not yet returned, as (GPU, handle); under the RM API node's lock. The session that holds
/// them can end without the node (suspend, a runtime park), so `on_ga10x_dma_quiesced` finds them here.
#[cfg(not(nv_rs_edu_guest))]
static mut SPILL_LENT: [(u32, u32); 8 * crate::ga10x_mem::SPILL_SLOTS] =
    [(0, 0); 8 * crate::ga10x_mem::SPILL_SLOTS];
/// The NV_MEMORY_ALLOCATION_PARAMS of [`spill_lend`], under the RM API node's lock.
#[cfg(not(nv_rs_edu_guest))]
static mut SPILL_BLOCK: [u8; nv_rs_core::rmapi::memory::PARAMS] =
    [0; nv_rs_core::rmapi::memory::PARAMS];

/// Lends `gpu_id`'s kernel-side area client-heap video memory until two context sets of `set` would be placed,
/// and takes back empty chunks once the area alone would place four (stock divergence SD-102). Stock CPU-RM allocates those buffers from the whole FB
/// heap (PMA), so a full area should not fail an allocation the heap can serve.
/// Lending and returning a chunk allocate and free client memory, which reaches the GPU again (`ga10x::get`), so no
/// reference to the GPU is held across them: the caller holds none, and each step here takes its own.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn spill_top_up(node: &mut Node, gpu_id: u32, set: [u64; 3]) {
    // room for two context sets before the object, and a chunk goes back only once the area alone holds four
    let two: [u64; 6] = core::array::from_fn(|i| set[i % 3]);
    let want = two.iter().fold(0u64, |a, &b| a.saturating_add(b));
    while crate::ga10x::get(gpu_id).is_some_and(|g| g.mem.spill_wanted(&two)) {
        let (base, token) = match spill_lend(node, gpu_id) {
            Ok(lent) => lent,
            Err(why) => {
                spill_refused(gpu_id, why, want);
                break;
            }
        };
        if !crate::ga10x::get(gpu_id).is_some_and(|g| g.mem.spill_add(base, token)) {
            spill_return(node, gpu_id, token);
            spill_refused(gpu_id, 7, want);
            break;
        }
    }
    spill_take_back(node, gpu_id, set);
}

/// Gives back `gpu_id`'s empty lent chunks once its area alone would place four context sets of `set`. The GPU is
/// borrowed only to pick each chunk, not while [`spill_return`] frees it.
#[cfg(not(nv_rs_edu_guest))]
fn spill_take_back(node: &mut Node, gpu_id: u32, set: [u64; 3]) {
    let four: [u64; 12] = core::array::from_fn(|i| set[i % 3]);
    while let Some(token) = crate::ga10x::get(gpu_id).and_then(|g| g.mem.spill_take_empty(&four)) {
        spill_return(node, gpu_id, token);
    }
}

/// After a confirmed RM_FREE or a file's close (its clients freed), which may have emptied a lent chunk:
/// [`spill_take_back`] on every GA10x GPU with chunks lent, so an idle session does not keep them. The GPUs are
/// listed first and the chunks returned after, outside [`crate::ga10x::each_active`]'s borrow. The caller holds the RM
/// API node's lock.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn spill_after_free(node: &mut Node) {
    let mut lent = [(0u32, [0u64; 3]); crate::ga10x::MAX_GPUS];
    let mut n = 0;
    crate::ga10x::each_active(|g| {
        if g.mem.any_lent() && n < lent.len() {
            lent[n] = (g.gpu_id, g.ctx_sizes());
            n += 1;
        }
    });
    for &(gpu_id, set) in &lent[..n] {
        spill_take_back(node, gpu_id, set);
    }
}

/// Logs why a chunk could not be lent, once per reason in a row: 1 no client heap, 2 grant refused, 3 misaligned or
/// short grant, 4 no handle, 5 insert failed, 6 no free lent slot, 7 the area refused the base.
#[cfg(not(nv_rs_edu_guest))]
fn spill_refused(gpu_id: u32, why: u32, want: u64) {
    static LAST: AtomicU32 = AtomicU32::new(0);
    let Some(g) = crate::ga10x::get(gpu_id) else {
        return;
    };
    if LAST.swap(why, Ordering::Relaxed) != why {
        crate::ga10x_gsp::error(
            g.mem.regs.0,
            b"kernel-side video memory: could not lend a client-heap chunk (reason, wanted, area free, heap base)\0",
            u64::from(why),
            want,
            g.mem.int_free(),
            g.mem.client_base,
        );
    }
}

/// One [`crate::ga10x_mem::SPILL_CHUNK`] of `gpu_id`'s client heap, 2 MiB aligned, preferably above the BAR1 window
/// (BAR1-visible memory stays with the clients that map it), else anywhere in the heap; its base and token.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn spill_lend(node: &mut Node, gpu_id: u32) -> Result<(u64, u64), u32> {
    const CHUNK: u64 = crate::ga10x_mem::SPILL_CHUNK;
    const ALIGN: u64 = 0x20_0000;
    // the GPU is read here and after the grant, not held across it
    let Some((base, last, bar1_mapped)) =
        crate::ga10x::get(gpu_id).map(|g| (g.mem.client_base, g.mem.client_last, g.mem.bar1_mapped))
    else {
        return Err(1);
    };
    if base > last {
        return Err(1);
    }
    let above = bar1_mapped.next_multiple_of(ALIGN).max(base);
    let region = nv_rs_core::rmapi::memory::VideoRegion {
        base: if above <= last && last - above + 1 >= CHUNK {
            above
        } else {
            base
        },
        last,
    };
    // SAFETY: the caller holds the RM API node's lock, the only user of SPILL_BLOCK.
    let block = unsafe { &mut *ptr::addr_of_mut!(SPILL_BLOCK) };
    let turing_plus = node
        .gpus
        .facts_mut(gpu_id)
        .is_some_and(|f| ((f.boot0 >> 20) & 0x1ff) >= 0x160);
    // SAFETY: the caller holds the RM API node's lock, which serializes every user of LIVE_ENGINES.
    let engine = unsafe { &mut *ptr::addr_of_mut!(LIVE_ENGINES) };
    // A `Fallback` grant is not scrubbed; that is fine here: `ga10x_objects::alloc_ctx_zeroed` zeroes every context
    // buffer placed in it.
    // Above the BAR1 window first; when that part has no free chunk, anywhere in the heap. Any other refusal (a
    // scrub fault, a hold) is final. The grant may write the block, so each try fills it afresh.
    let regions = [
        region,
        nv_rs_core::rmapi::memory::VideoRegion { base, last },
    ];
    let tries = if region.base != base { 2 } else { 1 };
    let mut video = None;
    for r in &regions[..tries] {
        contiguous_vram_params(block, SPILL_CLIENT, CHUNK, ALIGN);
        match gpu::grant_client_video(
            &mut node.classes.memory,
            engine,
            gpu_id,
            block,
            r,
            turing_plus,
        ) {
            Ok(
                nv_rs_core::rmapi::memory::ScrubGrant::Clean(v)
                | nv_rs_core::rmapi::memory::ScrubGrant::Fallback(v),
            ) => {
                video = Some(v);
                break;
            }
            Err(st) if st == nv_rs_core::rmapi::status::NO_MEMORY => {}
            Err(_) => return Err(2),
        }
    }
    let Some(video) = video else {
        return Err(2);
    };
    if video.offset & (ALIGN - 1) != 0 || video.size < CHUNK {
        node.classes.memory.free_scatter_id(video.scatter_id);
        return Err(3);
    }
    let handle = (0..64)
        .map(|_| SPILL_NEXT_HANDLE.fetch_add(1, Ordering::Relaxed))
        .find(|&h| h != 0 && node.classes.memory.find(SPILL_CLIENT, h).is_none());
    let inserted = handle.is_some_and(|handle| {
        node.classes
            .memory
            .insert(nv_rs_core::rmapi::memory::Object {
                client: SPILL_CLIENT,
                handle,
                gpu: gpu_id,
                size: video.size,
                backing: nv_rs_core::rmapi::memory::Backing::Video {
                    offset: video.offset,
                    bytes: video.size,
                    page: video.page,
                    pte_kind: 0,
                    scatter_id: video.scatter_id,
                },
                p2p: 0,
                device_read_only: false,
                duped: false,
            })
            .is_ok()
    });
    // SAFETY: the caller holds the RM API node's lock, which guards SPILL_LENT.
    let slot = unsafe {
        (*ptr::addr_of_mut!(SPILL_LENT))
            .iter_mut()
            .find(|e| e.1 == 0)
    };
    let (Some(slot), Some(h)) = (slot, handle.filter(|_| inserted)) else {
        if inserted {
            spill_return(node, gpu_id, u64::from(handle.unwrap_or(0)));
            return Err(6);
        }
        node.classes.memory.free_scatter_id(video.scatter_id);
        return Err(if handle.is_none() { 4 } else { 5 });
    };
    *slot = (gpu_id, h);
    if let Some(g) = crate::ga10x::get(gpu_id) {
        crate::ga10x_gsp::note(
            g.pci,
            b"kernel-side video memory: lent a client-heap chunk (base, size, area in use)\0",
            video.offset,
            video.size,
            g.mem.int_used,
            0,
        );
    }
    Ok((video.offset, u64::from(h)))
}

/// Takes back a chunk [`spill_lend`] lent, once nothing in it is in use.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn spill_return(node: &mut Node, gpu_id: u32, token: u64) {
    let Ok(handle) = u32::try_from(token) else {
        return;
    };
    // SAFETY: the caller holds the RM API node's lock, which guards SPILL_LENT.
    for e in unsafe { (*ptr::addr_of_mut!(SPILL_LENT)).iter_mut() } {
        if *e == (gpu_id, handle) {
            *e = (0, 0);
        }
    }
    let Some(obj) = node.classes.memory.find(SPILL_CLIENT, handle) else {
        return;
    };
    if obj.gpu != gpu_id {
        return;
    }
    let backing = obj.backing;
    if node.classes.memory.remove(SPILL_CLIENT, handle).is_some() {
        // SAFETY: the caller holds the RM API node's lock, which serializes every user of LIVE_ENGINES.
        nv_rs_core::rmapi::channel::release_video_if_unreferenced(
            &mut node.classes.memory,
            unsafe { &mut *ptr::addr_of_mut!(LIVE_ENGINES) },
            gpu_id,
            backing,
        );
    }
}

/// Frees a VRAM scanout buffer previously allocated by [`modeset_vram_alloc`].
///
/// # Safety
/// Caller holds `nv_rs_rmapi_lock` (acquired in strict `nv_rs_rm_api_lock` -> `nv_rs_rmapi_lock` order).
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) unsafe fn modeset_vram_free(gpu_id: u32, token: u64) {
    unsafe {
        let (token_gen, handle) =
            nv_rs_core::rmapi::system::GpuTable::decode_modeset_vram_token(token);
        if token_gen == 0 || handle == 0 {
            return;
        }
        let Some(node) = live_rmapi_node_mut() else {
            return;
        };
        if let Some(obj) = node.classes.memory.find(MODESET_VRAM_CLIENT, handle) {
            let obj_gpu = obj.gpu;
            let backing = obj.backing;
            if node
                .gpus
                .modeset_vram_token_matches(gpu_id, obj_gpu, token)
                .is_some()
            {
                // A Wayland client may still hold the scanout through an imported duplicate or
                // an export pin: kernel_vram_free hands the frames back only once nothing does.
                kernel_vram_free(node, MODESET_VRAM_CLIENT, handle, obj_gpu, backing);
            }
        }
    }
}

/// Frees the kernel-internal video memory object `client:handle` of [`kernel_vram_alloc`] on `gpu`: its BAR1
/// mappings first (a kernel `ioremap` and a dynamic BAR1 cookie go before the frames are scrubbed or handed back,
/// #1272), then the object, then the frames once no duplicate or export still references `backing`; RUSD's
/// `pmaMemoryInfo` follows.
///
/// # Safety
/// Caller holds `nv_rs_rmapi_lock` and no GA10x GPU.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
unsafe fn kernel_vram_free(
    node: &mut Node,
    client: u32,
    handle: u32,
    gpu: u32,
    backing: nv_rs_core::rmapi::memory::Backing,
) {
    unsafe {
        node.classes.memory.drop_mappings(client, handle, |mapping| {
            nv_rs_core::rmapi::memory::release_video_mapping(&mut KernelOs, gpu, mapping);
        });
        if node.classes.memory.remove(client, handle).is_some() {
            nv_rs_core::rmapi::channel::release_video_if_unreferenced(
                &mut node.classes.memory,
                &mut *ptr::addr_of_mut!(LIVE_ENGINES),
                gpu,
                backing,
            );
        }
        // and of every `pmaFreePages`, as for [`kernel_vram_alloc`]
        crate::gsp_route::rusd_mem_refresh(node);
    }
}

/// Internal RM client owning the 2 MiB video memory roots HMM migration hands out as device pages (stock UVM's PMM
/// takes its root chunks from the PMA every RM client shares, `uvm_pmm_gpu.c`).
#[cfg(not(nv_rs_edu_guest))]
const HMM_VRAM_CLIENT: u32 = nv_rs_core::rmapi::server::INTERNAL_CLIENT_HMM_VRAM;
#[cfg(not(nv_rs_edu_guest))]
static HMM_VRAM_NEXT_HANDLE: AtomicU32 = AtomicU32::new(1);
/// `UVM_CHUNK_SIZE_MAX`: the size and alignment of one HMM root.
#[cfg(not(nv_rs_edu_guest))]
const HMM_VRAM_ROOT_BYTES: u64 = 2 << 20;

/// One 2 MiB root of video memory for HMM device pages on `gpu_id`, anywhere in the GPU's client heap: its offset
/// and the handle [`hmm_vram_root_free`] takes, or a negative errno (`-ENODEV` without an RM API node or GPU,
/// `-ENOMEM` when the heap has no room).
///
/// # Safety
/// Caller holds `nv_rs_rmapi_lock`.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) unsafe fn hmm_vram_root_alloc(gpu_id: u32) -> Result<(u64, u32), i32> {
    unsafe {
        let Some(node) = live_rmapi_node_mut() else {
            return Err(-19); // -ENODEV
        };
        let Some((heap_base, client_last, _, _, is_turing_plus, page_geom)) = modeset_vram_window(node, gpu_id)
        else {
            return Err(-19); // -ENODEV
        };
        if heap_base > client_last {
            return Err(-12); // -ENOMEM
        }
        let region = nv_rs_core::rmapi::memory::VideoRegion {
            base: heap_base,
            last: client_last,
        };
        let (granted, handle, _) = kernel_vram_alloc(
            node,
            gpu_id,
            HMM_VRAM_CLIENT,
            &HMM_VRAM_NEXT_HANDLE,
            HMM_VRAM_ROOT_BYTES,
            HMM_VRAM_ROOT_BYTES,
            &region,
            0,
            is_turing_plus,
            page_geom,
        )?;
        Ok((granted.offset, handle))
    }
}

/// The end of `gpu_id`'s client heap (its last byte + 1, page aligned): HMM device pages cover video memory up to
/// there. 0 without an RM API node or GPU.
///
/// # Safety
/// Caller holds `nv_rs_rmapi_lock`.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) unsafe fn hmm_vram_bytes(gpu_id: u32) -> u64 {
    unsafe {
        let Some(node) = live_rmapi_node_mut() else {
            return 0;
        };
        modeset_vram_window(node, gpu_id).map_or(0, |(_, client_last, ..)| client_last.saturating_add(1) & !0xfff)
    }
}

/// Gives a root of [`hmm_vram_root_alloc`] back.
///
/// # Safety
/// Caller holds `nv_rs_rmapi_lock`.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) unsafe fn hmm_vram_root_free(gpu_id: u32, handle: u32) {
    unsafe {
        let Some(node) = live_rmapi_node_mut() else {
            return;
        };
        let Some(obj) = node.classes.memory.find(HMM_VRAM_CLIENT, handle) else {
            return;
        };
        if obj.gpu == gpu_id {
            let backing = obj.backing;
            kernel_vram_free(node, HMM_VRAM_CLIENT, handle, gpu_id, backing);
        }
    }
}

/// Imports export slot 0 of a retained `/dev/nvidiactl` file into modeset client `h_client`.
/// `h_object` is the requested handle (0 lets RM pick) and is updated on success.
///
/// Strict lock order: `nv_rs_rm_api_lock` -> `nv_rs_rmapi_lock`.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) unsafe fn import_modeset_rm_file(
    h_client: u32,
    filp: *mut core::ffi::c_void,
    h_parent: u32,
    h_object: &mut u32,
) -> i32 {
    // SAFETY: caller holds `nv_rs_rm_api_lock` then `nv_rs_rmapi_lock`; `filp` is a
    // retained `/dev/nvidiactl` file whose owner token C resolves without `fget`.
    unsafe {
        if h_client == 0 || filp.is_null() || h_parent == 0 {
            return -22; // -EINVAL
        }
        let fd_owner = nv_rs_rmapi_os_file_owner(filp);
        if fd_owner == 0 {
            return -22; // -EINVAL
        }
        let Some(node) = live_rmapi_node_mut() else {
            return -19; // -ENODEV
        };
        let caller = Caller {
            owner: nv_rs_core::rmapi::server::KERNEL_MODESET_OWNER,
            pid: 0,
            admin: true,
            gpu_access: u32::MAX,
            pinned: false,
        };
        let st =
            node.import_object_from_export_owner(&caller, fd_owner, h_client, h_parent, h_object);
        if st == nv_rs_core::rmapi::status::OK {
            0
        } else {
            -22 // -EINVAL
        }
    }
}

/// Resolves a client-owned RM video memory object (`0x0040` / `0x00003d06` imported FD)
/// into its VRAM offset, BAR1 physical address, size, and `pte_kind` so `nvidia_rs_modeset.ko`
/// can bind host-side `NV01_CONTEXT_DMA` descriptors for Ada/Ampere scanout.
///
/// # Safety
/// Caller holds `nv_rs_rmapi_lock` (acquired in strict `nv_rs_rm_api_lock` -> `nv_rs_rmapi_lock` order).
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) unsafe fn query_modeset_rm_mem(
    h_client: u32,
    h_memory: u32,
    out: &mut crate::modeset_ffi::NvRsModesetVramAlloc,
) -> i32 {
    unsafe {
        *out = crate::modeset_ffi::NvRsModesetVramAlloc::default();
        if h_client == 0 || h_memory == 0 {
            return -22; // -EINVAL
        }
        let Some(node) = live_rmapi_node_mut() else {
            return -19; // -ENODEV
        };
        let Some(obj) = node.classes.memory.find(h_client, h_memory) else {
            return -2; // -ENOENT
        };
        let gpu_id = obj.gpu;
        match obj.backing {
            nv_rs_core::rmapi::memory::Backing::Video {
                offset,
                bytes,
                pte_kind,
                scatter_id,
                ..
            } => {
                if scatter_id != 0 || bytes == 0 {
                    return -22; // -EINVAL
                }
                // Never hand out an unrefcounted dynamic BAR1 physical address to modeset/DRM;
                // only expose ranges inside a permanent 1:1 static BAR1 window/prefix.
                let (is_bar1, out_bar1_phys) = if bar1_allows_static_modeset_prefix(gpu_id) {
                    let (bar1_phys_base, bar1_mapped) =
                        modeset_bar1_window(node, gpu_id).unwrap_or((0, 0));
                    static_bar1_mappable(bar1_phys_base, bar1_mapped, offset, bytes)
                } else {
                    (false, 0)
                };
                *out = crate::modeset_ffi::NvRsModesetVramAlloc {
                    vram_offset: offset,
                    bar1_phys: out_bar1_phys,
                    size: bytes,
                    token: 0,
                    pte_kind: pte_kind as u8,
                    bar1_mappable: u8::from(is_bar1),
                    pad: [0; 6],
                };
                0
            }
            _ => -19, // -ENODEV
        }
    }
}

/// Acquires retained CPU `struct page **` backing for a page-backed RM sysmem or user-pages
/// handle (`Backing::System` or `Backing::UserPages`) owned by `h_client` so `kms_import_memory_fd`
/// can expose coherent CPU `mmap` access on imported fallback buffers.
///
/// # Safety
/// Caller holds `nv_rs_rmapi_lock` (acquired in strict `nv_rs_rm_api_lock` -> `nv_rs_rmapi_lock` order).
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) unsafe fn acquire_modeset_rm_sysmem_pages(
    h_client: u32,
    h_memory: u32,
    out_pages: *mut *mut core::ffi::c_void,
    out_page_count: *mut u32,
    out_size: *mut u64,
    out_cache: *mut u32,
    out_pin_token: *mut u64,
) -> i32 {
    unsafe {
        if out_pages.is_null()
            || out_page_count.is_null()
            || out_size.is_null()
            || out_cache.is_null()
            || out_pin_token.is_null()
        {
            return -22; // -EINVAL
        }
        *out_pages = ptr::null_mut();
        *out_page_count = 0;
        *out_size = 0;
        *out_cache = 0;
        *out_pin_token = 0;
        if h_client == 0 || h_memory == 0 {
            return -22; // -EINVAL
        }
        let Some(node) = live_rmapi_node_mut() else {
            return -19; // -ENODEV
        };
        let Some(obj) = node.classes.memory.find(h_client, h_memory) else {
            return -2; // -ENOENT
        };
        let bytes = obj.size;
        if bytes == 0 || (bytes & 0xfff) != 0 {
            return -22; // -EINVAL
        }
        let token = match obj.backing {
            nv_rs_core::rmapi::memory::Backing::System { pages, .. } => pages,
            nv_rs_core::rmapi::memory::Backing::UserPages {
                pages, writable, ..
            } => {
                if !writable {
                    return -95; // -EOPNOTSUPP
                }
                pages
            }
            _ => return -19, // -ENODEV
        };
        let rc = nv_rs_rmapi_os_acquire_kms_pages(
            token,
            bytes,
            out_pages,
            out_page_count,
            out_cache,
            out_pin_token,
        );
        if rc == 0 {
            *out_size = bytes;
        }
        rc
    }
}

/// Reads slot `index` of a `0x00da` `NV_SEMAPHORE_SURFACE` handle owned by modeset client
/// `h_client` directly from its retained RM sysmem backing via `read_semsurf_value`
/// (`_semsurfGetValue`, handling both 64-bit and 32-bit + `maxSubmitted` layouts).
///
/// # Safety
/// Caller holds `nv_rs_rmapi_lock` (acquired in strict `nv_rs_rm_api_lock` -> `nv_rs_rmapi_lock` order).
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) unsafe fn read_modeset_semsurf_value(
    h_client: u32,
    h_semsurf: u32,
    index: u64,
    out_value: &mut u64,
) -> i32 {
    unsafe {
        *out_value = 0;
        if h_client == 0 || h_semsurf == 0 {
            return -22; // -EINVAL
        }
        let Some(node) = live_rmapi_node_mut() else {
            return -19; // -ENODEV
        };
        if node.server.client_owner(h_client)
            != Some(nv_rs_core::rmapi::server::KERNEL_MODESET_OWNER)
        {
            return -1; // -EPERM
        }
        let Some(entry) = node.classes.find(h_client, h_semsurf) else {
            return -2; // -ENOENT
        };
        if entry.kind != nv_rs_core::rmapi::gpu::Kind::SemaphoreSurface {
            return -22; // -EINVAL
        }
        let Some(rec) = node.classes.find_semsurf(entry.instance) else {
            return -2; // -ENOENT
        };
        let Some(slot_count) = node.classes.semsurf_slot_count(&rec) else {
            return -2; // -ENOENT
        };
        if index >= slot_count {
            return -22; // -EINVAL
        }
        match node.classes.read_semsurf_value(&rec, index, &mut KernelOs) {
            Ok(v) => {
                *out_value = v;
                0
            }
            Err(st) if st == nv_rs_core::rmapi::status::BUSY_RETRY => -11, // -EAGAIN
            Err(_) => -5,                                                  // -EIO
        }
    }
}

/// Resolves the CPU-accessible BAR1 physical address for `[vram_offset, vram_offset + size)`
/// on `gpu_id`, returning `0` on success, `-19` (`-ENODEV`) if `gpu_id` is unknown,
/// `-22` (`-EINVAL`) on invalid range, or `-34` (`-ERANGE`) if outside the BAR1 window.
///
/// # Safety
/// Caller holds `nv_rs_rmapi_lock` (acquired in strict `nv_rs_rm_api_lock` -> `nv_rs_rmapi_lock` order).
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) unsafe fn modeset_vram_bar1_info(
    gpu_id: u32,
    vram_offset: u64,
    size: u64,
    out_bar1_phys: &mut u64,
) -> i32 {
    unsafe {
        *out_bar1_phys = 0;
        if size == 0 {
            return EINVAL;
        }
        let Some(end) = vram_offset.checked_add(size) else {
            return EINVAL;
        };
        let Some(node) = live_rmapi_node_mut() else {
            return -19; // -ENODEV
        };
        if !bar1_allows_static_modeset_prefix(gpu_id) {
            return -34; // -ERANGE (unrefcounted dynamic BAR1 addresses are never exposed)
        }
        let Some((bar1_phys_base, bar1_mapped)) = modeset_bar1_window(node, gpu_id) else {
            return -19; // -ENODEV
        };
        if bar1_phys_base == 0 || bar1_mapped == 0 || end > bar1_mapped {
            return -34; // -ERANGE
        }
        *out_bar1_phys = bar1_phys_base.saturating_add(vram_offset);
        0
    }
}

/// Reserves a revocable contiguous dynamic BAR1 aperture window for `[vram_offset, vram_offset + size)`
/// on a dynamic-BAR1 GPU (e.g. 256 MiB BAR1 Quadro GV100) for `nvidia_rs_modeset.ko` / `nvidia_rs_drm.ko`.
/// Returns `0` with `(*out_bar1_phys, *out_cookie)` on success, `-95` (`-EOPNOTSUPP`) when dynamic
/// BAR1 is not active on `gpu_id`, `-19` (`-ENODEV`) if the runtime/PM window is not live, or
/// `-12`/`-22` on allocation/range failure.
///
/// # Safety
/// Caller holds `nv_rs_rmapi_lock` (acquired in strict `nv_rs_rm_api_lock` -> `nv_rs_rmapi_lock` order).
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) unsafe fn modeset_bar1_map(
    gpu_id: u32,
    vram_offset: u64,
    size: u64,
    out_bar1_phys: &mut u64,
    out_cookie: &mut u64,
) -> i32 {
    *out_bar1_phys = 0;
    *out_cookie = 0;
    if size == 0 || vram_offset.checked_add(size).is_none() {
        return EINVAL;
    }
    unsafe {
        let Some(node) = live_rmapi_node_ref() else {
            return -19; // -ENODEV
        };
        if !bar1_dynamic_active(gpu_id) {
            return -95; // -EOPNOTSUPP
        }
        if !nv_rs_rmapi_dyn_bar1_is_live(gpu_id) {
            return -19; // -ENODEV
        }
        let Some(bar1_base_phys) = node.gpus.bar1_phys(gpu_id) else {
            return -19; // -ENODEV
        };
        let mut extents = crate::kernel_vec::AutoKernelVec::new();
        let cookie =
            match bar1_dynamic_map(gpu_id, &[(vram_offset, size)], false, false, &mut extents.0) {
                Ok(c) => c,
                Err(st) if st == nv_rs_core::rmapi::status::INVALID_ARGUMENT => return EINVAL,
                Err(_) => return -12, // -ENOMEM
            };
        let slice = extents.0.as_slice();
        if slice.len() != 1 || cookie == 0 {
            bar1_dynamic_unmap(gpu_id, cookie);
            return -12; // -ENOMEM
        }
        let Some(phys) = bar1_base_phys.checked_add(slice[0].base) else {
            bar1_dynamic_unmap(gpu_id, cookie);
            return EINVAL;
        };
        *out_bar1_phys = phys;
        *out_cookie = cookie;
        0
    }
}

/// Releases a dynamic BAR1 cookie previously obtained from [`modeset_bar1_map`].
///
/// # Safety
/// Caller holds `nv_rs_rmapi_lock` (acquired in strict `nv_rs_rm_api_lock` -> `nv_rs_rmapi_lock` order).
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) unsafe fn modeset_bar1_unmap(gpu_id: u32, cookie: u64) {
    if cookie == 0 {
        return;
    }
    bar1_dynamic_unmap(gpu_id, cookie);
}

/// Looks up the `gpu_id` associated with an RM object `(client, handle)` under `nv_rs_rmapi_lock`.
#[inline(never)]
pub(crate) unsafe fn query_object_gpu_id(client: u32, handle: u32) -> Option<u32> {
    let node = unsafe { live_rmapi_node_ref() }?;
    node.classes.find(client, handle).map(|e| e.gpu_id)
}

/// Reserves `(client, handle)` of `class` under `parent` in the RM namespace for an object that
/// `modeset_ffi` implements itself (`NV9010_VBLANK_CALLBACK`), with the server's handle, parent and
/// ownership checks, so generic allocations, duplications and frees see it and a free of its parent
/// or client removes it. Returns the GPU the object belongs to. Caller holds `nv_rs_rmapi_lock`.
pub(crate) unsafe fn reserve_modeset_object(
    client: u32,
    parent: u32,
    handle: u32,
    class: u32,
) -> Result<u32, u32> {
    #[cfg(not(nv_rs_edu_guest))]
    let node = unsafe { RMAPI_NODE_PTR };
    #[cfg(nv_rs_edu_guest)]
    let node: *mut Node = ptr::null_mut();
    if !valid(node) {
        return Err(nv_rs_core::rmapi::status::NOT_SUPPORTED.0);
    }
    let node = unsafe { &mut *node };
    let caller = Caller {
        owner: nv_rs_core::rmapi::server::KERNEL_MODESET_OWNER,
        pid: 0,
        admin: true,
        gpu_access: u32::MAX,
        pinned: false,
    };
    // `reserve_cpu_object` also refuses an object the gsp_bringup path allocated: it is in `classes`
    // (`on_gsp_legacy_object_alloc`) but not in `Server`.
    let st = node.reserve_cpu_object(&caller, client, parent, handle, class);
    if st != nv_rs_core::rmapi::status::OK {
        return Err(st.0);
    }
    Ok(node.classes.find(client, handle).map_or(0, |e| e.gpu_id))
}

/// Refuses, before a gsp_bringup GPU forwards it to GSP-RM, an allocation or duplicate whose new handle is a
/// [`reserve_modeset_object`] reservation (`NV9010_VBLANK_CALLBACK`) of the same client
/// (`ControlNode::refuse_forward_onto_reservation`).
#[cfg(not(nv_rs_edu_guest))]
fn refuse_modeset_reserved_handle(node: &Node, escape: u32, top: &mut [u8]) -> bool {
    node.refuse_forward_onto_reservation(escape, top, 0x9010)
}

#[cfg(not(nv_rs_edu_guest))]
fn refuse_gsp_userpages_map_dma(node: &Node, owner: u64, escape: u32, top: &mut [u8]) -> bool {
    if escape != 0x57 || top.len() < 60 {
        return false;
    }
    let h_client = nv_rs_core::le::idx::u32(top, 0);
    let h_mem = nv_rs_core::le::idx::u32(top, 12);
    if let Some(m) = node.classes.memory.find(h_client, h_mem) {
        if node.server.client_owner(h_client) == Some(owner)
            && matches!(
                m.backing,
                nv_rs_core::rmapi::memory::Backing::UserPages { .. }
            )
            && crate::gsp_bringup::has_session_for(m.gpu)
        {
            nv_rs_core::le::idx::put_u32(top, 0x38, 0x56);
            return true;
        }
    }
    false
}

#[cfg(not(nv_rs_edu_guest))]
fn is_local_userpages_mem_free(node: &Node, escape: u32, top: &[u8]) -> bool {
    escape == 0x29
        && top.len() >= 12
        && node
            .classes
            .memory
            .find(
                nv_rs_core::le::idx::u32(top, 0),
                nv_rs_core::le::idx::u32(top, 8),
            )
            .is_some_and(|m| {
                matches!(
                    m.backing,
                    nv_rs_core::rmapi::memory::Backing::UserPages { .. }
                )
            })
}

/// Frees a [`reserve_modeset_object`] reservation from the RM namespace (no GSP-RM side).
/// Caller holds `nv_rs_rmapi_lock`.
pub(crate) unsafe fn release_modeset_object(client: u32, handle: u32) -> u32 {
    #[cfg(not(nv_rs_edu_guest))]
    let node = unsafe { RMAPI_NODE_PTR };
    #[cfg(nv_rs_edu_guest)]
    let node: *mut Node = ptr::null_mut();
    if !valid(node) {
        return nv_rs_core::rmapi::status::NOT_SUPPORTED.0;
    }
    let node = unsafe { &mut *node };
    // A leaf free: nothing can be allocated beneath the reservation (`server::is_childless_class`), so no event
    // cancellation, which would wait for a running callback, happens under the RM locks the caller holds.
    node.free_placeholder(
        nv_rs_core::rmapi::server::KERNEL_MODESET_OWNER,
        client,
        handle,
    )
    .0
}

/// Writes the ancestors of `(client, handle)` below the client root into `out`, parent first; the rest stays 0.
/// Caller holds `nv_rs_rmapi_lock`.
pub(crate) unsafe fn object_ancestors(client: u32, handle: u32, out: &mut [u32]) {
    #[cfg(not(nv_rs_edu_guest))]
    let node = unsafe { RMAPI_NODE_PTR };
    #[cfg(nv_rs_edu_guest)]
    let node: *mut Node = ptr::null_mut();
    if !valid(node) {
        return;
    }
    let node = unsafe { &*node };
    let mut current = handle;
    for slot in out.iter_mut() {
        let Some(parent) = node.server.object(client, current).map(|o| o.parent) else {
            return;
        };
        if parent == 0 || parent == client {
            return;
        }
        *slot = parent;
        current = parent;
    }
}

/// Whether `(client, handle)` is still an object in the RM namespace. Caller holds `nv_rs_rmapi_lock`.
pub(crate) unsafe fn object_exists(client: u32, handle: u32) -> bool {
    #[cfg(not(nv_rs_edu_guest))]
    let node = unsafe { RMAPI_NODE_PTR };
    #[cfg(nv_rs_edu_guest)]
    let node: *mut Node = ptr::null_mut();
    if !valid(node) {
        return false;
    }
    let node = unsafe { &*node };
    node.server.object(client, handle).is_some()
}

/// Invalidates the C fast non-stall snapshot before an RMAPI operation or teardown that may
/// mutate event registrations, action masks, or async waiters, and re-syncs it on every return
/// path while the caller still holds `nv_rs_rmapi_lock`.
#[cfg(not(nv_rs_edu_guest))]
struct FastNonstallSyncGuard(*const Node);

#[cfg(not(nv_rs_edu_guest))]
impl FastNonstallSyncGuard {
    #[inline]
    fn enter(node: *const Node, escape: u32, top: &[u8]) -> Self {
        if nv_rs_core::rmapi::event::fast_nonstall_may_mutate(escape, top) {
            crate::gsp_route::invalidate_fast_nonstall_table();
        }
        Self(node)
    }

    #[inline]
    fn enter_invalidated(node: *const Node) -> Self {
        crate::gsp_route::invalidate_fast_nonstall_table();
        Self(node)
    }
}

#[cfg(not(nv_rs_edu_guest))]
impl Drop for FastNonstallSyncGuard {
    fn drop(&mut self) {
        unsafe { crate::gsp_route::sync_fast_nonstall_table(&*self.0) };
    }
}

/// The escape, block length, control-node flag and parameter block of a kernel-client RM op
/// (`ops_cmd`: op number at +0, the NVOS block or, for NVOS32, a pointer to it at +8; see
/// [`execute_kernel_rmapi_op`]). `None` for an op this table does not route or a null NVOS32 pointer.
unsafe fn kernel_op_block(ops_cmd: *mut core::ffi::c_void) -> Option<(u32, usize, bool, *mut u8)> {
    unsafe {
        let (escape, top_len, control_node, is_ptr) = match *(ops_cmd as *const u32) {
            0x00 => (0x29u32, 0x10usize, true, false), // NVOS00 -> NV_ESC_RM_FREE
            0x02 => (0x27u32, 0x38usize, false, false), // NVOS02 -> NV_ESC_RM_ALLOC_MEMORY
            0x15 => (0x2bu32, 0x30usize, true, false), // NVOS64 -> NV_ESC_RM_ALLOC
            0x20 => (0x4au32, 0xb8usize, true, true),  // NVOS32* -> NV_ESC_RM_VID_HEAP_CONTROL
            0x21 => (0x4eu32, 0x38usize, true, false), // NVOS33 -> NV_ESC_RM_MAP_MEMORY
            0x22 => (0x4fu32, 0x20usize, true, false), // NVOS34 -> NV_ESC_RM_UNMAP_MEMORY
            0x27 => (0x54u32, 0x38usize, true, false), // NVOS39 -> NV_ESC_RM_ALLOC_CONTEXT_DMA2
            0x2e => (0x57u32, 0x40usize, true, false), // NVOS46 -> NV_ESC_RM_MAP_MEMORY_DMA
            0x2f => (0x58u32, 0x30usize, true, false), // NVOS47 -> NV_ESC_RM_UNMAP_MEMORY_DMA
            0x31 => (0x59u32, 0x10usize, true, false), // NVOS49 -> NV_ESC_RM_BIND_CONTEXT_DMA
            0x36 => (0x2au32, 0x20usize, true, false), // NVOS54 -> NV_ESC_RM_CONTROL
            0x37 => (0x34u32, 0x1cusize, true, false), // NVOS55 -> NV_ESC_RM_DUP_OBJECT
            0x3e => (0x35u32, 0x18usize, true, false), // NVOS57 -> NV_ESC_RM_SHARE
            _ => return None,
        };
        let top_ptr = if is_ptr {
            *((ops_cmd as *const u8).add(8) as *const u64) as *mut u8
        } else {
            (ops_cmd as *mut u8).add(8)
        };
        (!top_ptr.is_null()).then_some((escape, top_len, control_node, top_ptr))
    }
}

/// NVOS61 (`Nv04AddVblankCallbackKernel`) is handled in `modeset_ffi`, not by
/// [`kernel_op_block`]. Layout: `ops_cmd + 8`, 0x38 bytes, status at +0x34
/// (`NVOS61_PARAMETERS` in ogkm-620.85.02 `nvos.h`).
const NVOS61_OP: u32 = 0x3d;
const NVOS61_LEN: usize = 0x38;
const NVOS61_STATUS: usize = 0x34;

/// Whether `status` is a failure of the kernel-client op, not success or an answer its caller expects.
fn kernel_status_is_failure(escape: u32, id: u32, status: u32) -> bool {
    match (escape, id, status) {
        (_, _, 0) => false,
        // NV_SEMAPHORE_SURFACE_CTRL_CMD_REGISTER_WAITER on a value already reached
        // (NV_ERR_ALREADY_SIGNALLED); the caller then signals at once.
        (0x2a, 0x00da_0003, 0x7b) => false,
        // NV_ESC_RM_FREE of an object that is already gone (NV_ERR_OBJECT_NOT_FOUND). Stock answers NV_OK
        // (RS_COMPATABILITY_MODE in serverFreeResourceTreeLockAndFindResource, ogkm-620.85.02 rs_server.c).
        (0x29, _, 0x57) => false,
        _ => true,
    }
}

fn note_failed_kernel_status(escape: u32, id: u32, status: u32) {
    if !kernel_status_is_failure(escape, id, status) {
        return;
    }
    #[cfg(not(nv_rs_edu_guest))]
    unsafe {
        // SAFETY: C reporter; arguments are plain status words copied from the kernel op block.
        nv_rs_rmapi_note_kernel_status(escape, id, status);
    }
    #[cfg(nv_rs_edu_guest)]
    let _ = (escape, id, status);
}

/// Reports a failed kernel-client RM op (nvkms, nvidia_rs_modeset) once per kind: their callers
/// often take a fallback without saying so, which can hide an op that always fails.
pub(crate) unsafe fn note_kernel_op_status(ops_cmd: *mut core::ffi::c_void) {
    unsafe {
        // NVOS61 stays out of generic RM execution (`kernel_op_block` / `execute_kernel_rmapi_op`).
        // SAFETY: caller checked `ops_cmd` is non-null; the first word is the NVOS opcode.
        if *(ops_cmd as *const u32) == NVOS61_OP {
            // SAFETY: `modeset_op` wrote the NVOS61 block at +8 before this reporter runs.
            let top = slice::from_raw_parts((ops_cmd as *const u8).add(8), NVOS61_LEN);
            note_failed_kernel_status(NVOS61_OP, 0, nv_rs_core::le::idx::u32(top, NVOS61_STATUS));
            return;
        }
        let Some((escape, top_len, _, top_ptr)) = kernel_op_block(ops_cmd) else {
            return;
        };
        let top = slice::from_raw_parts(top_ptr, top_len);
        let Some(off) = nv_rs_core::rmapi::node::status_offset(escape, top_len) else {
            return;
        };
        let status = nv_rs_core::le::idx::u32(top, off);
        // The class of an RM_ALLOC, the command of an RM_CONTROL.
        let id = match escape {
            0x2b => nv_rs_core::le::idx::u32(top, 12),
            0x2a => nv_rs_core::le::idx::u32(top, 8),
            _ => 0,
        };
        note_failed_kernel_status(escape, id, status);
    }
}

/// Executes a kernel-mode `rm_kernel_rmapi_op` command from `nvidia_rs_modeset.ko`
/// against the live `ControlNode` and GSP-RM (caller holds `nv_rs_rmapi_lock`).
///
/// `ops_cmd` layout verified against 580.178.04 `nv-kernel.o_binary` `rm_kernel_rmapi_op` (`0x115430`):
/// - `+0x00`: `u32` NVOS opcode:
///   - `0x00` = NVOS00 (`RM_FREE`, `0x10` B inline at `+8`)
///   - `0x02` = NVOS02 (`RM_ALLOC_MEMORY`, `0x38` B inline at `+8`, device-node semantics)
///   - `0x15` = NVOS64 (`RM_ALLOC` / `Nv04AllocWithAccessKernel`, `0x30` B inline at `+8`, `status` at `+0x28`)
///   - `0x20` = NVOS32 (`RM_VID_HEAP_CONTROL`, **pointer** at `+8` to `0xb8` B `NVOS32_PARAMETERS`)
///   - `0x21` = NVOS33 (`RM_MAP_MEMORY`, `0x38` B inline at `+8`)
///   - `0x22` = NVOS34 (`RM_UNMAP_MEMORY`, `0x20` B inline at `+8`)
///   - `0x27` = NVOS39 (`RM_ALLOC_CONTEXT_DMA2`, `0x38` B inline at `+8`)
///   - `0x2e` = NVOS46 (`RM_MAP_MEMORY_DMA`, `0x40` B inline at `+8`)
///   - `0x2f` = NVOS47 (`RM_UNMAP_MEMORY_DMA`, `0x30` B inline at `+8`)
///   - `0x31` = NVOS49 (`RM_BIND_CONTEXT_DMA`, `0x10` B inline at `+8`)
///   - `0x36` = NVOS54 (`RM_CONTROL`, `0x20` B inline at `+8`)
///   - `0x37` = NVOS55 (`RM_DUP_OBJECT`, `0x1c` B inline at `+8`)
///   - `0x3d` = NVOS61 (`AddVblankCallback`, handled in `modeset_ffi::nv_rs_modeset_op`)
///   - `0x3e` = NVOS57 (`RM_SHARE`, `0x18` B inline at `+8`)
#[inline(never)]
pub(crate) unsafe fn execute_kernel_rmapi_op(ops_cmd: *mut core::ffi::c_void) {
    #[cfg(nv_rs_edu_guest)]
    {
        let _ = ops_cmd;
    }
    // SAFETY: the caller holds the RM API lock and the node lock, and `ops_cmd` is null or a whole kernel operation
    // block.
    #[cfg(not(nv_rs_edu_guest))]
    // SAFETY: Caller passes a valid kernel RM API ops command buffer pointer (`ops_cmd`) and
    // `RMAPI_NODE_PTR` is checked for null/alignment before dereference.
    unsafe {
        if ops_cmd.is_null() {
            return;
        }
        let node = RMAPI_NODE_PTR;
        if !valid(node) {
            return;
        }
        let Some((escape, top_len, control_node, top_ptr)) = kernel_op_block(ops_cmd) else {
            return;
        };
        let top = slice::from_raw_parts_mut(top_ptr, top_len);
        const MODESET_OWNER: u64 = nv_rs_core::rmapi::server::KERNEL_MODESET_OWNER;
        // When modeset duplicates an object on behalf of a userspace ioctl requester
        // (e.g. DRM SEMSURF_FENCE_CTX_CREATE), enforce the requesting process's RM
        // share policy before elevating to MODESET_OWNER. Also refuse unprivileged
        // duplication of any `0x00da` semaphore surface alias owned by MODESET_OWNER
        // itself so a caller cannot bypass requester checks by naming modeset's own
        // `dev->h_client` and duplicated alias handle. Because the DRM import ABI
        // carries only numeric `(rm_client, rm_object)` handles with no `/dev/nvidiactl`
        // file descriptor, authorization intentionally relies on `Server::may_dup_from`
        // (same TGID, CAP_SYS_ADMIN, or explicit `NV_ESC_RM_SHARE`).
        #[cfg(not(nv_rs_edu_guest))]
        if escape == 0x34 && top.len() >= 0x1c {
            let h_client_src = nv_rs_core::le::idx::u32(top, 0x0c);
            let h_object_src = nv_rs_core::le::idx::u32(top, 0x10);
            let src_is_modeset = (&*node).server.client_owner(h_client_src) == Some(MODESET_OWNER);
            let src_is_semsurf = (&*node)
                .server
                .object(h_client_src, h_object_src)
                .is_some_and(|obj| obj.class == nv_rs_core::rmapi::gpu::CLASS_SEMAPHORE_SURFACE);
            if !src_is_modeset || src_is_semsurf {
                let user_caller = Caller {
                    owner: u64::MAX,
                    pid: nv_rs_current_tgid(),
                    admin: nv_rs_os_capable_admin(),
                    gpu_access: 0,
                    pinned: false,
                };
                // The destination is modeset's own client (`hClient` +0), never the requester's: a CLIENT
                // policy naming it speaks for modeset, not for the process on whose behalf modeset duplicates,
                // so no destination client is passed and only the requester's own rights count.
                if src_is_modeset
                    || !(&*node)
                        .server
                        .may_dup_from(&user_caller, 0, h_client_src, h_object_src)
                {
                    nv_rs_core::le::idx::put_u32(
                        top,
                        0x18,
                        nv_rs_core::rmapi::status::INSUFFICIENT_PERMISSIONS.0,
                    );
                    return;
                }
            }
        }
        let call = Call {
            caller: Caller {
                owner: MODESET_OWNER,
                pid: 0,
                admin: true,
                gpu_access: u32::MAX,
                pinned: false,
            },
            escape,
            control_node,
        };
        if escape == nv_rs_core::rmapi::escape::RM_FREE {
            let (client, object) = (nv_rs_core::le::idx::u32(top, 0), nv_rs_core::le::idx::u32(top, 8));
            crate::gsp_route::drop_semsurf_callbacks(&mut *node, client, object);
        }
        #[cfg(not(nv_rs_edu_guest))]
        let _fast_sync_guard = FastNonstallSyncGuard::enter(node as *const Node, escape, top);
        let (params_ptr, params_len) = match (&mut *node).prepare(&call, top) {
            Step::Finish(_) => return,
            Step::Copy { address, len } => (address as *mut u8, len),
        };
        let params = if !params_ptr.is_null() && params_len != 0 {
            slice::from_raw_parts_mut(params_ptr, params_len)
        } else {
            &mut []
        };
        let nested = match Node::nested_plan(top, params) {
            Some(plan) if plan.input != 0 && plan.len != 0 => {
                slice::from_raw_parts_mut(plan.input as *mut u8, plan.len)
            }
            _ => &mut [],
        };
        #[cfg(not(nv_rs_edu_guest))]
        {
            if crate::ga10x::any_active()
                || crate::gsp_route::host_event_trigger_control(escape, top)
            {
                if crate::gsp_route::pre(
                    &mut *node,
                    &mut *ptr::addr_of_mut!(LIVE_ENGINES),
                    MODESET_OWNER,
                    control_node,
                    escape,
                    top,
                    params,
                    nested,
                )
                .is_some()
                {
                    return;
                }
            }
            if refuse_gsp_userpages_map_dma(&*node, MODESET_OWNER, escape, top) {
                return;
            }
            let local_mem_free = is_local_userpages_mem_free(&*node, escape, top);
            let host_watchdog_ctrl = escape == 0x2a
                && top.len() >= 12
                && crate::gsp_route::is_host_watchdog_control(nv_rs_core::le::idx::u32(top, 8));
            if !local_mem_free
                && !host_watchdog_ctrl
                && crate::gsp_bringup::any_active_session()
                && matches!(escape, 0x29 | 0x2a | 0x2b | 0x34 | 0x57)
            {
                if let Some(target_gpu) = (&*node).escape_target_gpu_id(escape, top, params) {
                    if crate::gsp_bringup::has_session_for(target_gpu)
                        && refuse_modeset_reserved_handle(&*node, escape, top)
                    {
                        return;
                    }
                    if crate::gsp_bringup::has_session_for(target_gpu)
                        && crate::gsp_bringup::forward_escape(target_gpu, escape, top, params)
                            .is_some()
                    {
                        if escape == 0x29 {
                            crate::gsp_route::post_forwarded_free(target_gpu, top);
                        }
                        return;
                    }
                }
            }
        }
        let mut pending = UserWrites::default();
        let _ver_guard = if serves_negotiated_version_escape(escape, top) {
            Some(VersionLockGuard::acquire())
        } else {
            None
        };
        #[cfg(not(nv_rs_edu_guest))]
        let prev_locked_gpc_range = snapshot_e0af_locked_range(&*node, escape, top, params);
        #[cfg(not(nv_rs_edu_guest))]
        let value = (&mut *node).execute_full_kernel(
            &mut KernelOs,
            &mut *ptr::addr_of_mut!(LIVE_ENGINES),
            &call,
            top,
            params,
            nested,
            &mut pending,
        );
        #[cfg(nv_rs_edu_guest)]
        let value = (&mut *node).execute_full_kernel(
            &mut KernelOs,
            &mut nv_rs_core::rmapi::channel::NoEngine,
            &call,
            top,
            params,
            nested,
            &mut pending,
        );
        #[cfg(not(nv_rs_edu_guest))]
        if crate::ga10x::any_active() {
            crate::gsp_route::post(
                &mut *node,
                &mut KernelOs,
                &mut *ptr::addr_of_mut!(LIVE_ENGINES),
                escape,
                top,
                params,
                MODESET_OWNER,
                value,
            );
            // RUSD's CPU-RM sections as the escape left the memory
            crate::gsp_route::rusd_mem_refresh(&mut *node);
        }
        #[cfg(not(nv_rs_edu_guest))]
        publish_e0af_locked_range(
            &mut *node,
            escape,
            top,
            params,
            value,
            prev_locked_gpc_range,
        );
        #[cfg(nv_rs_edu_guest)]
        let _ = value;
        for (index, write) in pending.writes[..pending.count].iter().enumerate() {
            let text = pending.text(index);
            let dst = write.address as *mut u8;
            let src = text.as_ptr();
            let len = text.len();
            if !dst.is_null() && len != 0 && (dst as usize) != (src as usize) {
                let mut i = 0;
                while i < len {
                    ptr::write_volatile(dst.add(i), *src.add(i));
                    i += 1;
                }
            }
        }
    }
}

/// Runs the escape and returns the ioctl result. `writes` receives up to three buffers to
/// copy to user memory and `write_count` their number. An RM_ALLOC may give the node mutex to
/// others while it waits ([`with_unlocked_scrub_wait`]), and so may a video heap request ([`evict_mapped`]); it returns
/// with the mutex held.
///
/// # Safety
/// As for `nv_rs_rmapi_prepare`; `params` holds the `params_length` bytes that call asked
/// for; `nested` holds `nested_length` bytes when `nv_rs_rmapi_nested_plan` returned 1;
/// `writes` has room for three entries. A non-null `os_desc` points to the ioctl's
/// exclusively borrowed pin slot.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rmapi_execute(
    node: *mut Node,
    owner: u64,
    file_owner: u64,
    admin: bool,
    control_node: bool,
    gpu_access: u32,
    escape: u32,
    top: *mut u8,
    top_length: usize,
    params: *mut u8,
    params_length: usize,
    nested: *mut u8,
    nested_length: usize,
    writes: *mut RmapiWrite,
    write_count: *mut u32,
    os_desc: *mut OsDescPin,
    build_major: *mut u32,
) -> i32 {
    // SAFETY: The caller holds the node mutex and supplies live kernel buffers as documented.
    unsafe {
        let run = || {
            execute(
                node, owner, file_owner, admin, control_node, gpu_access, escape, top, top_length, params, params_length, nested, nested_length, writes, write_count, os_desc, build_major,
            )
        };
        #[cfg(not(nv_rs_edu_guest))]
        if matches!(escape, 0x2a | 0x2b | 0x4a) && nv_rs_rmapi_evict_mapped_enabled() {
            if escape != 0x2a {
                let evict = |short, most| evict_mapped(short, most);
                return with_mapped_eviction(node, (top, top_length), (params, params_length), run, evict);
            }
            let result = run();
            if result == 0 {
                note_context_ready(node, (top, top_length), (params, params_length));
            }
            return result;
        }
        #[cfg(not(nv_rs_edu_guest))]
        if escape == nv_rs_core::rmapi::escape::RM_ALLOC && !nv_rs_rmapi_gtt_evict_enabled() {
            return with_unlocked_scrub_wait(node, (top, top_length), run, crate::gsp_route::scrub_wait_over);
        }
        run()
    }
}

/// `run` for an RM_ALLOC. While video memory that it needs is still being zeroed, the node's lock is free for others;
/// what `waiter` returns for the GPU and the scrub says when that is over. Then it runs again with its original
/// arguments: until it has its memory, the constructor of class 0x40 changes neither its parameters nor an object. Not
/// with `gtt_evict`: each run may move one more object of another program away. Stock holds its API lock for writing
/// during this wait (stock divergence SD-278).
///
/// # Safety
/// As [`nv_rs_rmapi_execute`]. The caller holds the node's lock once, no other lock and no reference into the node.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
unsafe fn with_unlocked_scrub_wait<Over: Fn() -> bool>(
    node: *mut Node,
    top: (*mut u8, usize),
    run: impl Fn() -> i32,
    waiter: impl Fn(u32, u32) -> Over,
) -> i32 {
    use crate::ga10x_gsp::{now_ns, poll_pausing, sleep_us};
    use crate::ga10x_scrub::SCRUB_TIMEOUT_US;
    use nv_rs_core::le::idx::{copy, u32 as word};
    use nv_rs_core::rmapi::{gpu::ScrubWait, memory::CLASS_VIDEO};
    let mut saved = [0u8; 48];
    unsafe {
        if !valid(node) || top.0.is_null() || !(16..=saved.len()).contains(&top.1) {
            return run();
        }
        copy(&mut saved[..top.1], block(top.0, top.1));
        if word(&saved, 12) != CLASS_VIDEO {
            return run();
        }
        let parent = |node: *mut Node| (*node).server.resource_instance_id(word(&saved, 0), word(&saved, 4));
        let mut first_wait = None;
        loop {
            // Others may take the memory between two runs. A run that starts this long after the first wait began
            // waits under the lock instead, and the memory is its own.
            if first_wait.is_none_or(|at| now_ns().saturating_sub(at) < SCRUB_TIMEOUT_US * 1000) {
                (*node).classes.scrub_wait = ScrubWait::Outside;
            }
            let result = run();
            let ScrubWait::Owed { gpu, seq } = mem::take(&mut (*node).classes.scrub_wait) else {
                return result;
            };
            first_wait.get_or_insert_with(now_ns);
            let checked = parent(node);
            // The lock is retaken without a look at signals: this call never failed with EINTR here. A short wait
            // keeps it, as `poll_sleep` does.
            let ended = poll_pausing(SCRUB_TIMEOUT_US, waiter(gpu, seq), || {
                nv_rs_rmapi_node_unlock();
                sleep_us(20);
                nv_rs_rmapi_node_lock();
            });
            if !ended {
                // The status is that of a wait that failed.
                return result;
            }
            let reply = block(top.0, top.1);
            // A client that was freed took the parent with it: a new one with its handle keeps its own numbers.
            if word(&saved, 8) == 0 && parent(node) == checked {
                (*node).server.take_back_handle(word(&saved, 0), word(reply, 8));
            }
            copy(reply, &saved[..top.1]);
        }
    }
}

/// After a control: when it was the one that ends libcuda's context creation, everything the client has is libcuda's.
///
/// # Safety
/// As [`nv_rs_rmapi_execute`], after it.
#[cfg(not(nv_rs_edu_guest))]
unsafe fn note_context_ready(node: *mut Node, top: (*mut u8, usize), params: (*mut u8, usize)) {
    use nv_rs_core::le::idx::u32 as word;
    if !valid(node) || top.0.is_null() || top.1 < 32 || params.0.is_null() || params.1 == 0 {
        return;
    }
    let (node, top) = unsafe { (&mut *node, &*block(top.0, top.1)) };
    let enables = unsafe { *params.0 } != 0;
    if word(top, 8) == nv_rs_core::rmapi::gpu::CMD_PERF_SET_CUDA_LIMIT && word(top, 28) == 0 && enables {
        let client = word(top, 0);
        node.server.context_ready(client, node.classes.memory.last_handle(client));
    }
}

/// `run` for a request that may allocate video memory. While it finds no room, moves mapped memory of other programs
/// away and runs it again with its original arguments; only the last run, after nothing more moved, may spill to system
/// memory. More than one round: the free memory can be enough and still be in the wrong pieces.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
unsafe fn with_mapped_eviction(
    node: *mut Node,
    top: (*mut u8, usize),
    params: (*mut u8, usize),
    run: impl Fn() -> i32,
    mut evict: impl FnMut(nv_rs_core::rmapi::gpu::Shortfall, (u32, u64)) -> (u32, u64),
) -> i32 {
    use nv_rs_core::le::idx::copy;
    // Of this call, not of the driver: `evict` lets other requests in.
    let mut saved = crate::kernel_vec::AutoKernelVec::<u8>::new();
    unsafe {
        // The largest top block is NVOS32's; class 0x40's parameters are `memory::PARAMS`.
        if !valid(node) || top.1 > 0xb8 || params.1 > 256 || !saved.0.reserve(top.1 + params.1) {
            return run();
        }
        if (top.0.is_null() && top.1 != 0) || (params.0.is_null() && params.1 != 0) {
            return run();
        }
        for &byte in block(top.0, top.1).iter().chain(block(params.0, params.1).iter()) {
            saved.0.push(byte);
        }
        let (saved_top, saved_params) = saved.0.as_slice().split_at(top.1);
        // A request that never fits, whatever moves, moves no more than it asks for.
        let (mut moves, mut freed) = (0, 0u64);
        loop {
            (*node).classes.shortfall = None;
            (*node).classes.hold_spill = true;
            let result = run();
            (*node).classes.hold_spill = false;
            let Some(short) = (*node).classes.shortfall.take() else {
                return result;
            };
            let before = moves;
            if moves < MAPPED_MOVES_MAX && freed < short.bytes {
                let (more, bytes) = evict(short, (MAPPED_MOVES_MAX - moves, short.bytes - freed));
                (moves, freed) = (moves + more, freed.saturating_add(bytes));
            }
            copy(block(top.0, top.1), saved_top);
            copy(block(params.0, params.1), saved_params);
            if moves == before {
                return run();
            }
        }
    }
}

/// Moves mapped memory of other programs to system pages, the oldest first, until `short.bytes` are free, nothing is left
/// to move, or after `most` objects or bytes, which the last object may exceed. At least one moves: the free memory can
/// lie in the wrong pieces. The objects and bytes moved (stock divergence SD-243).
///
/// The system pages for each object are got without the locks. What moves is chosen again after that. One call at a time
/// does this: two would get pages for the same object.
///
/// # Safety
/// The caller holds `nv_rs_rmapi_node_lock` once, no other lock and no reference into the node.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
unsafe fn evict_mapped(short: nv_rs_core::rmapi::gpu::Shortfall, most: (u32, u64)) -> (u32, u64) {
    /// Under the node's lock.
    static mut MOVING: bool = false;
    let (mut moves, mut freed) = (0, 0u64);
    if short.bytes > MAPPED_MOVE_MAX {
        return (0, 0);
    }
    unsafe {
        while MOVING {
            nv_rs_rmapi_node_unlock();
            crate::ga10x_gsp::sleep_us(500);
            nv_rs_rmapi_node_lock();
        }
        MOVING = true;
        let generation =
            || crate::ga10x::get(short.gpu).and_then(|g| crate::gpu_registry::generation_for_pci(g.pci));
        let mut at_first = None;
        let mut next = |moves| {
            with_uvm_lock(|| {
                crate::uvm_node::with_space_of_pins(short.gpu, |locate| next_to_move(short, (moves, &mut at_first), locate))
            })
        };
        let mut again = true;
        while moves < most.0 && freed < most.1 {
            let Some(size) = next(moves) else {
                break;
            };
            let Some(device) = generation() else {
                break;
            };
            nv_rs_rmapi_node_unlock();
            let pages = MovePages::get(&mut KernelOs, short.gpu, size);
            nv_rs_rmapi_node_lock();
            let Ok(pages) = pages else {
                break;
            };
            let (bytes, left) = if generation() == Some(device) && next(moves).is_some() {
                swap_move_pages(Some(pages));
                let bytes = with_uvm_lock(|| crate::uvm_node::evict_mapped_one(short));
                (bytes, swap_move_pages(None))
            } else {
                // The pages have DMA addresses of a device that is gone, or nothing should move any more.
                (None, Some(pages))
            };
            let unused = left.is_some();
            if let Some(left) = left {
                nv_rs_rmapi_node_unlock();
                left.free(&mut KernelOs);
                nv_rs_rmapi_node_lock();
            }
            let Some(bytes) = bytes else {
                // The GPU is another one, or memory of another size the oldest by now: once more, with pages for that.
                if mem::take(&mut again) && unused {
                    continue;
                }
                break;
            };
            again = true;
            freed = freed.saturating_add(bytes);
            moves += 1;
        }
        MOVING = false;
    }
    (moves, freed)
}

/// `f` under `nv_rs_uvm_lock` too; `None` also when that is busy.
///
/// # Safety
/// The caller holds `nv_rs_rmapi_node_lock` and not `nv_rs_uvm_lock`.
#[cfg(not(nv_rs_edu_guest))]
unsafe fn with_uvm_lock<T>(f: impl FnOnce() -> Option<T>) -> Option<T> {
    unsafe {
        if !nv_rs_uvm_trylock() {
            return None;
        }
        let result = f();
        nv_rs_uvm_unlock();
        result
    }
}

/// After [`crate::ga10x::nv_rs_sample_channels`]: starts channels that did not start after a move, and gives programs in
/// use their moved memory back. The return waits for the next call when the UVM lock is busy.
///
/// # Safety
/// The caller holds `nv_rs_rmapi_node_lock` but not `nv_rs_uvm_lock`.
#[cfg(not(nv_rs_edu_guest))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_return_mapped() {
    unsafe {
        crate::ga10x::for_each_awake(|gpu| {
            let engines = &mut *ptr::addr_of_mut!(LIVE_ENGINES);
            if let (Some(node), Some(engine)) =
                (RMAPI_NODE_PTR.as_mut(), nv_rs_core::rmapi::channel::Engine::eviction_engine(engines, gpu))
            {
                node.classes.start_stopped_spaces(engine, gpu);
            }
        });
        let returned = with_uvm_lock(|| {
            crate::ga10x::for_each_awake(|gpu| crate::uvm_node::return_mapped(gpu));
            Some(())
        });
        if returned.is_some() {
            if let Some(node) = RMAPI_NODE_PTR.as_mut() {
                crate::gsp_route::rusd_mem_refresh(node);
            }
        }
    }
}

#[cfg(not(nv_rs_edu_guest))]
use nv_rs_core::rmapi::memory::Stay;

/// The largest request that memory moves for, and the largest object that moves for it. The copy holds the locks of every
/// RM and UVM call. Measured on an RTX 2080 over PCIe 3.0 x16 with a block of 4.35 GiB: 0.4 s, after 0.8 s without the
/// locks to get the system pages; 0.6 s on its way back.
/// shortcut: so nothing larger moves; copy in parts, with the channels stopped but the locks free, if that is too long.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) const MAPPED_MOVE_MAX: u64 = 8 << 30;

/// The most objects that move for one request: each one costs several calls to GSP-RM besides its copy.
/// shortcut: a large request over many smaller objects moves these and still finds no room; choose by size then.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) const MAPPED_MOVES_MAX: u32 = 64;

#[cfg(not(nv_rs_edu_guest))]
pub(crate) type MovePages = nv_rs_core::rmapi::memory::MovePages<kernel_alloc::KernelAlloc>;

/// UVM pins of one memory object.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) type MappedPins = nv_rs_core::rmapi::slab::DynVec<u32, kernel_alloc::KernelAlloc>;

/// `GpuClasses::move_mapped` for a program other than the one of `short`. The caller holds the RM API node's lock.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn move_mapped(
    short: nv_rs_core::rmapi::gpu::Shortfall,
    pins: &mut MappedPins,
    locate: &dyn Fn(&[u32]) -> Option<u64>,
) -> Option<nv_rs_core::rmapi::gpu::MappedMove> {
    let node = unsafe { RMAPI_NODE_PTR.as_mut() }?;
    let engine = unsafe { &mut *ptr::addr_of_mut!(LIVE_ENGINES) };
    let engine = nv_rs_core::rmapi::channel::Engine::eviction_engine(engine, short.gpu)?;
    crate::ga10x::nv_rs_sample_channels();
    let server = &node.server;
    // The lock was free since the request failed.
    let requester = short.requester(server)?;
    let locate = movable_for(server, short.gpu, requester, locate);
    node.classes.move_mapped(&mut KernelOs, engine, short.gpu, pins, &locate).ok()?
}

/// [`Shortfall::bytes_to_move`](nv_rs_core::rmapi::gpu::Shortfall::bytes_to_move) with the GPU's memory as it is now, and
/// the size of the memory that [`move_mapped`] would move first. `None`: nothing should move, also after
/// [`Shortfall::move_next`](nv_rs_core::rmapi::gpu::Shortfall::move_next) with `moves` and `at_first`.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) unsafe fn next_to_move(
    short: nv_rs_core::rmapi::gpu::Shortfall,
    (moves, at_first): (u32, &mut Option<bool>),
    locate: &dyn Fn(&[u32]) -> Option<u64>,
) -> Option<u64> {
    let (node, g) = (unsafe { RMAPI_NODE_PTR.as_mut() }?, crate::ga10x::get(short.gpu)?);
    let requester = short.requester(&node.server)?;
    let heap = crate::gsp_route::heap_info(g, node, short.gpu, true).ok()?;
    crate::ga10x::nv_rs_sample_channels();
    let engine = unsafe { &mut *ptr::addr_of_mut!(LIVE_ENGINES) };
    let engine = nv_rs_core::rmapi::channel::Engine::eviction_engine(engine, short.gpu)?;
    let locate = movable_for(&node.server, short.gpu, requester, locate);
    let mut stay = [0; Stay::COUNT + 1];
    // Not known while an earlier copy ends: `move_mapped` fails until then.
    let known = node.classes.video_by_stay(engine, short.gpu, &locate, &mut stay).is_ok();
    let missing = short.bytes_to_move(heap.free, known.then_some(stay[0]))?;
    // Asked again each time: others may have taken what became free while the lock was, or have freed more.
    if !nv_rs_core::rmapi::gpu::Shortfall::move_next(missing, heap.largest_free >= short.bytes, moves, at_first) {
        return None;
    }
    node.classes.next_to_move(engine, short.gpu, &locate).ok()?
}

/// Leaves `pages` for the next [`move_mapped`], or takes back what it left. The caller holds the RM API node's lock.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn swap_move_pages(pages: Option<MovePages>) -> Option<MovePages> {
    match unsafe { RMAPI_NODE_PTR.as_mut() } {
        Some(node) => mem::replace(&mut node.classes.move_pages, pages),
        None => pages,
    }
}

/// `GpuClasses::return_mapped` for programs in use. The caller holds the RM API node's lock.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn return_mapped(
    gpu: u32,
    pins: &mut MappedPins,
    locate: &dyn Fn(&[u32]) -> Option<u64>,
) -> Option<nv_rs_core::rmapi::gpu::MappedMove> {
    let node = unsafe { RMAPI_NODE_PTR.as_mut() }?;
    let engine = unsafe { &mut *ptr::addr_of_mut!(LIVE_ENGINES) };
    let engine = nv_rs_core::rmapi::channel::Engine::eviction_engine(engine, gpu)?;
    let heap = node.gpus.facts(gpu)?.video?;
    let locate = |source: &nv_rs_core::rmapi::memory::Object, pins: &[u32]| {
        let owner = node.server.client_pid(source.client).ok_or(Stay::InUse)?;
        let g = crate::ga10x::get(gpu).ok_or(Stay::InUse)?;
        if !crate::ga10x_objects::program_in_use(g, source.client, owner) {
            return Err(Stay::InUse);
        }
        space_or_rm_mapped(locate, pins)
    };
    node.classes.return_mapped(&mut KernelOs, engine, gpu, heap, pins, &locate).ok()?
}

/// `locate` for memory on `gpu` that may move for the process `requester`: that of other programs, while they are idle.
#[cfg(not(nv_rs_edu_guest))]
fn movable_for<'a, const C: usize, const R: usize, A: nv_rs_core::rmapi::slab::RmAlloc>(
    server: &'a nv_rs_core::rmapi::server::Server<C, R, A>,
    gpu: u32,
    requester: u32,
    locate: &'a dyn Fn(&[u32]) -> Option<u64>,
) -> impl Fn(&nv_rs_core::rmapi::memory::Object, &[u32]) -> Result<u64, Stay> + 'a {
    move |source, pins| {
        let (Some(owner), Some(g)) = (server.client_pid(source.client), crate::ga10x::get(gpu)) else {
            return Err(Stay::InUse);
        };
        // In system memory, libcuda's shader local memory stops its program while another one computes.
        let of_program = if pins.is_empty() {
            source.size > GRAPHICS_OWN_MAX && !server.has_cuda_context(source.client)
        } else {
            server.is_program_memory(source.client, source.handle)
        };
        if !of_program {
            Err(Stay::Library)
        } else if source.size > MAPPED_MOVE_MAX {
            Err(Stay::TooLarge)
        } else if owner == requester || !crate::ga10x_objects::program_idle(g, source.client, owner) {
            Err(Stay::InUse)
        } else {
            space_or_rm_mapped(locate, pins)
        }
    }
}

/// `locate(pins)`. Without `pins` the RM API made the mappings and the caller finds their space itself.
#[cfg(not(nv_rs_edu_guest))]
fn space_or_rm_mapped(locate: &dyn Fn(&[u32]) -> Option<u64>, pins: &[u32]) -> Result<u64, Stay> {
    if pins.is_empty() { Ok(0) } else { locate(pins).ok_or(Stay::Mapping) }
}

/// The Vulkan and OpenGL libraries' own buffers, which they make with a device or context, are up to this size (measured
/// with 620.73.04 on a TU104) and stay.
/// shortcut: shader local memory that a program makes them grow is larger and moves; keep it when a stall shows.
#[cfg(not(nv_rs_edu_guest))]
const GRAPHICS_OWN_MAX: u64 = 2 << 20;

/// What `/proc/driver/nvidia/gpus/<address>/memory` shows, in bytes. The C side has the same struct.
#[repr(C)]
pub struct MemoryReport {
    total: u64,
    free: u64,
    largest_free: u64,
    /// The largest request that memory moves for.
    move_max: u64,
    /// First the memory of idle processes other than the reader's that [`move_mapped`] could move, over any number of
    /// requests, then the rest of the programs' video memory by the reason why it stays.
    stay: nv_rs_core::rmapi::memory::StayBytes,
    /// False: a lock was busy or the tables could not be read; `stay` says nothing.
    stay_known: bool,
}
const _: () = assert!(size_of::<MemoryReport>() == 136);

/// Fills `out` for a reader in the process `pid`; false for a GPU without this report.
///
/// # Safety
/// The caller holds `nv_rs_rmapi_node_lock` but not `nv_rs_uvm_lock`; `out` is writable.
#[cfg(not(nv_rs_edu_guest))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rmapi_memory_report(gpu_id: u32, pid: u32, out: *mut MemoryReport) -> bool {
    unsafe {
        let (Some(node), Some(g)) = (RMAPI_NODE_PTR.as_mut(), crate::ga10x::get(gpu_id)) else {
            return false;
        };
        let Ok(heap) = crate::gsp_route::heap_info(g, node, gpu_id, true) else {
            return false;
        };
        let enabled = nv_rs_rmapi_evict_mapped_enabled();
        out.write(MemoryReport {
            total: heap.size,
            free: heap.free,
            largest_free: heap.largest_free,
            move_max: if enabled { MAPPED_MOVE_MAX } else { 0 },
            stay: [0; Stay::COUNT + 1],
            stay_known: !enabled,
        });
        if enabled {
            let out = &mut *out;
            let read = |locate: &dyn Fn(&[u32]) -> Option<u64>| {
                let engine = &mut *ptr::addr_of_mut!(LIVE_ENGINES);
                let engine = nv_rs_core::rmapi::channel::Engine::eviction_engine(engine, gpu_id)?;
                // With the state of the last second: a reader makes no work on other GPUs.
                let locate = movable_for(&node.server, gpu_id, pid, locate);
                node.classes.video_by_stay(engine, gpu_id, &locate, &mut out.stay).ok()
            };
            out.stay_known = with_uvm_lock(|| crate::uvm_node::with_space_of_pins(gpu_id, read)).is_some();
        }
        true
    }
}

#[cfg(nv_rs_edu_guest)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rmapi_memory_report(_gpu_id: u32, _pid: u32, _out: *mut MemoryReport) -> bool {
    false
}

/// `GpuClasses::undo_mapped`. The caller holds the RM API node's lock.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn undo_mapped(moved: &nv_rs_core::rmapi::gpu::MappedMove, pins: &MappedPins) -> bool {
    unsafe { RMAPI_NODE_PTR.as_mut() }
        .is_some_and(|node| node.classes.undo_mapped(moved, pins.as_slice()).is_ok())
}

/// Writes the entries of memory that the RM API has mapped after its move, or takes the move back. Done; the entries point
/// to the current backing. The caller holds the RM API node's lock; the channels are stopped.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn rewrite_rm_mapped(moved: &nv_rs_core::rmapi::gpu::MappedMove, pins: &MappedPins) -> (bool, bool) {
    let source = &moved.source;
    let rewrite = || {
        let node = unsafe { RMAPI_NODE_PTR.as_ref() };
        node.is_some_and(|node| crate::gsp_route::rewrite_dma_maps(node, source.gpu, source.client, source.handle))
    };
    let done = rewrite();
    (done, done || (unsafe { undo_mapped(moved, pins) } && rewrite()))
}

/// `GpuClasses::keep_space_stopped`. The caller holds the RM API node's lock.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn keep_space_stopped(moved: &nv_rs_core::rmapi::gpu::MappedMove) {
    if let Some(node) = unsafe { RMAPI_NODE_PTR.as_mut() } {
        node.classes.keep_space_stopped(moved);
    }
}

/// `GpuClasses::finish_mapped`. The caller holds the RM API node's lock.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn finish_mapped(moved: &nv_rs_core::rmapi::gpu::MappedMove) {
    let engine = unsafe { &mut *ptr::addr_of_mut!(LIVE_ENGINES) };
    if let Some(node) = unsafe { RMAPI_NODE_PTR.as_mut() } {
        node.classes.finish_mapped(&mut KernelOs, engine, moved);
    }
}

/// [`nv_rs_rmapi_execute`] once.
unsafe fn execute(
    node: *mut Node,
    owner: u64,
    file_owner: u64,
    admin: bool,
    control_node: bool,
    gpu_access: u32,
    escape: u32,
    top: *mut u8,
    top_length: usize,
    params: *mut u8,
    params_length: usize,
    nested: *mut u8,
    nested_length: usize,
    writes: *mut RmapiWrite,
    write_count: *mut u32,
    os_desc: *mut OsDescPin,
    build_major: *mut u32,
) -> i32 {
    // SAFETY: Caller holds the RMAPI node lock, passes a valid initialized `node` (checked below),
    // valid kernel-copied input/output buffers for the declared lengths, and valid `writes`,
    // `write_count`, `os_desc`, and `build_major` pointers.
    unsafe {
        if !valid(node)
            || (top.is_null() && top_length != 0)
            || top_length > TOP_MAX
            || (params.is_null() && params_length != 0)
            || (nested.is_null() && nested_length != 0)
            || writes.is_null()
            || write_count.is_null()
            || build_major.is_null()
        {
            return EINVAL;
        }
        #[cfg(all(not(nv_rs_edu_guest), not(feature = "host")))]
        if escape == nv_rs_core::rmapi::escape::RM_FREE {
            crate::uvm_interface_ffi::notify_backing_retirement();
        }
        ptr::write(write_count, 0);
        #[cfg(not(nv_rs_edu_guest))]
        if ANY_CE_INVALIDATED {
            refresh_invalidated_ce_states(&mut *node);
        }
        #[cfg(not(nv_rs_edu_guest))]
        sync_live_clock_state(&mut *node);
        #[cfg(not(nv_rs_edu_guest))]
        sync_live_fan_state(&mut *node);
        ptr::write(build_major, 0);
        let top = block(top, top_length);
        #[cfg(not(nv_rs_edu_guest))]
        let caller_pid = nv_rs_os_tgid();
        #[cfg(nv_rs_edu_guest)]
        let caller_pid = 0u32;
        let caller = Caller {
            owner,
            pid: caller_pid,
            admin,
            gpu_access,
            pinned: false,
        };
        if escape == ESC_CHECK_VERSION_STR {
            // rm_perform_version_check; nv.c accepts it on the control node only.
            return if control_node {
                let _ver_guard = VersionLockGuard::acquire();
                (&mut *node).check_version_str_for_pid(file_owner, caller_pid, top)
            } else {
                EINVAL
            };
        }
        #[cfg(not(nv_rs_edu_guest))]
        {
            // Lazily sync current process Linux nice on RM ioctls so renice takes effect immediately
            // even before the periodic 250ms scanner runs.
            if matches!(escape, 0x2a | 0x2b) {
                let pid = nv_rs_current_tgid();
                let start_time = nv_rs_current_start_time();
                let uid = nv_rs_current_uid();
                let nice = nv_rs_current_nice();
                let has_desktop_cap = nv_rs_current_has_desktop_cap();
                let mut comm = [0u8; 16];
                nv_rs_current_comm(comm.as_mut_ptr(), comm.len());
                if (&mut *node).gpu_nice.update_linux_nice_with_sample(
                    pid,
                    start_time,
                    Some(uid),
                    nice,
                    Some(&comm),
                    Some(has_desktop_cap),
                ) > 0
                {
                    drain_gpu_nice_sync(node);
                }
            }
        }
        if escape == nv_rs_core::rmapi::escape::RM_CONTROL && control_node && top.len() == 0x20 {
            let call = Call {
                caller,
                escape,
                control_node,
            };
            match (&*node).prepare_with_file_owner(&call, file_owner, None, top) {
                Step::Finish(0) => return 1,
                Step::Finish(value) => return value,
                Step::Copy { len, .. } => {
                    if params_length != len {
                        let st = nv_rs_core::rmapi::status::INVALID_ARGUMENT.0.to_le_bytes();
                        top[28] = st[0];
                        top[29] = st[1];
                        top[30] = st[2];
                        top[31] = st[3];
                        return 1;
                    }
                }
            }
        }
        #[cfg(not(nv_rs_edu_guest))]
        if refuse_quarantined_free(&*node, owner, escape, top) {
            return 0;
        }
        #[cfg(not(nv_rs_edu_guest))]
        let _fast_sync_guard = FastNonstallSyncGuard::enter(node as *const Node, escape, top);
        #[cfg(not(nv_rs_edu_guest))]
        {
            let params_slice = block(params, params_length);
            if crate::gsp_route::refuse_uncertain_start(&*node, owner, escape, top, params_slice) {
                return 0;
            }
            // GA10x GPUs run by GSP-RM are routed per GPU (gsp_route.rs); the HOST engine
            // event trigger of a pre-GSP GPU is handled there too.
            if crate::ga10x::any_active()
                || crate::gsp_route::host_event_trigger_control(escape, top)
            {
                if let Some(v) = crate::gsp_route::pre_for_file(
                    &mut *node,
                    &mut *ptr::addr_of_mut!(LIVE_ENGINES),
                    owner,
                    file_owner,
                    control_node,
                    escape,
                    top,
                    params_slice,
                    block(nested, nested_length),
                ) {
                    return v;
                }
            }
            // Turing–Blackwell live GSP-RM RPC forwarding (`ALLOC`/`CONTROL`/`FREE`/`DUP_OBJECT`/`MAP_MEMORY_DMA`),
            // routed strictly per-GPU so mixed Pre-GSP (GV100) + GSP-RM (Turing–Blackwell) hosts
            // never misroute Pre-GSP escapes into a GSP-RM session (#127).
            if refuse_gsp_userpages_map_dma(&*node, owner, escape, top) {
                return 0;
            }
            let local_mem_free = is_local_userpages_mem_free(&*node, escape, top);
            let host_watchdog_ctrl = escape == 0x2a
                && top.len() >= 12
                && crate::gsp_route::is_host_watchdog_control(nv_rs_core::le::idx::u32(top, 8));
            if !local_mem_free
                && !host_watchdog_ctrl
                && crate::gsp_bringup::any_active_session()
                && matches!(escape, 0x29 | 0x2a | 0x2b | 0x34 | 0x57)
            {
                if let Some(target_gpu) = (&*node).escape_target_gpu_id(escape, top, params_slice) {
                    // Only the caller's own clients are forwarded; anything else falls through
                    // to `execute_full`, which applies the client and share checks.
                    if crate::gsp_bringup::has_session_for(target_gpu)
                        && (&*node).gsp_forward_allowed(&caller, escape, top)
                        && crate::gsp_bringup::forward_escape(target_gpu, escape, top, params_slice)
                            .is_some()
                    {
                        if escape == 0x29 {
                            crate::gsp_route::post_forwarded_free(target_gpu, top);
                        }
                        return 0;
                    }
                }
            }
            // Live PMU/MIG controls run before `execute_full`, so they get its client check
            // here: the caller must own `hClient`.
            if escape == 0x2a
                && top.len() >= 32
                && (&*node).server.client_owned_by(
                    u32::from_le_bytes([top[0], top[1], top[2], top[3]]),
                    &caller,
                )
            {
                let client = nv_rs_core::le::idx::u32(top, 0);
                let object = nv_rs_core::le::idx::u32(top, 4);
                let cmd = nv_rs_core::le::idx::u32(top, 8);
                let serialized = nv_rs_core::le::idx::u32(top, 12) & 0x4 != 0;
                if cmd == nv_rs_core::gpu::nvpcf::CMD_SYSTEM_NVPCF_GET_POWER_MODE_INFO
                    && client == object
                    && !serialized
                    && nv_rs_acpi_nvpcf_present()
                {
                    let st = handle_host_nvpcf_013b(&*node, caller.admin, params_slice);
                    nv_rs_core::le::idx::put_u32(top, 28, st.0);
                    return 0;
                }
                if cmd != 0x2080_1702 {
                    if let Some(target_gpu) =
                        (&*node).escape_target_gpu_id(escape, top, params_slice)
                    {
                        if matches!(
                            cmd,
                            0x2080_a618
                                | 0x2080_a619
                                | 0x2080_a61a
                                | 0x2080_a61d
                                | 0x2080_a61f
                                | 0x2080_e61d
                                | 0x2080_e61e
                        ) {
                            if let Some(f) = (&mut *node).gpus.facts_mut(target_gpu) {
                                if let Some(limits) = gpu_vbios_power_limits(target_gpu) {
                                    f.set_vbios_pwr_limits(limits);
                                } else {
                                    f.clear_vbios_pwr_limits();
                                }
                            }
                        }
                        if matches!(
                            cmd,
                            0x2080_b400 | 0x2080_b402 | 0xc3e1_0101 | (0xc0e1_0101..=0xc0e1_010c)
                        ) {
                            let engine_pci = (&*ptr::addr_of!(LIVE_ENGINES))
                                .by_gpu(target_gpu)
                                .map(|eng| eng.pci)
                                .filter(|pci| !pci.is_null());
                            if let Some(f) = (&mut *node).gpus.facts_mut(target_gpu) {
                                if (f.fb_geo.is_none() || f.ecc_active_subp_mask.is_none())
                                    && let Some(pci) = engine_pci
                                {
                                    let rd = |off: u64| -> Option<u32> {
                                        let mut v = 0u32;
                                        // `pci` came from the active `LIVE_ENGINES` entry for `target_gpu`.
                                        (nv_rs_pci_read32(pci, off, &mut v) == 0).then_some(v)
                                    };
                                    refresh_live_fb_geometry(f, &rd);
                                }
                                if matches!(
                                    cmd,
                                    0x2080_b400
                                        | 0x2080_b402
                                        | 0xc3e1_0101
                                        | 0xc0e1_0101
                                        | 0xc0e1_0103
                                        | 0xc0e1_0104
                                        | 0xc0e1_0106
                                        | 0xc0e1_0109
                                ) {
                                    let expected_gen = engine_pci
                                        .and_then(crate::gpu_registry::generation_for_pci)
                                        .unwrap_or(0);
                                    // Holds `RMAPI` node lock; `expected_gen` is synchronized under `nv_rs_live_ecc_lock`.
                                    sync_live_ecc_into_facts(target_gpu, expected_gen, f);
                                }
                            }
                        }
                        if !crate::ga10x::is_ga10x(target_gpu)
                            && !crate::gsp_bringup::has_session_for(target_gpu)
                        {
                            if let Some(st) = (&mut *ptr::addr_of_mut!(LIVE_ENGINES))
                                .handle_pmu_mig_control(target_gpu, cmd, params_slice)
                            {
                                let b = st.0.to_le_bytes();
                                top[28] = b[0];
                                top[29] = b[1];
                                top[30] = b[2];
                                top[31] = b[3];
                                return 0;
                            }
                        }
                    }
                }
            }
        }
        let call = Call {
            caller,
            escape,
            control_node,
        };
        let mut pending = UserWrites::default();
        let _ver_guard = if serves_negotiated_version_escape(escape, top) {
            Some(VersionLockGuard::acquire())
        } else {
            None
        };
        #[cfg(not(nv_rs_edu_guest))]
        let mut local_interleave_req: Option<(u32, [u8; 4])> = None;
        #[cfg(not(nv_rs_edu_guest))]
        let prev_locked_gpc_range =
            snapshot_e0af_locked_range(&*node, escape, top, block(params, params_length));
        #[cfg(not(nv_rs_edu_guest))]
        if escape == 0x2a
            && top.len() >= 32
            && params_length == 4
            && !params.is_null()
            && (&*node).server.client_owned_by(
                u32::from_le_bytes([top[0], top[1], top[2], top[3]]),
                &caller,
            )
        {
            let client = u32::from_le_bytes([top[0], top[1], top[2], top[3]]);
            let object = u32::from_le_bytes([top[4], top[5], top[6], top[7]]);
            let cmd = u32::from_le_bytes([top[8], top[9], top[10], top[11]]);
            if matches!(cmd, 0xa06c_0107 | 0xa06f_0109)
                && (&*node).classes.find(client, object).is_some_and(|e| {
                    (cmd == 0xa06c_0107 && e.kind == nv_rs_core::rmapi::gpu::Kind::ChannelGroup)
                        || (cmd == 0xa06f_0109 && e.kind == nv_rs_core::rmapi::gpu::Kind::Channel)
                })
            {
                let p = block(params, params_length);
                let orig = [p[0], p[1], p[2], p[3]];
                let req_level = u32::from_le_bytes(orig);
                if req_level > 2 {
                    let b = nv_rs_core::rmapi::status::INVALID_ARGUMENT.0.to_le_bytes();
                    top[28] = b[0];
                    top[29] = b[1];
                    top[30] = b[2];
                    top[31] = b[3];
                    return 0;
                }
                let has_nice_cap = nv_rs_os_capable_admin() || nv_rs_os_capable_nice();
                let can_unpriv_high = on_can_unpriv_high_interleave(&(&*node).gpu_nice);
                // `gpu_nice` knows a channel group by its first handle, not by a copy of it.
                let group = (&*node).classes.channels.group_key(client, object);
                let eff_level = on_interleave_request(
                    &mut (&mut *node).gpu_nice,
                    client,
                    group,
                    req_level,
                    has_nice_cap,
                )
                .unwrap_or(req_level);
                if !nv_rs_core::gpu_nice::interleave_level_permitted(
                    nv_rs_core::gpu_nice::interleave_table_requires_nice(cmd),
                    req_level,
                    eff_level,
                    has_nice_cap,
                    can_unpriv_high,
                ) {
                    let b = nv_rs_core::rmapi::status::INSUFFICIENT_PERMISSIONS
                        .0
                        .to_le_bytes();
                    top[28] = b[0];
                    top[29] = b[1];
                    top[30] = b[2];
                    top[31] = b[3];
                    return 0;
                }
                let b = eff_level.to_le_bytes();
                p[0] = b[0];
                p[1] = b[1];
                p[2] = b[2];
                p[3] = b[3];
                local_interleave_req = Some((eff_level, orig));
            }
        }
        #[cfg(not(nv_rs_edu_guest))]
        let value = (&mut *node).execute_full_with_file_owner(
            &mut KernelOs,
            &mut *ptr::addr_of_mut!(LIVE_ENGINES),
            &call,
            file_owner,
            top,
            block(params, params_length),
            block(nested, nested_length),
            &mut pending,
            os_desc.as_mut(),
        );
        #[cfg(not(nv_rs_edu_guest))]
        let local_interleave_eff = if let Some((eff_level, orig)) = local_interleave_req {
            let p = block(params, params_length);
            if p.len() >= 4 {
                p[0] = orig[0];
                p[1] = orig[1];
                p[2] = orig[2];
                p[3] = orig[3];
            }
            Some(eff_level)
        } else {
            None
        };
        #[cfg(not(nv_rs_edu_guest))]
        if crate::ga10x::any_active() {
            crate::gsp_route::post(
                &mut *node,
                &mut KernelOs,
                &mut *ptr::addr_of_mut!(LIVE_ENGINES),
                escape,
                top,
                block(params, params_length),
                owner,
                value,
            );
            // RUSD's CPU-RM sections as the escape left the memory
            crate::gsp_route::rusd_mem_refresh(&mut *node);
        }
        #[cfg(not(nv_rs_edu_guest))]
        if value == 0 {
            // Sync live PMGR power limit (`0x2080e61e` `nvidia-smi -pl`) into per-GPU governor
            // on ALL GPU paths (including Pre-GSP Volta/GV100 where `ga10x::any_active()` is false, #136).
            if escape == 0x2a && top.len() >= 32 {
                let client = u32::from_le_bytes([top[0], top[1], top[2], top[3]]);
                let object = u32::from_le_bytes([top[4], top[5], top[6], top[7]]);
                let cmd = u32::from_le_bytes([top[8], top[9], top[10], top[11]]);
                let st = u32::from_le_bytes([top[28], top[29], top[30], top[31]]);
                // As above: a copy of a channel group stands for its first handle.
                let object = (&*node).classes.channels.group_key(client, object);
                if matches!(cmd, 0xa06c_0107 | 0xa06f_0109) {
                    let p = block(params, params_length);
                    let attempted_lvl = local_interleave_eff
                        .or_else(|| {
                            (p.len() >= 4).then(|| u32::from_le_bytes([p[0], p[1], p[2], p[3]]))
                        })
                        .and_then(nv_rs_core::gpu_nice::InterleaveLevel::from_u32);
                    if st == 0 {
                        if let Some(lvl) = attempted_lvl {
                            (&mut *node)
                                .gpu_nice
                                .reconcile_direct_interleave_write(client, object, lvl);
                            drain_gpu_nice_sync_node(&mut *node);
                        } else {
                            (&mut *node)
                                .gpu_nice
                                .invalidate_tsg_by_obj(client, object, None);
                        }
                    } else if st == 0x65 {
                        (&mut *node)
                            .gpu_nice
                            .invalidate_tsg_by_obj(client, object, attempted_lvl);
                    }
                } else if cmd == 0xa06c_0103 && params_length >= 8 {
                    let p = block(params, params_length);
                    if p.len() >= 8 {
                        let written_us =
                            u64::from_le_bytes([p[0], p[1], p[2], p[3], p[4], p[5], p[6], p[7]]);
                        if st == 0 {
                            (&mut *node)
                                .gpu_nice
                                .reconcile_direct_timeslice_write(client, object, written_us);
                            drain_gpu_nice_sync_node(&mut *node);
                        } else if st == 0x65 {
                            (&mut *node).gpu_nice.invalidate_tsg_timeslice_by_obj(
                                client,
                                object,
                                Some(written_us),
                            );
                        }
                    }
                }
                if st == 0 {
                    if let Some(gid) =
                        (&*node).escape_target_gpu_id(escape, top, block(params, params_length))
                    {
                        if cmd == 0x2080_1702 {
                            // Service pending PFIFO/PGRAPH interrupts only AFTER full RMAPI
                            // client/object/class/param validation succeeded in `execute_full`,
                            // quiescing any live IRQ handle so polling never aliases the IRQ thread.
                            nv_rs_rmapi_service_interrupts_for_gpu(gid);
                            // a GP100 GR stall bit left masked goes on again (report 34)
                            #[cfg(not(nv_rs_edu_guest))]
                            crate::gp100_events::kick_parked(gid);
                        } else if cmd == 0x2080_e61e {
                            if let Some(f) = (&mut *node).gpus.facts_mut(gid) {
                                set_gpu_power_limit_request_mw(gid, f.power_limit_request_mw);
                                // GPUs without a live telemetry poll never refresh `power1_cap`, so
                                // publish the accepted effective (or reset-to-default) limit to hwmon.
                                publish_power_cap_mw(gid, f.power_limit_mw);
                            }
                        } else if cmd == 0x2080_e0af {
                            publish_e0af_locked_range(
                                &mut *node,
                                escape,
                                top,
                                block(params, params_length),
                                value,
                                prev_locked_gpc_range,
                            );
                        } else if (cmd & 0xffff_0000) == 0xa06f_0000
                            || (cmd & 0xffff_0000) == 0xc36f_0000
                            || (cmd & 0xffff_0000) == 0xa06c_0000
                        {
                            // Channel/TSG schedule or kick control: wake idle P-state governor (#169).
                            signal_gpu_activity(gid);
                        }
                    }
                }
            } else if escape == 0x2b {
                // RM object/channel allocation targeting a GPU wakes idle P-state governor (#169).
                if let Some(gid) =
                    (&*node).escape_target_gpu_id(escape, top, block(params, params_length))
                {
                    signal_gpu_activity(gid);
                }
            }
        }
        #[cfg(not(nv_rs_edu_guest))]
        if value == 0 && escape == 0x2b && top.len() >= 0x20 {
            let class = u32::from_le_bytes([top[12], top[13], top[14], top[15]]);
            let st = if top.len() >= 0x30 {
                u32::from_le_bytes([top[40], top[41], top[42], top[43]])
            } else {
                u32::from_le_bytes([top[28], top[29], top[30], top[31]])
            };
            if st == 0 {
                let client = u32::from_le_bytes([top[0], top[1], top[2], top[3]]);
                let parent = u32::from_le_bytes([top[4], top[5], top[6], top[7]]);
                let handle = u32::from_le_bytes([top[8], top[9], top[10], top[11]]);
                if class == 0xa06c {
                    if let Some(gpu_id) = (&*node)
                        .classes
                        .channels
                        .group(client, handle)
                        .map(|g| g.gpu)
                    {
                        if !crate::ga10x::is_ga10x(gpu_id)
                            && !crate::gsp_bringup::has_session_for(gpu_id)
                        {
                            let eng_type = if params_length >= 16 {
                                let p = block(params, params_length);
                                u32::from_le_bytes([p[12], p[13], p[14], p[15]])
                            } else {
                                1
                            };
                            if let Some(pol) =
                                on_tsg_alloc(&mut *node, gpu_id, client, handle, eng_type)
                            {
                                (&mut *node)
                                    .gpu_nice
                                    .set_tsg_channel_preempt_supported(client, handle, false);
                                let (st_sched, il_mode) = {
                                    let classes = &mut (&mut *node).classes;
                                    let mut os = KernelOs;
                                    classes.channels.set_scheduling_report_with_memory(
                                        &mut *ptr::addr_of_mut!(LIVE_ENGINES),
                                        &mut classes.memory,
                                        &mut os,
                                        client,
                                        handle,
                                        pol.timeslice_us,
                                        pol.interleave as u8,
                                    )
                                };
                                if st_sched == nv_rs_core::rmapi::status::OK {
                                    (&mut *node).gpu_nice.confirm_tsg_applied_with_fallback(
                                        client,
                                        handle,
                                        pol,
                                        il_mode == nv_rs_core::rmapi::channel::RunlistInterleaveMode::UniformFallback,
                                    );
                                } else if st_sched == nv_rs_abi::NvStatus(0x65) {
                                    (&mut *node)
                                        .gpu_nice
                                        .mark_tsg_partial_unknown(client, handle, pol);
                                } else {
                                    (&mut *node).gpu_nice.mark_tsg_needs_sync(client, handle);
                                }
                            }
                        }
                    }
                } else if matches!(
                    class,
                    0xb06f
                        | 0xc06f
                        | 0xc36f
                        | 0xc46f
                        | 0xc56f
                        | 0xc76f
                        | 0xc86f
                        | 0xc96f
                        | 0xca6f
                        | 0xcb6f
                ) {
                    if let Some(ch) = (&*node).classes.channels.channel(client, handle) {
                        let gpu_id = ch.gpu;
                        let tsg_handle = ch.group;
                        let rm_group = ch.rm_group;
                        if tsg_handle != 0
                            && !crate::ga10x::is_ga10x(gpu_id)
                            && !crate::gsp_bringup::has_session_for(gpu_id)
                        {
                            if rm_group != 0 {
                                let eng_type = (&*node)
                                    .classes
                                    .channels
                                    .group(client, rm_group)
                                    .map_or(1, |g| g.engine_param);
                                if let Some(pol) =
                                    on_tsg_alloc(&mut *node, gpu_id, client, rm_group, eng_type)
                                {
                                    (&mut *node)
                                        .gpu_nice
                                        .set_tsg_channel_preempt_supported(client, rm_group, false);
                                    let (st_sched, il_mode) = {
                                        let classes = &mut (&mut *node).classes;
                                        let mut os = KernelOs;
                                        classes.channels.set_scheduling_report_with_memory(
                                            &mut *ptr::addr_of_mut!(LIVE_ENGINES),
                                            &mut classes.memory,
                                            &mut os,
                                            client,
                                            rm_group,
                                            pol.timeslice_us,
                                            pol.interleave as u8,
                                        )
                                    };
                                    if st_sched == nv_rs_core::rmapi::status::OK {
                                        (&mut *node).gpu_nice.confirm_tsg_applied_with_fallback(
                                            client,
                                            rm_group,
                                            pol,
                                            il_mode == nv_rs_core::rmapi::channel::RunlistInterleaveMode::UniformFallback,
                                        );
                                    } else if st_sched == nv_rs_abi::NvStatus(0x65) {
                                        (&mut *node)
                                            .gpu_nice
                                            .mark_tsg_partial_unknown(client, rm_group, pol);
                                    } else {
                                        (&mut *node).gpu_nice.mark_tsg_needs_sync(client, rm_group);
                                    }
                                }
                            }
                            let _ = on_channel_alloc(
                                &mut (&mut *node).gpu_nice,
                                client,
                                tsg_handle,
                                handle,
                                false,
                            );
                        }
                    }
                } else if (class & 0xff) == 0xc0 {
                    if let Some(ch) = (&*node).classes.channels.channel(client, parent) {
                        if ch.group != 0
                            && !crate::ga10x::is_ga10x(ch.gpu)
                            && !crate::gsp_bringup::has_session_for(ch.gpu)
                        {
                            let _ = on_channel_alloc(
                                &mut (&mut *node).gpu_nice,
                                client,
                                ch.group,
                                parent,
                                true,
                            );
                        }
                    }
                }
            }
        }
        #[cfg(nv_rs_edu_guest)]
        let value = (&mut *node).execute_full_with_file_owner(
            &mut KernelOs,
            &mut nv_rs_core::rmapi::channel::NoEngine,
            &call,
            file_owner,
            top,
            block(params, params_length),
            block(nested, nested_length),
            &mut pending,
            os_desc.as_mut(),
        );
        if caller_pid != 0
            && value == 0
            && is_build_version_escape(escape, top)
            && top.get(28..32) == Some(&[0; 4])
        {
            let cmd = u32::from_le_bytes([top[8], top[9], top[10], top[11]]);
            let major = nv_rs_core::rmapi::node::build_version_reply_major(
                cmd,
                block(params, params_length),
                &pending,
            );
            ptr::write(build_major, major.unwrap_or(0));
        }
        for (index, write) in pending.writes[..pending.count].iter().enumerate() {
            let mut out_write = RmapiWrite {
                address: write.address,
                data: write.text.as_ptr(),
                length: write.text.len(),
                inline_data: [0; 64],
                use_inline: false,
            };
            if write.is_driver_version && pending.driver_version_len != 0 {
                let len = pending.driver_version_len.min(63);
                let mut i = 0usize;
                while i <= len {
                    out_write.inline_data[i] = core::hint::black_box(pending.driver_version[i]);
                    i += 1;
                }
                out_write.data = ptr::null();
                out_write.length = len + 1;
                out_write.use_inline = true;
            }
            ptr::write(writes.add(index), out_write);
        }
        ptr::write(write_count, pending.count as u32);
        value
    }
}

/// A parameter or string copy faulted; see `ControlNode::copy_fault`.
///
/// # Safety
/// `top` holds `top_length` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rmapi_copy_fault(
    escape: u32,
    top: *mut u8,
    top_length: usize,
    output: bool,
) -> i32 {
    unsafe {
        if top.is_null() || top_length > TOP_MAX {
            return EINVAL;
        }
        Node::copy_fault(escape, block(top, top_length), output)
    }
}

/// Whether the nested buffer is copied back out; see `ControlNode::nested_copy_out`.
///
/// # Safety
/// `top` holds `top_length` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rmapi_nested_copy_out(top: *const u8, top_length: usize) -> bool {
    unsafe { !top.is_null() && Node::nested_copy_out(slice::from_raw_parts(top, top_length)) }
}

/// Whether the parameter block is copied back out; see `ControlNode::params_copy_out`.
///
/// # Safety
/// `top` holds `top_length` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rmapi_params_copy_out(
    escape: u32,
    top: *const u8,
    top_length: usize,
) -> bool {
    // SAFETY: the adapter passes its kernel copy of the request block, `top_length` bytes long.
    unsafe {
        !top.is_null() && Node::params_copy_out(escape, slice::from_raw_parts(top, top_length))
    }
}

/// Node exit: releases the UVM pins that waited for the node mutex. C calls it before the
/// rmapi memory leak check, and the CLOSE_SHUTDOWN_OWNER close calls it again (a no-op then).
/// Returns the count of UVM pins that could not be released at all, for C to report.
///
/// # Safety
/// Node exit holds neither lock. Takes bridge, then node: the order the shutdown close uses.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rmapi_drain_uvm_unpins() -> u32 {
    #[cfg(not(nv_rs_edu_guest))]
    unsafe {
        let _bridge = crate::modeset_ffi::LockGuard::acquire();
        let _node = RmapiNodeLockGuard::acquire();
        crate::uvm_interface_ffi::drain_pending_unpins();
        crate::uvm_interface_ffi::UVM_UNPIN_LEAKS.load(core::sync::atomic::Ordering::Relaxed)
    }
    #[cfg(nv_rs_edu_guest)]
    {
        0
    }
}

// Device removal may have erased the routing mirrors. Consult the node's
// persistent client dependencies before ordinary file cleanup.
#[cfg(not(nv_rs_edu_guest))]
fn client_device_pinned(gpu: u32, client: u32, owner: Option<u64>) -> bool {
    owner == Some(RETAINED_GSP_CLOSE_OWNER)
        || crate::gsp_bringup::dma_quarantined(gpu)
        || crate::ga10x::get(gpu)
            .is_some_and(|g| crate::ga10x_objects::has_retained_channel_memory(g, client))
}

#[cfg(not(nv_rs_edu_guest))]
fn channel_dma_live(client: u32) -> bool {
    let mut live = false;
    crate::ga10x::each_active(|g| {
        live |= crate::ga10x_objects::has_retained_channel_memory(g, client);
    });
    live
}

/// Whether memory of `client` may still be reached by a GPU whose GSP-RM is not confirmed stopped.
#[cfg(not(nv_rs_edu_guest))]
fn client_dma_quarantined(node: &Node, client: u32) -> bool {
    crate::gsp_bringup::any_gsp_dma_quarantine(|gpu| gpu == 0 || node.client_has_gpu_dependency(client, gpu))
}

/// Answers `NV_ERR_INVALID_STATE` to a free or DMA unmap in a client of the program `owner` whose memory such a GPU may
/// still reach ([`client_dma_quarantined`]): the native free would hand the pages out again (stock divergence SD-182).
/// Returns whether it did.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn refuse_quarantined_free(node: &Node, owner: u64, escape: u32, top: &mut [u8]) -> bool {
    use nv_rs_core::{le, rmapi};
    const RM_UNMAP_MEMORY_DMA: u32 = 0x58;
    let frees = match escape {
        rmapi::escape::RM_FREE | RM_UNMAP_MEMORY_DMA => true,
        rmapi::escape::RM_VID_HEAP_CONTROL => rmapi::node::vid_heap_free_handle(top).is_some(),
        _ => false,
    };
    let Some(status_at) = rmapi::node::status_offset(escape, top.len()).filter(|_| frees) else {
        return false;
    };
    let client = le::idx::u32(top, 0);
    if node.server.client_owner(client) != Some(owner) || !client_dma_quarantined(node, client) {
        return false;
    }
    le::idx::put_u32(top, status_at, rmapi::status::INVALID_STATE.0);
    true
}

// Only the node lock holder may inspect the active slots or retire clients.
// A different GPU may still reach the same client's USERD or notifier.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn reconcile_gsp_clients(node: &mut Node, owner: u64) {
    let reclaim = owner == RETAINED_GSP_CLOSE_OWNER;
    loop {
        let mut pending = None;
        node.for_each_client_of_owner(owner, |client| {
            if pending.is_some() {
                return;
            }
            let busy = channel_dma_live(client) || client_dma_quarantined(node, client);
            if busy != reclaim {
                pending = Some(client);
            }
        });
        let Some(client) = pending else { break };
        if reclaim {
            // SAFETY: the caller holds the node lock and no engine borrow spans reconciliation.
            let engines = unsafe { &mut *ptr::addr_of_mut!(LIVE_ENGINES) };
            if !node.close_client_full(&mut KernelOs, engines, client) {
                break;
            }
        } else if !node.retain_client_owner(client, RETAINED_GSP_CLOSE_OWNER) {
            break;
        }
    }
}

/// The file identified by `owner` was released: its clients are freed.
///
/// # Safety
/// For a file close, the caller holds the node mutex. For CLOSE_SHUTDOWN_OWNER,
/// node exit has exclusive access to the initialized node and holds neither lock.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rmapi_close(node: *mut Node, owner: u64) -> i32 {
    // SAFETY: Caller upholds `nv_rs_rmapi_close`'s `# Safety` contract (node mutex
    // for file close, exclusive shutdown for `CLOSE_SHUTDOWN_OWNER`).
    unsafe {
        if !valid(node) {
            return EINVAL;
        }
        if owner == CLOSE_SHUTDOWN_OWNER {
            nv_rs_rmapi_drain_uvm_unpins();
            #[cfg(not(nv_rs_edu_guest))]
            {
                if crate::irq::retry_all_deferred_cold_irq_closes()
                    || retire_deferred_irq_removed_pcis()
                {
                    return EBUSY;
                }
                let engines = &mut *ptr::addr_of_mut!(LIVE_ENGINES);
                if (*node)
                    .classes
                    .retire_all_evictions(&mut KernelOs, engines)
                    .is_err()
                    || !engines.shutdown_quiesced()
                {
                    return EBUSY;
                }
                crate::gsp_route::invalidate_fast_nonstall_table();
                crate::ga10x::end_all();
                crate::gsp_bringup::teardown_all_gsp_sessions();
                if crate::gsp_bringup::any_gsp_dma_quarantine(|_| true) {
                    return EBUSY;
                }
                let _ = (&mut *node).close_full(
                    &mut KernelOs,
                    &mut *ptr::addr_of_mut!(LIVE_ENGINES),
                    RETAINED_GSP_CLOSE_OWNER,
                );
                crate::uvm_interface_ffi::nv_rs_uvm_reclaim_backings();
                build_versions::clear();
                RMAPI_NODE_PTR = ptr::null_mut();
            }
            ptr::drop_in_place(node);
            return 0;
        }
        #[cfg(not(nv_rs_edu_guest))]
        {
            if owner == RETAINED_GSP_CLOSE_OWNER {
                return 0;
            }
            // Invalidate the hardirq fast-post snapshot before `gsp_route::close` begins
            // mutating client routing or non-stall action masks, keeping IRQ-thread fallback active
            // until Rust teardown and snapshot rebuild complete under the caller's node mutex.
            let fast_sync_guard = FastNonstallSyncGuard::enter_invalidated(node as *const Node);
            (&*node).server.for_each_client_of_owner(owner, |client| {
                crate::gsp_route::unpublish_fast_semsurf_client(client);
            });
            crate::gsp_route::close(&mut (*node).gpu_nice, owner);
            (&*node).server.for_each_client_of_owner(owner, |client| {
                crate::gsp_bringup::remove_client_tracking(client);
            });
            reconcile_gsp_clients(&mut *node, owner);
            let freed = (&mut *node).close_full(
                &mut KernelOs,
                &mut *ptr::addr_of_mut!(LIVE_ENGINES),
                owner,
            ) as i32;
            // a process that exits frees its contexts here, not by RM_FREE: a client-heap chunk they emptied goes
            // back as after a free (`spill_after_free`, stock divergence SD-102), before RUSD shows the memory
            spill_after_free(&mut *node);
            // the RUSD objects of the closed clients drop out of what GSP-RM polls, and RUSD's memory sections
            // show what their memory gave back
            crate::gsp_route::rusd_reconcile(&mut *node);
            crate::gsp_route::rusd_mem_refresh(&mut *node);
            drop(fast_sync_guard);
            #[cfg(not(feature = "host"))]
            crate::uvm_interface_ffi::notify_backing_retirement();
            freed
        }
        #[cfg(nv_rs_edu_guest)]
        {
            (&mut *node).close_with(&mut KernelOs, owner) as i32
        }
    }
}

/// A file of the device node `minor` was opened; the first one attaches the GPU.
///
/// # Safety
/// `node` was initialized; the caller holds the node mutex.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rmapi_gpu_open(node: *mut Node, minor: u32) -> i32 {
    unsafe {
        if !valid(node) {
            return EINVAL;
        }
        match (&mut *node).gpu_open(minor) {
            Ok(()) => 0,
            Err(error) => error,
        }
    }
}

/// An external kernel client took (`incr` nonzero) or released the GPU behind device node `minor`
/// (`rm_set_external_kernel_client_count`, [OGKM 615] `osapi.c:5599`; `GpuTable::set_external_kernel_client`).
/// Returns 0 or a negative errno.
///
/// # Safety
/// As for `nv_rs_rmapi_gpu_open`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rmapi_gpu_external_client(
    node: *mut Node,
    minor: u32,
    incr: u32,
) -> i32 {
    unsafe {
        if !valid(node) {
            return EINVAL;
        }
        match (&mut *node)
            .gpus
            .set_external_kernel_client(minor, incr != 0)
        {
            Ok(()) => 0,
            Err(error) => error,
        }
    }
}

/// Reads again, from the PROM of the running GPU, what its activation did not get
/// (`Node::gpu_attach_prom`). Nothing is read when nothing is missing.
///
/// # Safety
/// The caller holds `nv_rs_rmapi_lock`.
#[cfg(not(nv_rs_edu_guest))]
unsafe fn retry_prom_read(node: &mut Node, minor: u32) {
    let gpu_id = node.gpus.gpu_id_of_minor(minor);
    // SAFETY: the lock of the caller keeps the engines.
    let engines = unsafe { &*ptr::addr_of!(LIVE_ENGINES) };
    let Some(pci) = gpu_id.and_then(|id| engines.by_gpu(id)).map(|e| e.pci) else {
        return;
    };
    node.gpu_attach_prom(minor, |offset| {
        let mut value = 0u32;
        // SAFETY: an active engine has the live PCI handle of its GPU.
        (unsafe { nv_rs_pci_read32(pci, offset, &mut value) } == 0).then_some(value)
    });
}

/// Number of BAR0 registers the first open of a GV100's device node reads
/// (`node::ATTACH_REGISTERS`: the Jtag word 0x1373a0 and the display fuse word 0x21c04 of
/// the original's attach-time presence check of the display engines, then the eleven
/// PCE-LCE words 0x104040..0x104060, 0x104034 and 0x104038 the copy-engine class update of
/// the original's KernelCE StateLoad reads). All are read, none is written.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_rmapi_attach_register_count() -> u32 {
    ATTACH_REGISTERS.len() as u32
}
/// BAR0 offset of attach register `index` of the GPU behind `minor`
/// (`Node::gpu_attach_register`: the temperature entry is the chip's sensor), or `u32::MAX`.
/// `*optional` (when not null) is whether a failed read of it may be passed on as all ones
/// (`node::attach_register_optional`) instead of leaving the snapshot unpublished.
///
/// # Safety
/// As for `nv_rs_rmapi_gpu_open`; `optional` is null or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rmapi_attach_register(
    node: *mut Node,
    minor: u32,
    index: u32,
    optional: *mut bool,
) -> u32 {
    unsafe {
        if !optional.is_null() {
            optional.write(node::attach_register_optional(index as usize));
        }
        if !valid(node) {
            return u32::MAX;
        }
        (&*node)
            .gpu_attach_register(minor, index as usize)
            .unwrap_or(u32::MAX)
    }
}

/// Whether the attach registers of the GPU behind `minor` are still to be read.
///
/// # Safety
/// As for `nv_rs_rmapi_gpu_open`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rmapi_gpu_needs_registers(node: *mut Node, minor: u32) -> bool {
    unsafe { valid(node) && (&mut *node).gpu_needs_attach_registers(minor) }
}

/// Hands over the `nv_rs_rmapi_attach_register_count()` values read from the GPU.
///
/// # Safety
/// As for `nv_rs_rmapi_gpu_open`; `values` holds `count` readable words.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rmapi_gpu_attach_registers(
    node: *mut Node,
    minor: u32,
    values: *const u32,
    count: u32,
) -> i32 {
    // SAFETY: the only caller, `nv_rs_rmapi_read_attach_registers`, holds `nv_rs_rmapi_lock` and passes the published
    // node and its own array, all `count` words written. The check covers null, the node's alignment and `count`.
    // Not met: `configure_live_display` asks for `nv_rs_rm_api_lock`, which neither open path holds.
    unsafe {
        if !valid(node) || values.is_null() || count as usize != ATTACH_REGISTERS.len() {
            return EINVAL;
        }
        let mut words = core::mem::MaybeUninit::<[u32; ATTACH_REGISTERS.len()]>::uninit();
        let dst = words.as_mut_ptr().cast::<u32>();
        for index in 0..ATTACH_REGISTERS.len() {
            dst.add(index).write_volatile(values.add(index).read());
        }
        let words = words.assume_init();
        #[cfg(not(test))]
        let words = {
            let mut words = words;
            if ecc_report_disabled() {
                // Dynamic zero-reboot ECC disable: clear the ECC-enabled status bit
                // without flashing InfoROM so RMAPI / NVML reports ECC off.
                // An unread word stays one, so that the next open reads it again.
                if !nv_rs_core::gpu::bar0_poll::is_pri_fault_word(words[22]) {
                    words[22] &= !1;
                }
            }
            words
        };
        let gpus = &(&*node).gpus;
        let facts = gpus.gpu_id_of_minor(minor).and_then(|id| gpus.facts(id));
        let display_known = facts.is_some_and(|f| f.display_fuse_read());
        match (&mut *node).gpu_attach_registers(minor, &words) {
            Ok(()) => {
                #[cfg(not(nv_rs_edu_guest))]
                retry_prom_read(&mut *node, minor);
                // The QEMU EDU fixture supplies the recorded GV100 static info alongside its
                // register transcript. It has no FECS or physical graphics engine to start.
                #[cfg(nv_rs_edu_guest)]
                {
                    let gpus = &mut (&mut *node).gpus;
                    if let Some(f) = gpus
                        .gpu_id_of_minor(minor)
                        .and_then(|id| gpus.facts_mut(id))
                    {
                        f.gv100_gr_static_info_loaded =
                            f.is_gv100() && f.pci_device_id == 0x11e8_1234;
                    }
                }
                // If display is not fused off (NV_FUSE_STATUS_OPT_DISPLAY bit 0 == 0),
                // configure live NVDisplay heads in modeset_ffi using the real `boot0`
                // (not `words[0]`, which is `0x1373a0` JTAG).
                let [jtag, fuse, ..] = words;
                let fuse = nv_rs_core::rmapi::providers::class_db::DisplayFuse { jtag, fuse };
                if fuse.sets_up_heads(display_known) {
                    #[cfg(all(not(test), not(nv_rs_edu_guest)))]
                    {
                        let boot0 = (&*node)
                            .gpus
                            .gpu_id_of_minor(minor)
                            .and_then(|id| (&mut *node).gpus.facts_mut(id))
                            .map_or(0, |f| f.boot0);
                        crate::modeset_ffi::configure_live_display(boot0, words[1]);
                    }
                }
                0
            }
            Err(error) => error,
        }
    }
}

/// Populates host CPU facts for `NV0000_CTRL_CMD_SYSTEM_GET_CPU_INFO` (0x102).
///
/// # Safety
/// `node` was initialized and `info` points to a valid `HostCpuInfo` struct; called during
/// `nv_rs_rmapi_node_init` or under the node mutex.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rmapi_set_cpu_info(
    node: *mut Node,
    info: *const nv_rs_core::rmapi::client::HostCpuInfo,
) -> i32 {
    unsafe {
        if !valid(node) || info.is_null() {
            return EINVAL;
        }
        let src = &*info;
        let props = &mut (&mut *node).gpus.props;
        props.cpu_info.cpu_type = src.cpu_type;
        props.cpu_info.capabilities = src.capabilities;
        props.cpu_info.clock_mhz = src.clock_mhz;
        props.cpu_info.l1_data_cache_kb = src.l1_data_cache_kb;
        props.cpu_info.l2_data_cache_kb = src.l2_data_cache_kb;
        props.cpu_info.data_cache_line_bytes = src.data_cache_line_bytes;
        props.cpu_info.num_logical_cpus = src.num_logical_cpus;
        props.cpu_info.num_physical_cpus = src.num_physical_cpus;
        let mut i = 0usize;
        while i < 52 {
            props.cpu_info.name[i] = core::hint::black_box(src.name[i]);
            i += 1;
        }
        props.cpu_info.family = src.family;
        props.cpu_info.model = src.model;
        props.cpu_info.stepping = src.stepping;
        props.cpu_info.cores_on_die = src.cores_on_die;
        props.cpu_info_valid = true;
        0
    }
}

/// PCI vendor and device id of the machine's first host bridge: the chipset inputs of the
/// host capabilities (0x801402).
///
/// # Safety
/// `node` was initialized; the caller holds the node mutex.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rmapi_set_host_bridge(
    node: *mut Node,
    vendor: u16,
    device: u16,
) -> i32 {
    unsafe {
        if !valid(node) {
            return EINVAL;
        }
        let chipset = &mut (&mut *node).gpus.props.chipset;
        chipset.bridge_vendor = vendor;
        chipset.bridge_device = device;
        0
    }
}

/// Sets the PCIe P2P override bitmask (`force_p2p` module param; default `0x11`,
/// `0x211` enables PCIe P2P Atomics).
///
/// # Safety
/// `node` was initialized; the caller holds the node mutex or is in `nv_rs_rmapi_node_init`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rmapi_set_force_p2p(node: *mut Node, force_p2p: u32) -> i32 {
    unsafe {
        if !valid(node) {
            return EINVAL;
        }
        (&mut *node).gpus.force_p2p = force_p2p;
        0
    }
}

#[inline(always)]
fn current_gsp_abi_for_version() -> nv_rs_core::gpu::gsp_rpc::GspAbiVersion {
    #[cfg(not(nv_rs_edu_guest))]
    {
        crate::gsp_bringup::gsp_abi()
    }
    #[cfg(nv_rs_edu_guest)]
    {
        nv_rs_core::gpu::gsp_rpc::GspAbiVersion::R580
    }
}

#[cfg(all(not(nv_rs_edu_guest), test))]
static TEST_GA10X_GSP_ENABLED_OVERRIDE: core::sync::atomic::AtomicI8 =
    core::sync::atomic::AtomicI8::new(-1);

#[cfg(all(not(nv_rs_edu_guest), test))]
static TEST_FW_196_ONLY: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

#[cfg(all(not(nv_rs_edu_guest), test))]
type TestAutoProbeHook =
    std::sync::Arc<dyn Fn(nv_rs_core::gpu::gsp_rpc::GspAbiVersion) + Send + Sync>;

#[cfg(all(not(nv_rs_edu_guest), test))]
static TEST_AUTO_PROBE_HOOK: std::sync::Mutex<Option<TestAutoProbeHook>> =
    std::sync::Mutex::new(None);

#[cfg(not(nv_rs_edu_guest))]
#[inline(always)]
fn ga10x_gsp_enabled_for_version() -> bool {
    #[cfg(test)]
    match TEST_GA10X_GSP_ENABLED_OVERRIDE.load(core::sync::atomic::Ordering::Acquire) {
        0 => return false,
        1 => return true,
        _ => {}
    }
    crate::ga10x::gsp_enabled()
}

fn auto_default_version_for_abi(abi: nv_rs_core::gpu::gsp_rpc::GspAbiVersion) -> &'static [u8] {
    // A driver profile (`ga10x_gsp_rm`) is that release's userspace ABI, whatever `gsp_abi` says.
    if nv_rs_core::rmapi::abi::current() == nv_rs_core::rmapi::abi::Abi::Gmc {
        return nv_rs_core::rmapi::abi::identity(nv_rs_core::rmapi::abi::Abi::Gmc).driver_version;
    }
    #[cfg(not(nv_rs_edu_guest))]
    {
        #[cfg(test)]
        {
            assert!(
                !TEST_VERSION_LOCK_HELD.with(|held| held.get()),
                "auto_default_version_for_abi must not run while version mutex is held"
            );
            let hook = TEST_AUTO_PROBE_HOOK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            if let Some(hook) = hook {
                hook(abi);
            }
        }
        let gsp_enabled = ga10x_gsp_enabled_for_version();
        if gsp_enabled {
            // When `driver_version=auto` runs on a host that only carries 580.196.07 GSP-RM
            // firmware (e.g. distro security updates replacing 580.178.04), select 580.196.07
            // up front so the very first CUDA client sees the matching release before GPU open
            // and `gsprm_load` does not emit a spurious -ENOENT trying 580.178.04 first.
            // Probe both the stock `nvidia/` and private `nvdriver/` firmware namespaces
            // (matching `nv_rs_request_gsp_firmware` in `firmware_store.h`).
            // SAFETY: Each argument is a static NUL-terminated C string literal.
            let has_178 = unsafe {
                nv_rs_firmware_installed(b"nvidia/580.178.04/gsp_ga10x.bin\0".as_ptr())
                    || nv_rs_firmware_installed(b"nvdriver/580.178.04/gsp_ga10x.bin\0".as_ptr())
                    || nv_rs_firmware_installed(b"nvidia/580.178.04/gsp_tu10x.bin\0".as_ptr())
                    || nv_rs_firmware_installed(b"nvdriver/580.178.04/gsp_tu10x.bin\0".as_ptr())
            };
            if !has_178 {
                // SAFETY: Each argument is a static NUL-terminated C string literal.
                let has_196 = unsafe {
                    nv_rs_firmware_installed(b"nvidia/580.196.07/gsp_ga10x.bin\0".as_ptr())
                        || nv_rs_firmware_installed(b"nvdriver/580.196.07/gsp_ga10x.bin\0".as_ptr())
                        || nv_rs_firmware_installed(b"nvidia/580.196.07/gsp_tu10x.bin\0".as_ptr())
                        || nv_rs_firmware_installed(b"nvdriver/580.196.07/gsp_tu10x.bin\0".as_ptr())
                };
                if has_196 {
                    return b"580.196.07";
                }
            }
        }
        nv_rs_core::rmapi::client::default_auto_driver_version(gsp_enabled, abi)
    }
    #[cfg(nv_rs_edu_guest)]
    {
        let _ = abi;
        b"580.178.04"
    }
}

/// Configures strict stock `NV_ESC_CHECK_VERSION_STR` matching (`strict_version_check`
/// module param; default `false`).
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_rmapi_set_strict_version_check(strict: bool) {
    let _ver_guard = VersionLockGuard::acquire();
    nv_rs_core::rmapi::client::set_strict_version_check(strict);
}

/// Copies the active global/auto driver version string (NUL-terminated) into `out` and
/// returns its byte length excluding NUL (`0` if `out` is null or `out_len == 0`).
///
/// # Safety
/// `out` must be writable for `out_len` bytes when non-null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rmapi_get_driver_version(out: *mut u8, out_len: usize) -> usize {
    unsafe {
        if out.is_null() || out_len == 0 {
            return 0;
        }
        let mut buf = [0u8; 64];
        let len = {
            let _ver_guard = VersionLockGuard::acquire();
            nv_rs_core::rmapi::client::copy_driver_version(&mut buf)
        };
        let copy_len = len.min(out_len - 1);
        let mut i = 0usize;
        while i < copy_len {
            ptr::write_volatile(out.add(i), buf[i]);
            i += 1;
        }
        ptr::write_volatile(out.add(copy_len), 0);
        copy_len
    }
}

#[cfg(not(nv_rs_edu_guest))]
mod build_versions {
    use core::{ffi::c_void, num::NonZeroU32, ptr};
    use nv_rs_core::rmapi::build_versions::BuildVersions;

    unsafe extern "C" {
        fn nv_rs_rmapi_current_tgid(retain: bool) -> *mut c_void;
        fn nv_rs_rmapi_tgid_alive(tgid: *mut c_void) -> bool;
        fn nv_rs_rmapi_put_tgid(tgid: *mut c_void);
    }

    #[derive(PartialEq, Eq)]
    struct TgidRef(*mut c_void);

    impl Drop for TgidRef {
        fn drop(&mut self) {
            unsafe { nv_rs_rmapi_put_tgid(self.0) };
        }
    }

    // Lookups, reservations, and completion hold nv_rs_rmapi_lock. Shutdown
    // runs after the device files have been drained.
    static mut VERSIONS: BuildVersions<TgidRef, super::kernel_alloc::KernelAlloc> =
        BuildVersions::new();

    pub(super) unsafe fn lookup() -> Option<u32> {
        let tgid = unsafe { nv_rs_rmapi_current_tgid(false) };
        unsafe { (&*ptr::addr_of!(VERSIONS)).lookup(|process| process.0 == tgid) }
    }

    pub(super) unsafe fn reserve() -> Option<usize> {
        let tgid = TgidRef(unsafe { nv_rs_rmapi_current_tgid(true) });
        unsafe {
            (&mut *ptr::addr_of_mut!(VERSIONS))
                .reserve(tgid, |process| nv_rs_rmapi_tgid_alive(process.0))
        }
    }

    pub(super) unsafe fn finish(reservation: usize, major: u32) {
        unsafe { (&mut *ptr::addr_of_mut!(VERSIONS)).finish(reservation, NonZeroU32::new(major)) };
    }

    pub(super) unsafe fn clear() {
        unsafe { (&mut *ptr::addr_of_mut!(VERSIONS)).clear() };
    }
}

/// Reserve a slot before delivering a build-version reply. The caller holds the RM node lock.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rmapi_reserve_build_version() -> usize {
    #[cfg(not(nv_rs_edu_guest))]
    return unsafe { build_versions::reserve() }.unwrap_or(usize::MAX);
    #[cfg(nv_rs_edu_guest)]
    usize::MAX
}

/// Commit or discard a reply under the RM node lock. Zero denotes a failed copyout.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rmapi_finish_build_version(reservation: usize, major: u32) {
    #[cfg(not(nv_rs_edu_guest))]
    unsafe {
        build_versions::finish(reservation, major)
    };
    #[cfg(nv_rs_edu_guest)]
    let _ = (reservation, major);
}

fn current_build_major() -> Option<u32> {
    #[cfg(not(nv_rs_edu_guest))]
    return unsafe { build_versions::lookup() };
    #[cfg(nv_rs_edu_guest)]
    None
}

/// Returns the current process's unambiguous RM major version for UVM open.
///
/// The process's own record comes first: an explicit `0xd2` negotiation or the `0x101`/`0x13e`
/// hint ([`nv_rs_rmapi_hint_caller_version`]). A 610.43.03 libcuda can open `/dev/nvidia-uvm`
/// before that probe (or without one), so when no record for `pid` exists the caller's
/// mapped `libcuda.so.<ver>` version (`caller_version`, read from the calling mm before this lock
/// was taken) names its release when the UVM file's acceptance lets it
/// (`Node::caller_lib_version_major`: `driver_version=auto`, strict off, supported caller major).
/// Otherwise the booted fallback (`current_build_major`) applies.
///
/// # Safety
/// Caller holds `nv_rs_rmapi_node_lock()`, and `caller_version` is valid for
/// `caller_version_len` bytes when `caller_version_len != 0`.
pub(crate) unsafe fn negotiated_major_for_pid(
    pid: u32,
    caller_version: *const u8,
    caller_version_len: usize,
) -> Option<u32> {
    #[cfg(not(nv_rs_edu_guest))]
    {
        if pid == 0 {
            return None;
        }
        unsafe {
            let node = RMAPI_NODE_PTR;
            if node.is_null() {
                return None;
            }
            let caller_major =
                if !caller_version.is_null() && caller_version_len != 0 && caller_version_len <= 63
                {
                    let version = slice::from_raw_parts(caller_version, caller_version_len);
                    (&*node).caller_lib_version_major(version)
                } else {
                    None
                };
            // The node's own selector decides a conflicting record (`None`, above any fallback), then the
            // caller's mapped release, then the booted fallback.
            (&*node).negotiated_major_for_pid(pid, caller_major.or_else(current_build_major))
        }
    }
    #[cfg(nv_rs_edu_guest)]
    {
        let _ = (pid, caller_version, caller_version_len);
        None
    }
}

#[cfg(all(not(nv_rs_edu_guest), test))]
static TEST_FIRMWARE_PROBES: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);

#[cfg(all(not(nv_rs_edu_guest), test))]
unsafe fn nv_rs_firmware_installed(name: *const u8) -> bool {
    assert!(
        !TEST_VERSION_LOCK_HELD.with(|held| held.get()),
        "nv_rs_firmware_installed must not run while nv_rs_version_lock_mtx is held"
    );
    TEST_FIRMWARE_PROBES.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    if TEST_FW_196_ONLY.load(core::sync::atomic::Ordering::Acquire) && !name.is_null() {
        // SAFETY: Test callers always pass a valid NUL-terminated static C string literal.
        let path = unsafe { core::ffi::CStr::from_ptr(name.cast()) }.to_bytes();
        return path
            .windows(b"580.196.07".len())
            .any(|w| nv_rs_core::le::idx::eq(w, b"580.196.07"));
    }
    false
}

/// `nv_rs_profile_select` result bits for a selected profile (the `NV_RS_PROFILE_*` of `kernel-open/nvidia/rmapi_node.c`).
const PROFILE_SELECTED: i32 = 1;
/// The profile's GA10x container pair (`gsp_ga10x.bin`, `ucodes_ga10x.bin`) is installed.
const PROFILE_GA10X: i32 = 2;
/// The profile names GB20x FMC and bootloader files.
const PROFILE_GB20X_NAMED: i32 = 4;
/// Both of those files are installed.
const PROFILE_GB20X: i32 = 8;

/// Selects the driver profile from `ga10x_gsp_rm` (`nv_rs_core::profile::request`): `580` keeps the 580.178.04 path,
/// `<release>` / `<major>` a compiled-in profile, `auto` the newest profile whose GSP firmware is installed. Writes
/// the selected release (NUL-terminated) to `version` and its open report items to `open_items`. With a profile it
/// returns `PROFILE_SELECTED` and the `PROFILE_*` bits of the firmware that is installed (an explicitly requested
/// profile is selected even without any: the firmware is loaded at the first open, so the operator may still install
/// it; the caller warns about what is missing). Otherwise 0 for the 580 path, -1 for a release no profile covers,
/// -2 for `auto` without installed firmware (both keep the 580 path). Called once during module init, before
/// `nv_rs_rmapi_set_driver_version` (whose `auto` default follows the interface) and before the device nodes are
/// registered.
///
/// # Safety
/// `value` is `len` readable bytes (or null with `len` 0); `version` is `version_len` writable bytes or null;
/// `open_items` is null or writable.
/// Not in the EDU guest build (no GA10x adapter there; the guest keeps the 580 interface).
#[cfg(not(nv_rs_edu_guest))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_profile_select(
    value: *const u8,
    len: usize,
    version: *mut u8,
    version_len: usize,
    open_items: *mut u32,
) -> i32 {
    use nv_rs_core::profile::{self, Request, PROFILES};
    let value = if value.is_null() || len == 0 {
        &[][..]
    } else {
        unsafe { core::slice::from_raw_parts(value, len) }
    };
    // an empty name (no such file in the release) is not installed
    let installed = |name: &[u8]| !name.is_empty() && unsafe { nv_rs_firmware_installed(name.as_ptr()) };
    // the whole firmware set the AD10x/GA10x boot loads (GSP-RM image and the boot ucodes): a partial install
    // would commit the release's userspace interface and then fail at the first open
    let ga10x = |i: usize| {
        let fw = &PROFILES[i].firmware;
        installed(fw.gsp_ga10x) && installed(fw.ucodes_ga10x)
    };
    // GB20x also needs the FMC and bootloader; the GPU is not known yet, so they are reported, not required
    let readiness = |i: usize| {
        let fw = &PROFILES[i].firmware;
        let named = !fw.gsp_fmc_gb20x.is_empty() && !fw.gsp_bootloader_gb20x.is_empty();
        let gb20x = installed(fw.gsp_fmc_gb20x) && installed(fw.gsp_bootloader_gb20x);
        PROFILE_SELECTED
            | if ga10x(i) { PROFILE_GA10X } else { 0 }
            | if named { PROFILE_GB20X_NAMED } else { 0 }
            | if gb20x { PROFILE_GB20X } else { 0 }
    };
    let (index, result) = match profile::request(value) {
        Request::R580 => (None, 0),
        Request::Unknown => (None, -1),
        Request::Profile(i) => (Some(i), readiness(i)),
        Request::Auto => match profile::newest_first().find(|&i| ga10x(i)) {
            Some(i) => (Some(i), readiness(i)),
            None => (None, -2),
        },
    };
    profile::select(index);
    if let Some(i) = index {
        let p = PROFILES[i];
        if !version.is_null() && version_len > 0 {
            let n = p.version.len().min(version_len - 1);
            for (k, &b) in p.version.as_bytes()[..n].iter().enumerate() {
                unsafe { version.add(k).write_volatile(b) };
            }
            unsafe { version.add(n).write_volatile(0) };
        }
        if !open_items.is_null() {
            unsafe { open_items.write(p.open_items) };
        }
    }
    result
}

/// Whether the module-configured `driver_version` names a userspace major this build
/// supports (580/615/620). The C open paths call this before attaching a GPU or handing
/// out the control node, so an unsupported pair such as 595 userspace on 580 GSP-RM fails
/// with `-EPROTO` instead of being advertised and stalling the client.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_rmapi_driver_version_supported() -> bool {
    let _ver_guard = VersionLockGuard::acquire();
    let mut buf = [0u8; 64];
    let len = nv_rs_core::rmapi::client::copy_configured_driver_version(&mut buf);
    nv_rs_core::rmapi::client::driver_version_major_supported(&buf[..len])
}

/// Records the calling process's own library build version (for example from a
/// mapped `libcuda.so.<ver>`) on `file_owner` in `driver_version=auto` permissive
/// mode when `file_owner` has not explicitly negotiated via `0xd2` (#1592).
/// Returns `0` when recorded or safely ignored, or `-ENOMEM` (`-12`) when an
/// eligible hint cannot be stored.
///
/// # Safety
/// `node` must be a valid initialized `Node` pointer held under `nv_rs_rmapi_lock`.
/// `version` must be valid for `len` bytes when `len != 0`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rmapi_hint_caller_version(
    node: *mut Node,
    file_owner: u64,
    pid: u32,
    version: *const u8,
    len: usize,
) -> i32 {
    unsafe {
        if !valid(node) || version.is_null() || len == 0 {
            return 0;
        }
        let s = slice::from_raw_parts(version, len.min(63));
        let end = s.iter().position(|&b| b == 0).unwrap_or(s.len());
        let _ver_guard = VersionLockGuard::acquire();
        (&mut *node).hint_caller_build_version(file_owner, pid, &s[..end])
    }
}

/// Publishes a driver-version configuration update while holding [`VersionLockGuard`],
/// advancing [`VERSION_CONFIG_GEN`] and updating auto mode, configured version, and override
/// in the required order.
fn publish_driver_version_locked(_guard: &VersionLockGuard, auto: bool, version: &[u8]) {
    VERSION_CONFIG_GEN.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    nv_rs_core::rmapi::client::set_auto_driver_version(auto);
    nv_rs_core::rmapi::client::set_configured_driver_version(version);
    nv_rs_core::rmapi::client::set_driver_version_override(version);
}

/// Sets an optional runtime override for the reported NVIDIA driver version string.
/// Empty or `"auto"` enables auto-selection: 615.71.09 under the 615 interface, else from `gsp_abi`
/// (`620.73.04` / `580.178.04`)
/// and adopts valid versions negotiated by userspace clients.
///
/// # Safety
/// `ptr` must be valid for `len` bytes when `len != 0`. Called once during module init.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rmapi_set_driver_version(ptr: *const u8, len: usize) {
    let raw = if ptr.is_null() || len == 0 {
        &[][..]
    } else {
        // SAFETY: Caller contract guarantees `ptr` is valid for `len` readable bytes.
        let s = unsafe { slice::from_raw_parts(ptr, len.min(63)) };
        let end = s.iter().position(|&b| b == 0).unwrap_or(s.len());
        &s[..end]
    };
    let is_auto = raw.is_empty()
        || (raw.len() == 4 && raw[0] == b'a' && raw[1] == b'u' && raw[2] == b't' && raw[3] == b'o');
    if is_auto {
        // Snapshot the current generation and GSP ABI under `nv_rs_version_lock_mtx`,
        // then resolve the automatic default (which probes firmware paths / sysfs
        // `firmware_class.path`) strictly outside the lock so the version mutex remains
        // a zero-inner-lock leaf. Revalidate the generation under the lock before
        // publishing, retrying on any concurrent configuration change (ABI switch or
        // explicit version write) so this direct `set_driver_version("auto")` call
        // linearizes cleanly at its commit point instead of being silently dropped.
        loop {
            let (gen_before, abi) = {
                let _ver_guard = VersionLockGuard::acquire();
                (
                    VERSION_CONFIG_GEN.load(core::sync::atomic::Ordering::Relaxed),
                    current_gsp_abi_for_version(),
                )
            };
            let default_ver = auto_default_version_for_abi(abi);
            let _ver_guard = VersionLockGuard::acquire();
            if VERSION_CONFIG_GEN.load(core::sync::atomic::Ordering::Relaxed) == gen_before {
                publish_driver_version_locked(&_ver_guard, true, default_ver);
                break;
            }
        }
    } else {
        let _ver_guard = VersionLockGuard::acquire();
        publish_driver_version_locked(&_ver_guard, false, raw);
    }
}

/// Sets the GSP-RM wire protocol ABI version (`620` = 620.70.06 MCTP+NVDM default,
/// `580` = 580.178.04 legacy).
///
/// Returns `false` when `gsp_abi_ver` is neither `580` nor `620`; the active ABI is
/// then left unchanged, so an out-of-range `gsp_abi` module parameter keeps the
/// default framing instead of silently selecting the 620 wire protocol.
///
/// Production invokes this once at module init (`gsp_abi` is a `0444` read-only module
/// parameter) before device nodes or `/proc/driver/nvidia/version` are registered. In
/// `auto` mode, firmware probing runs outside `VersionLockGuard` so concurrent readers
/// (`nv_rs_rmapi_get_driver_version`) never block on firmware I/O; during that unlocked
/// probe window a reader may observe the new `gsp_abi` alongside the prior committed
/// version until `sync_auto_booted_driver_version` commits under `VERSION_CONFIG_GEN`.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_rmapi_set_gsp_abi(gsp_abi_ver: u32) -> bool {
    #[cfg(not(nv_rs_edu_guest))]
    {
        match nv_rs_core::gpu::gsp_rpc::GspAbiVersion::from_module_param(gsp_abi_ver) {
            Some(abi) => {
                let (expected_gen, need_auto) = {
                    let _ver_guard = VersionLockGuard::acquire();
                    crate::gsp_bringup::set_gsp_abi(abi);
                    let next_gen = VERSION_CONFIG_GEN
                        .fetch_add(1, core::sync::atomic::Ordering::Relaxed)
                        .wrapping_add(1);
                    (next_gen, nv_rs_core::rmapi::client::is_auto_driver_version())
                };
                if need_auto {
                    // Resolve outside `nv_rs_version_lock_mtx` (zero inner locks invariant).
                    let default_ver = auto_default_version_for_abi(abi);
                    let _ver_guard = VersionLockGuard::acquire();
                    if VERSION_CONFIG_GEN.load(core::sync::atomic::Ordering::Relaxed)
                        == expected_gen
                        && nv_rs_core::rmapi::client::is_auto_driver_version()
                    {
                        nv_rs_core::rmapi::client::sync_auto_booted_driver_version(default_ver);
                    }
                }
                true
            }
            None => false,
        }
    }
    #[cfg(nv_rs_edu_guest)]
    {
        let _ = gsp_abi_ver;
        true
    }
}

/// A file of the device node `minor` was released; with the last one the GPU is detached
/// and the devices bound to it are freed. Returns the number of devices freed.
///
/// # Safety
/// As for `nv_rs_rmapi_gpu_open`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rmapi_gpu_release(node: *mut Node, minor: u32) -> i32 {
    unsafe {
        if !valid(node) {
            return EINVAL;
        }
        // On last close, preserve devices still referenced by unconfirmed GSP channels.
        #[cfg(not(nv_rs_edu_guest))]
        let last_open_gpu = (&*node).gpus.last_open_gpu(minor);
        #[cfg(not(nv_rs_edu_guest))]
        let fast_sync_guard =
            last_open_gpu.map(|_| FastNonstallSyncGuard::enter_invalidated(node as *const Node));
        #[cfg(not(nv_rs_edu_guest))]
        if let Some(gpu_id) = last_open_gpu {
            crate::gsp_route::unpublish_fast_semsurf_gpu(gpu_id);
            crate::gsp_route::free_channel_groups_of_gpu(
                &mut *node,
                &mut *ptr::addr_of_mut!(LIVE_ENGINES),
                gpu_id,
            );
        }
        #[cfg(not(nv_rs_edu_guest))]
        let freed = (&mut *node).gpu_release_full_except(
            &mut KernelOs,
            &mut *ptr::addr_of_mut!(LIVE_ENGINES),
            minor,
            |client, owner| {
                last_open_gpu.is_some_and(|gpu| client_device_pinned(gpu, client, owner))
            },
        ) as i32;
        #[cfg(nv_rs_edu_guest)]
        let freed = (&mut *node).gpu_release_with(&mut KernelOs, minor) as i32;
        #[cfg(not(nv_rs_edu_guest))]
        let retired_gpu = if let Some(gpu_id) = (&*node).gpus.gpu_id_of_minor(minor) {
            if freed > 0 && crate::gsp_bringup::has_active_session(gpu_id) {
                let _ = crate::gsp_bringup::teardown_gsp_rm(gpu_id);
            }
            // nvdriver's device trees of a GA10x GPU went: their GSP-RM mirrors go too
            if freed > 0 {
                crate::gsp_route::sync_gpu(&mut *node, gpu_id);
                crate::gsp_route::rusd_reconcile(&mut *node);
                crate::gsp_route::rusd_mem_refresh(&mut *node);
            }
            freed > 0
        } else {
            false
        };
        #[cfg(not(nv_rs_edu_guest))]
        {
            drop(fast_sync_guard);
            #[cfg(not(feature = "host"))]
            if retired_gpu {
                crate::uvm_interface_ffi::notify_backing_retirement();
            }
            #[cfg(feature = "host")]
            let _ = retired_gpu;
        }
        freed
    }
}

/// The NV status of `NV_ESC_REGISTER_FD` for a calling file and the file its descriptor
/// names (`target_control`: it is a control file of this driver).
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_rmapi_register_fd(
    caller_registered: bool,
    target_control: bool,
    target_registered: bool,
    same_file: bool,
) -> u32 {
    let caller = FileRole {
        registered: caller_registered,
        referenced: false,
    };
    let target = FileRole {
        registered: target_registered,
        referenced: false,
    };
    node::register_fd(&caller, target_control.then_some(&target), same_file).0
}

/// C-compatible per-PID GPU priority summary row for `/proc/driver/nvidia/gpu-prio`.
#[repr(C)]
pub struct GpuNiceRow {
    pub pid: u32,
    pub uid: u32,
    pub linux_nice: i32,
    pub gpu_nice: i32,
    pub timeslice_us: u64,
    pub start_time: u64,
    pub gr_tsgs: u16,
    pub ce_tsgs: u16,
    pub other_tsgs: u16,
    pub has_override: u8,
    pub is_desktop: u8,
    pub class_id: u8,
    pub interleave: u8,
    pub gfx_preempt: u8,
    pub compute_preempt: u8,
    pub comm: [u8; 16],
    pub interleave_fallback: u8,
    pub ambiguous_pid: u8,
    pub pad: [u8; 2],
}

/// Updates global GPU nice policy knobs (`>= 0` sets `!= 0`, `< 0` preserves existing).
///
/// # Safety
/// `node` was initialized; caller holds `nv_rs_rmapi_lock`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_nice_set_policy(
    node: *mut Node,
    auto_nice: i32,
    desktop_boost: i32,
    preempt_policy: i32,
    drain: bool,
) -> i32 {
    unsafe {
        if !valid(node) {
            return EINVAL;
        }
        let mut cfg = (&*node).gpu_nice.config();
        if auto_nice >= 0 {
            cfg.auto_nice = auto_nice != 0;
        }
        if desktop_boost >= 0 {
            cfg.desktop_boost = desktop_boost != 0;
        }
        if preempt_policy >= 0 {
            cfg.preempt_policy = preempt_policy != 0;
        }
        (&mut *node).gpu_nice.set_config(cfg);
        #[cfg(not(nv_rs_edu_guest))]
        if drain {
            drain_gpu_nice_sync(node);
        }
        #[cfg(nv_rs_edu_guest)]
        let _ = drain;
        0
    }
}

/// Reads global GPU nice policy knobs and active PID/TSG counts.
///
/// # Safety
/// `node` was initialized; caller holds `nv_rs_rmapi_lock`; non-null outputs are writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_nice_get_policy(
    node: *mut Node,
    auto_out: *mut u32,
    desktop_out: *mut u32,
    preempt_out: *mut u32,
    pids_out: *mut u32,
    tsgs_out: *mut u32,
) {
    unsafe {
        if !valid(node) {
            return;
        }
        let tbl = &(&*node).gpu_nice;
        let cfg = tbl.config();
        if !auto_out.is_null() {
            ptr::write(auto_out, u32::from(cfg.auto_nice));
        }
        if !desktop_out.is_null() {
            ptr::write(desktop_out, u32::from(cfg.desktop_boost));
        }
        if !preempt_out.is_null() {
            ptr::write(preempt_out, u32::from(cfg.preempt_policy));
        }
        if !pids_out.is_null() {
            ptr::write(pids_out, tbl.active_pid_count() as u32);
        }
        if !tsgs_out.is_null() {
            ptr::write(tsgs_out, tbl.active_tsg_count() as u32);
        }
    }
}

/// Refreshes `interleave_fallback` flags from live runlist state before enumerating rows.
///
/// # Safety
/// `node` was initialized; caller holds `nv_rs_rmapi_lock`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_nice_refresh_fallbacks(node: *mut Node) {
    #[cfg(not(nv_rs_edu_guest))]
    unsafe {
        if valid(node) {
            sync_gpu_nice_interleave_fallbacks(&mut *node);
        }
    }
    #[cfg(nv_rs_edu_guest)]
    let _ = node;
}

/// Reads the `index`-th active GPU PID summary row. Returns `1` if populated, `0` at end.
///
/// # Safety
/// `node` was initialized; caller holds `nv_rs_rmapi_lock`; `out` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_nice_get_row(
    node: *mut Node,
    index: u32,
    out: *mut GpuNiceRow,
) -> i32 {
    unsafe {
        if !valid(node) || out.is_null() {
            return 0;
        }
        let Some(sum) = (&*node).gpu_nice.pid_summary(index as usize) else {
            return 0;
        };
        ptr::write(
            out,
            GpuNiceRow {
                pid: sum.pid,
                uid: sum.uid,
                linux_nice: i32::from(sum.linux_nice),
                gpu_nice: i32::from(sum.effective_nice),
                timeslice_us: sum.policy.timeslice_us,
                start_time: sum.start_time,
                gr_tsgs: sum.gr_tsgs,
                ce_tsgs: sum.ce_tsgs,
                other_tsgs: sum.other_tsgs,
                has_override: u8::from(sum.has_override),
                is_desktop: u8::from(sum.is_desktop),
                class_id: sum.policy.class as u8,
                interleave: sum.policy.interleave as u8,
                gfx_preempt: sum.applied_preempt.gfx as u8,
                compute_preempt: sum.applied_preempt.compute as u8,
                comm: sum.comm,
                interleave_fallback: u8::from(sum.interleave_fallback),
                ambiguous_pid: u8::from(sum.ambiguous_pid),
                pad: [0; 2],
            },
        );
        1
    }
}

/// Returns the number of currently tracked active TSGs.
///
/// # Safety
/// `node` was initialized; caller holds `nv_rs_rmapi_lock`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_nice_active_count(node: *mut Node) -> u32 {
    unsafe {
        if !valid(node) {
            return 0;
        }
        (&*node).gpu_nice.active_tsg_count() as u32
    }
}

/// Returns `true` while any active TSG or tracked PID (including overrides) exists.
///
/// # Safety
/// `node` was initialized; caller holds `nv_rs_rmapi_lock`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_nice_has_tracked(node: *mut Node) -> bool {
    unsafe {
        if !valid(node) {
            return false;
        }
        let tbl = &(&*node).gpu_nice;
        tbl.active_tsg_count() > 0 || tbl.active_pid_count() > 0
    }
}

/// Copies what GSP-RM 580 wrote into the mapped 620-layout RUSD shadows (`gsp_route::rusd_refresh`); returns the
/// delay in ms before the next call, 0 when no shadow is mapped.
///
/// # Safety
/// `node` was initialized; caller holds `nv_rs_rmapi_lock`.
#[cfg(not(nv_rs_edu_guest))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rusd_refresh(node: *mut Node) -> u32 {
    unsafe {
        if !valid(node) {
            return 0;
        }
        crate::gsp_route::rusd_refresh(&mut *node)
    }
}

/// Collects up to `cap` tracked PIDs into `out_pids` and returns the count written.
///
/// # Safety
/// `node` was initialized; caller holds `nv_rs_rmapi_lock`; `out_pids` holds `cap` elements.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_nice_list_pids(
    node: *mut Node,
    out_pids: *mut u32,
    cap: u32,
) -> u32 {
    unsafe {
        if !valid(node) || out_pids.is_null() || cap == 0 {
            return 0;
        }
        let slice = slice::from_raw_parts_mut(out_pids, cap as usize);
        (&*node).gpu_nice.list_tracked_pids(slice) as u32
    }
}

/// Queries tracked metadata for `pid` (verifying `live_start_time` if non-zero).
/// Returns `1` if tracked for this process instance, `0` otherwise.
///
/// # Safety
/// `node` was initialized; caller holds `nv_rs_rmapi_lock`; non-null out pointers are writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_nice_query_pid(
    node: *mut Node,
    pid: u32,
    live_start_time: u64,
    uid_out: *mut u32,
    eff_nice_out: *mut i32,
    linux_nice_out: *mut i32,
    has_override_out: *mut u8,
) -> i32 {
    unsafe {
        if !valid(node) {
            return 0;
        }
        (&mut *node)
            .gpu_nice
            .retire_if_stale_pid(pid, live_start_time);
        let Some((uid, eff, lnice, has_ov)) =
            (&*node).gpu_nice.query_pid_access(pid, live_start_time)
        else {
            return 0;
        };
        if !uid_out.is_null() {
            ptr::write(uid_out, uid);
        }
        if !eff_nice_out.is_null() {
            ptr::write(eff_nice_out, i32::from(eff));
        }
        if !linux_nice_out.is_null() {
            ptr::write(linux_nice_out, i32::from(lnice));
        }
        if !has_override_out.is_null() {
            ptr::write(has_override_out, u8::from(has_ov));
        }
        1
    }
}

/// Computes the effective GPU nice a process would receive using `policy_for`,
/// optionally ignoring any current explicit override (`ignore_override = true` for `auto` checks).
///
/// # Safety
/// `node` was initialized; caller holds `nv_rs_rmapi_lock`; `comm` is readable for `comm_len`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_nice_preview_nice(
    node: *mut Node,
    pid: u32,
    live_start_time: u64,
    live_nice: i32,
    comm: *const u8,
    comm_len: usize,
    live_has_desktop_cap: bool,
    ignore_override: bool,
) -> i32 {
    unsafe {
        if !valid(node) {
            return 0;
        }
        let comm_slice = if comm.is_null() {
            None
        } else {
            Some(slice::from_raw_parts(comm, comm_len.min(16)))
        };
        i32::from((&*node).gpu_nice.preview_effective_nice(
            pid,
            live_start_time,
            live_nice,
            comm_slice,
            live_has_desktop_cap,
            ignore_override,
        ))
    }
}

/// Sets or clears (`clear_override = true`) a GPU-only nice override or admin desktop-trust
/// grant (`admin_desktop`: `< 0` preserve, `0` clear, `> 0` grant) for `pid` and syncs hardware.
///
/// # Safety
/// `node` was initialized; caller holds `nv_rs_rmapi_lock`; `comm` is readable for `comm_len`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_nice_set_pid(
    node: *mut Node,
    pid: u32,
    start_time: u64,
    uid: u32,
    comm: *const u8,
    comm_len: usize,
    has_desktop_cap: i32,
    linux_nice: i32,
    override_nice: i32,
    clear_override: bool,
    admin_desktop: i32,
) -> i32 {
    unsafe {
        if !valid(node) || pid == 0 {
            return EINVAL;
        }
        let comm_slice = if comm.is_null() {
            None
        } else {
            Some(slice::from_raw_parts(comm, comm_len.min(16)))
        };
        let cap_opt = (has_desktop_cap >= 0).then_some(has_desktop_cap > 0);
        let adm_opt = (admin_desktop >= 0).then_some(admin_desktop > 0);
        let ov = if clear_override {
            None
        } else {
            let Some(n) = nv_rs_core::gpu_nice::GpuNice::new(override_nice) else {
                return EINVAL;
            };
            Some(n)
        };
        match (&mut *node).gpu_nice.set_override_with_sample(
            pid, start_time, uid, comm_slice, cap_opt, linux_nice, ov, adm_opt,
        ) {
            Ok(_) => {
                #[cfg(not(nv_rs_edu_guest))]
                drain_gpu_nice_sync(node);
                0
            }
            Err(e) => e,
        }
    }
}

/// Syncs a tracked PID's observed Linux `task_nice` (or retires it if `!alive`) to GPU hardware.
///
/// # Safety
/// `node` was initialized; caller holds `nv_rs_rmapi_lock`; `comm` is readable for `comm_len`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_nice_sync_pid(
    node: *mut Node,
    pid: u32,
    start_time: u64,
    uid: u32,
    linux_nice: i32,
    comm: *const u8,
    comm_len: usize,
    has_desktop_cap: i32,
    alive: bool,
    drain: bool,
) -> i32 {
    unsafe {
        if !valid(node) || pid == 0 {
            return EINVAL;
        }
        if !alive {
            (&mut *node).gpu_nice.retire_dead_pid(pid);
            return 0;
        }
        let comm_slice = if comm.is_null() {
            None
        } else {
            Some(slice::from_raw_parts(comm, comm_len.min(16)))
        };
        let cap_opt = (has_desktop_cap >= 0).then_some(has_desktop_cap > 0);
        let changed = (&mut *node).gpu_nice.update_linux_nice_with_sample(
            pid,
            start_time,
            Some(uid),
            linux_nice,
            comm_slice,
            cap_opt,
        );
        if drain && changed > 0 {
            #[cfg(not(nv_rs_edu_guest))]
            drain_gpu_nice_sync(node);
        }
        changed as i32
    }
}

/// Drains all pending `gpu_nice` TSG scheduling updates once with a shared per-GPU timeout filter,
/// advancing ambiguous-preempt backoff counters only when called from the periodic worker
/// (`tick_backoff == true`).
///
/// # Safety
/// `node` was initialized; caller holds `nv_rs_rmapi_lock`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_nice_drain(node: *mut Node, tick_backoff: bool) {
    unsafe {
        if !valid(node) {
            return;
        }
        if tick_backoff {
            (&mut *node).gpu_nice.tick_preempt_backoffs();
        }
        #[cfg(not(nv_rs_edu_guest))]
        drain_gpu_nice_sync(node);
    }
}

/// Adds (`add = true`) or removes (`add = false`) a custom desktop/compositor comm name.
///
/// # Safety
/// `node` was initialized; caller holds `nv_rs_rmapi_lock`; `name` is readable for `name_len`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_nice_desktop_comm(
    node: *mut Node,
    add: bool,
    name: *const u8,
    name_len: usize,
) -> i32 {
    unsafe {
        if !valid(node) || name.is_null() || name_len == 0 {
            return EINVAL;
        }
        let bytes = slice::from_raw_parts(name, name_len.min(32));
        let ok = if add {
            (&mut *node).gpu_nice.add_desktop_comm(bytes)
        } else {
            (&mut *node).gpu_nice.del_desktop_comm(bytes)
        };
        if !ok {
            return EINVAL;
        }
        #[cfg(not(nv_rs_edu_guest))]
        drain_gpu_nice_sync(node);
        0
    }
}

/// Copies the comma-separated custom desktop comms list into `out` (NUL-terminated if `cap > 0`).
///
/// # Safety
/// `node` was initialized; caller holds `nv_rs_rmapi_lock`; `out` is writable for `cap` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_nice_copy_custom_comms(
    node: *mut Node,
    out: *mut u8,
    cap: usize,
) -> usize {
    unsafe {
        if !valid(node) || out.is_null() || cap == 0 {
            return 0;
        }
        let dst = slice::from_raw_parts_mut(out, cap - 1);
        let n = (&*node).gpu_nice.copy_custom_desktop_comms(dst);
        ptr::write(out.add(n), 0);
        n
    }
}

/// Sets (or clears when `pid == 0`) the active kernel-verified DRM Master for `gpu_id`
/// and immediately drains any affected TSG scheduling updates.
///
/// # Safety
/// `node` was initialized; caller holds `nv_rs_rmapi_lock`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_nice_drm_master(
    node: *mut Node,
    gpu_id: u32,
    pid: u32,
    start_time: u64,
) -> i32 {
    unsafe {
        if !valid(node) {
            return EINVAL;
        }
        let dirty = (&mut *node)
            .gpu_nice
            .set_drm_master(gpu_id, pid, start_time);
        #[cfg(not(nv_rs_edu_guest))]
        if dirty > 0 {
            drain_gpu_nice_sync(node);
        }
        dirty as i32
    }
}

/// Returns the DMA addressable bit width derived from `NV_PMC_BOOT_0` for `rmapi_node.c`.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_uvm_dma_bits_for_boot0(boot0: u32) -> u8 {
    nv_rs_core::uvm::va_space::GpuProperties::dma_bits_for_arch((boot0 >> 20) & 0x1f0)
}

/// Where one `(h_client, h_memory, offset, size)` entry of `NV_ESC_EXPORT_TO_DMABUF_FD (0xd9)`
/// lives: its GPU, the owner of its client, and how many BAR1 ranges it took.
#[repr(C)]
pub struct DmabufResolved {
    pub gpu_minor: u32,
    pub gpu_id: u32,
    pub client_owner: u64,
    pub num_ranges: u32,
    pub reserved: u32,
}

/// One physically contiguous piece of an exported entry. `bar1_offset` is a BAR1 offset, or the
/// VRAM physical address while a hybrid export waits for map-time BAR1 placement.
#[derive(Clone, Copy)]
#[repr(C)]
pub struct DmabufRange {
    pub bar1_offset: u64,
    pub size: u64,
}

/// The video backing a dma-buf holds through [`Table::pin_export`]: enough to find the pin again
/// and to release the frames once nothing else holds them.
///
/// [`Table::pin_export`]: nv_rs_core::rmapi::memory::Table::pin_export
#[repr(C)]
pub struct DmabufPin {
    pub gpu: u32,
    pub scatter_id: u32,
    pub offset: u64,
    pub bytes: u64,
    pub dyn_bar1_cookie: u64,
    /// [`BAR1_PLACED`], [`BAR1_DEFERRED_STATIC`] or [`BAR1_DEFERRED_DYNAMIC`] (`enum nv_rs_dmabuf_bar1`).
    pub bar1_deferred: u32,
}

/// The export's ranges are BAR1 offsets, fixed at export time.
const BAR1_PLACED: u32 = 0;
/// The ranges are VRAM offsets, placed into BAR1 at map time; all of them lie in the static 1:1 window.
#[cfg(not(nv_rs_edu_guest))]
const BAR1_DEFERRED_STATIC: u32 = 1;
/// As above, and at least one range needs the dynamic window, which a runtime stop takes away.
#[cfg(not(nv_rs_edu_guest))]
const BAR1_DEFERRED_DYNAMIC: u32 = 2;

/// Whether deferred `runs` need the dynamic window, or fit the static one `[0, static_end)`.
#[cfg(not(nv_rs_edu_guest))]
fn dmabuf_deferral(runs: &[(u64, u64)], static_end: u64) -> u32 {
    let fits =
        |&(phys, len): &(u64, u64)| phys.checked_add(len).is_some_and(|end| end <= static_end);
    if runs.iter().all(fits) {
        BAR1_DEFERRED_STATIC
    } else {
        BAR1_DEFERRED_DYNAMIC
    }
}

/// Splits VRAM runs at `static_end` and returns those pieces as dma-buf ranges whose
/// `bar1_offset` is still the VRAM physical address. Used when hybrid dynamic BAR1 is active:
/// stock maps such exports at `map_dma_buf` time (`static_phys_addrs` is false).
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn defer_dmabuf_vram_ranges(
    vram_runs: &[(u64, u64)],
    static_end: u64,
    max_ranges: u32,
    out_ranges: &mut crate::kernel_vec::KernelVec<DmabufRange>,
) -> Result<u32, nv_rs_abi::NvStatus> {
    use nv_rs_core::rmapi::status;

    out_ranges.clear();
    let mut pieces = crate::kernel_vec::AutoKernelVec::new();
    let mut dyn_pairs = crate::kernel_vec::AutoKernelVec::new();
    split_hybrid_bar1_pairs(vram_runs, static_end, &mut pieces.0, &mut dyn_pairs.0)?;
    let count = u32::try_from(pieces.0.len()).map_err(|_| status::INVALID_ARGUMENT)?;
    if count > max_ranges {
        return Ok(count);
    }
    for piece in pieces.0.as_slice() {
        let (phys, len) = match *piece {
            nv_rs_core::gpu::ga10x_gsp::HybridBar1Piece::Static { base, len } => (base, len),
            nv_rs_core::gpu::ga10x_gsp::HybridBar1Piece::Dynamic { phys, len } => (phys, len),
        };
        if out_ranges
            .push(DmabufRange {
                bar1_offset: phys,
                size: len,
            })
            .is_none()
        {
            return Err(status::NO_MEMORY);
        }
    }
    Ok(count)
}

/// Resolves coalesced VRAM `(phys, len)` runs for a GSP-RM dma-buf export into BAR1 ranges,
/// using the permanent static 1:1 BAR1 prefix `[0, static_end)` when all bytes fit and falling
/// back to hybrid/dynamic BAR1 when `dyn_active && dyn_live`. On `max_ranges == 0` probes
/// without allocating a dynamic BAR1 cookie; on overflow unmaps any newly created cookie and
/// returns `Ok((0, needed_count))` so the caller returns `BUFFER_TOO_SMALL`.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn resolve_dmabuf_bar1_ranges_with(
    vram_runs: &[(u64, u64)],
    static_end: u64,
    dyn_active: bool,
    dyn_live: bool,
    max_ranges: u32,
    ops: &mut impl HybridBar1Ops,
    out_ranges: &mut crate::kernel_vec::KernelVec<DmabufRange>,
) -> Result<(u64, u32), nv_rs_abi::NvStatus> {
    use nv_rs_core::rmapi::status;

    out_ranges.clear();
    let mut pieces = crate::kernel_vec::AutoKernelVec::new();
    let mut dyn_pairs = crate::kernel_vec::AutoKernelVec::new();
    let _has_static =
        split_hybrid_bar1_pairs(vram_runs, static_end, &mut pieces.0, &mut dyn_pairs.0)?;
    if dyn_pairs.0.is_empty() {
        let count = u32::try_from(vram_runs.len()).map_err(|_| status::INVALID_ARGUMENT)?;
        if count > max_ranges {
            return Ok((0, count));
        }
        for &(phys, len) in vram_runs {
            if out_ranges
                .push(DmabufRange {
                    bar1_offset: phys,
                    size: len,
                })
                .is_none()
            {
                return Err(status::NO_MEMORY);
            }
        }
        return Ok((0, count));
    }
    if !dyn_active || !dyn_live {
        return Err(status::NOT_SUPPORTED);
    }
    if max_ranges == 0 {
        let est = u32::try_from(pieces.0.len().max(1)).map_err(|_| status::INVALID_ARGUMENT)?;
        return Ok((0, est));
    }
    let mut bar1_extents = crate::kernel_vec::AutoKernelVec::new();
    let cookie = map_hybrid_bar1_pieces_with(
        pieces.0.as_slice(),
        dyn_pairs.0.as_slice(),
        true,
        ops,
        &mut bar1_extents.0,
    )?;
    let count = match u32::try_from(bar1_extents.0.len()) {
        Ok(c) => c,
        Err(_) => {
            ops.unmap_dyn(cookie);
            return Err(status::INVALID_ARGUMENT);
        }
    };
    if count > max_ranges {
        ops.unmap_dyn(cookie);
        return Ok((0, count));
    }
    for ext in bar1_extents.0.as_slice() {
        let Some(len) = ext
            .last
            .checked_sub(ext.base)
            .and_then(|d| d.checked_add(1))
        else {
            out_ranges.clear();
            ops.unmap_dyn(cookie);
            return Err(status::INVALID_STATE);
        };
        if out_ranges
            .push(DmabufRange {
                bar1_offset: ext.base,
                size: len,
            })
            .is_none()
        {
            out_ranges.clear();
            ops.unmap_dyn(cookie);
            return Err(status::NO_MEMORY);
        }
    }
    Ok((cookie, count))
}

/// Validates client ownership and resolves `[offset, offset + size)` of one RM video memory
/// handle into BAR1 ranges, one per physically contiguous piece (a non-contiguous allocation
/// has several), for Linux `dma-buf` P2PDMA export. On success the backing is pinned
/// ([`Table::pin_export`]): freeing the handle by any route leaves the frames allocated until
/// [`nv_rs_rmapi_dmabuf_unpin`] drops the pin, as the original's export holds its own reference
/// to the memory. On non-ReBAR GSP-RM GPUs with hybrid dynamic BAR1, the returned ranges are VRAM
/// offsets and `reserved`/`bar1_deferred` are not [`BAR1_PLACED`]: BAR1 placement waits until the
/// first importer map (as stock when `kbusIsStaticBar1Enabled` is false) or CPU mmap (stock
/// divergence SD-34). `ranges`
/// has room for `max_ranges`; when more are needed, nothing is pinned, `num_ranges` says how
/// many and the status is `NV_ERR_BUFFER_TOO_SMALL`.
///
/// [`Table::pin_export`]: nv_rs_core::rmapi::memory::Table::pin_export
///
/// # Safety
/// `node` was initialized; the caller holds `nv_rs_rmapi_lock`; `out` and `pin` are writable;
/// `ranges` is writable for `max_ranges` entries.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rmapi_resolve_dmabuf_object(
    node: *mut Node,
    owner: u64,
    control_owner: u64,
    admin: bool,
    h_client: u32,
    h_memory: u32,
    offset: u64,
    size: u64,
    out: *mut DmabufResolved,
    ranges: *mut DmabufRange,
    max_ranges: u32,
    pin: *mut DmabufPin,
) -> u32 {
    // SAFETY: Caller upholds all pointer and lock preconditions documented on this extern.
    unsafe {
        use nv_rs_core::rmapi::memory::Backing;
        use nv_rs_core::rmapi::status;
        const BUFFER_TOO_SMALL: u32 = 0x02;

        if !valid(node) || out.is_null() || pin.is_null() || (ranges.is_null() && max_ranges != 0) {
            return status::INVALID_ARGUMENT.0;
        }
        if size == 0 || ((offset | size) & 0xfff) != 0 {
            return status::INVALID_ARGUMENT.0;
        }
        let Some(client_owner) = (&*node).server.client_owner(h_client) else {
            return status::INVALID_CLIENT.0;
        };
        let authorized =
            admin || client_owner == owner || (control_owner != 0 && client_owner == control_owner);
        if !authorized {
            return status::INVALID_CLIENT.0;
        }
        let Some(obj) = (&*node).classes.memory.find(h_client, h_memory) else {
            return status::OBJECT_NOT_FOUND.0;
        };
        let Backing::Video {
            offset: vram_offset,
            bytes,
            scatter_id,
            ..
        } = obj.backing
        else {
            return status::NOT_SUPPORTED.0;
        };
        let Some(end_in_obj) = offset.checked_add(size) else {
            return status::INVALID_ARGUMENT.0;
        };
        if end_in_obj > obj.size.min(bytes) {
            return status::INVALID_ARGUMENT.0;
        }
        let Some(gpu_minor) = (&*node).gpus.minor_of(obj.gpu) else {
            return status::INVALID_STATE.0;
        };
        // Coalesce adjacent physically contiguous VRAM pieces first.
        let mut vram_runs = crate::kernel_vec::AutoKernelVec::<(u64, u64)>::new();
        let walk = (&*node)
            .classes
            .memory
            .visit_video_range(&obj, offset, size, |_, phys, len| {
                if phys.checked_add(len).is_none() {
                    return Err(status::INVALID_ARGUMENT);
                }
                let n = vram_runs.0.len();
                if n != 0 {
                    let prev = &mut vram_runs.0.as_mut_slice()[n - 1];
                    if prev.0.checked_add(prev.1) == Some(phys) {
                        prev.1 = prev.1.checked_add(len).ok_or(status::INVALID_ARGUMENT)?;
                        return Ok(());
                    }
                }
                if vram_runs.0.push((phys, len)).is_none() {
                    return Err(status::NO_MEMORY);
                }
                Ok(())
            });
        if let Err(e) = walk {
            return e.0;
        }
        let mut resolved_ranges = crate::kernel_vec::AutoKernelVec::<DmabufRange>::new();
        #[cfg(not(nv_rs_edu_guest))]
        let (dyn_bar1_cookie, count, bar1_deferred) = {
            let Some(g) = crate::ga10x::get(obj.gpu) else {
                let asleep = crate::ga10x::nv_rs_ga10x_asleep(obj.gpu);
                return if asleep { status::BUSY_RETRY.0 } else { status::NOT_SUPPORTED.0 };
            };
            let static_end = g.mem.bar1_mapped;
            // What the ranges mean must not change within one export: `is_active` is fixed while the node lock is
            // held, `is_live` is not (`publish_facts` sets it after dropping that lock).
            let dyn_active = g.dyn_bar1.is_active();
            if dyn_active {
                let bar1 = dmabuf_deferral(vram_runs.0.as_slice(), static_end);
                if bar1 == BAR1_DEFERRED_DYNAMIC && !nv_rs_rmapi_dyn_bar1_is_live(obj.gpu) {
                    return status::NOT_SUPPORTED.0;
                }
                match defer_dmabuf_vram_ranges(
                    vram_runs.0.as_slice(),
                    static_end,
                    max_ranges,
                    &mut resolved_ranges.0,
                ) {
                    Ok(c) => (0u64, c, bar1),
                    Err(e) => return e.0,
                }
            } else {
                let mut ops = GpuHybridBar1Ops(obj.gpu);
                match resolve_dmabuf_bar1_ranges_with(
                    vram_runs.0.as_slice(),
                    static_end,
                    false,
                    false,
                    max_ranges,
                    &mut ops,
                    &mut resolved_ranges.0,
                ) {
                    Ok((cookie, c)) => (cookie, c, BAR1_PLACED),
                    Err(e) => return e.0,
                }
            }
        };
        #[cfg(nv_rs_edu_guest)]
        let (dyn_bar1_cookie, count, bar1_deferred) = {
            let Ok(c) = u32::try_from(vram_runs.0.len()) else {
                return status::INVALID_ARGUMENT.0;
            };
            if c <= max_ranges {
                for &(phys, len) in vram_runs.0.as_slice() {
                    if resolved_ranges
                        .0
                        .push(DmabufRange {
                            bar1_offset: phys,
                            size: len,
                        })
                        .is_none()
                    {
                        return status::NO_MEMORY.0;
                    }
                }
            }
            (0u64, c, BAR1_PLACED)
        };
        ptr::write(
            out,
            DmabufResolved {
                gpu_minor,
                gpu_id: obj.gpu,
                client_owner,
                num_ranges: count,
                reserved: bar1_deferred,
            },
        );
        if count > max_ranges {
            return BUFFER_TOO_SMALL;
        }
        for (idx, r) in resolved_ranges.0.as_slice().iter().enumerate() {
            ptr::write(ranges.add(idx), *r);
        }
        if !(&mut *node).classes.memory.pin_export(obj.gpu, obj.backing) {
            #[cfg(not(nv_rs_edu_guest))]
            if dyn_bar1_cookie != 0 {
                bar1_dynamic_unmap(obj.gpu, dyn_bar1_cookie);
            }
            return status::INSUFFICIENT_RESOURCES.0;
        }
        ptr::write(
            pin,
            DmabufPin {
                gpu: obj.gpu,
                scatter_id,
                offset: vram_offset,
                bytes,
                dyn_bar1_cookie,
                bar1_deferred,
            },
        );
        status::OK.0
    }
}

/// Places deferred dma-buf VRAM pieces into BAR1. Static-prefix pieces keep their 1:1 offset;
/// the rest go through `bar1_dynamic_map_raw` so a full window stays `0x1a`. `vram` holds
/// the pieces from a deferred resolve.
/// On `max_ranges == 0` this probes the needed BAR1 range count without mapping.
///
/// # Safety
/// The caller holds `nv_rs_rmapi_lock`; `vram` is readable for `n` entries; `out` is writable
/// for `max_ranges` entries; `cookie_out` and `num_out` are writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rmapi_dmabuf_bar1_map(
    gpu_id: u32,
    vram: *const DmabufRange,
    n: u32,
    out: *mut DmabufRange,
    max_ranges: u32,
    cookie_out: *mut u64,
    num_out: *mut u32,
) -> u32 {
    #[cfg(nv_rs_edu_guest)]
    {
        let _ = (gpu_id, vram, n, out, max_ranges, cookie_out, num_out);
        nv_rs_core::rmapi::status::NOT_SUPPORTED.0
    }
    // SAFETY: Caller upholds the pointer and lock preconditions documented above.
    #[cfg(not(nv_rs_edu_guest))]
    unsafe {
        use nv_rs_core::rmapi::status;
        const BUFFER_TOO_SMALL: u32 = 0x02;

        if cookie_out.is_null() || num_out.is_null() || (n != 0 && vram.is_null()) {
            return status::INVALID_ARGUMENT.0;
        }
        if max_ranges != 0 && out.is_null() {
            return status::INVALID_ARGUMENT.0;
        }
        let Some(g) = crate::ga10x::get(gpu_id) else {
            return status::NOT_SUPPORTED.0;
        };
        let static_end = g.mem.bar1_mapped;
        let dyn_active = g.dyn_bar1.is_active();
        // Only ranges above the static window need an active, live runtime; the resolver below checks that.
        let dyn_live = dyn_active && nv_rs_rmapi_dyn_bar1_is_live(gpu_id);
        let mut vram_runs = crate::kernel_vec::AutoKernelVec::<(u64, u64)>::new();
        let mut i = 0u32;
        while i < n {
            let r = *vram.add(i as usize);
            if r.size == 0 || ((r.bar1_offset | r.size) & 0xfff) != 0 {
                return status::INVALID_ARGUMENT.0;
            }
            if vram_runs.0.push((r.bar1_offset, r.size)).is_none() {
                return status::NO_MEMORY.0;
            }
            i += 1;
        }
        let mut resolved_ranges = crate::kernel_vec::AutoKernelVec::<DmabufRange>::new();
        let mut ops = GpuHybridBar1Ops(gpu_id);
        let (cookie, count) = match resolve_dmabuf_bar1_ranges_with(
            vram_runs.0.as_slice(),
            static_end,
            dyn_active,
            dyn_live,
            max_ranges,
            &mut ops,
            &mut resolved_ranges.0,
        ) {
            Ok(res) => res,
            Err(e) => return e.0,
        };
        ptr::write(cookie_out, cookie);
        ptr::write(num_out, count);
        if count > max_ranges {
            return BUFFER_TOO_SMALL;
        }
        let mut idx = 0u32;
        while idx < count {
            ptr::write(
                out.add(idx as usize),
                resolved_ranges.0.as_slice()[idx as usize],
            );
            idx += 1;
        }
        status::OK.0
    }
}

/// Releases a BAR1 placement [`nv_rs_rmapi_dmabuf_bar1_map`] took.
///
/// # Safety
/// The caller holds `nv_rs_rmapi_lock`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rmapi_dmabuf_bar1_unmap(gpu_id: u32, cookie: u64) {
    #[cfg(not(nv_rs_edu_guest))]
    bar1_dynamic_unmap(gpu_id, cookie);
    #[cfg(nv_rs_edu_guest)]
    let _ = (gpu_id, cookie);
}

/// Drops a pin [`nv_rs_rmapi_resolve_dmabuf_object`] took, releasing any dynamic BAR1 translation
/// first and then releasing the frames when no memory handle or other pin holds them any more
/// (as a freed handle's release would have).
///
/// # Safety
/// `node` was initialized; the caller holds `nv_rs_rmapi_lock`; `pin` came from a successful
/// resolve and is dropped once.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rmapi_dmabuf_unpin(node: *mut Node, pin: *const DmabufPin) {
    // SAFETY: Caller upholds all pointer and lock preconditions documented on this extern.
    unsafe {
        use nv_rs_core::rmapi::memory::Backing;
        if !valid(node) || pin.is_null() {
            return;
        }
        let p = &*pin;
        let backing = Backing::Video {
            offset: p.offset,
            bytes: p.bytes,
            page: 0,
            pte_kind: 0,
            scatter_id: p.scatter_id,
        };
        let gpu = p.gpu;
        #[cfg(not(nv_rs_edu_guest))]
        if p.dyn_bar1_cookie != 0 {
            bar1_dynamic_unmap(gpu, p.dyn_bar1_cookie);
        }
        let node = &mut *node;
        node.classes.memory.unpin_export(gpu, backing);
        #[cfg(not(nv_rs_edu_guest))]
        nv_rs_core::rmapi::channel::release_video_if_unreferenced(
            &mut node.classes.memory,
            &mut *ptr::addr_of_mut!(LIVE_ENGINES),
            gpu,
            backing,
        );
        #[cfg(nv_rs_edu_guest)]
        if !node.classes.memory.has_backing_ref(gpu, backing) {
            node.classes.memory.release_video_scatter(backing);
        }
    }
}

#[cfg(all(test, not(nv_rs_edu_guest)))]
mod dmabuf_hybrid_bar1_tests {
    use super::*;
    use crate::bar1_dynamic_hw::{DynBar1Io, DynamicBar1Hw};
    use core::cell::RefCell;
    use nv_rs_abi::NvStatus;
    use nv_rs_core::mmu::bar1_dynamic::BAR1_SPARSE_ENTRY;
    use nv_rs_core::mmu::bar2_setup::directory_pointer;
    use std::collections::BTreeMap;

    const MIB: u64 = 1024 * 1024;

    struct MockBar1Io {
        mem: RefCell<BTreeMap<u64, u64>>,
        next_pt: u64,
    }

    impl MockBar1Io {
        fn new() -> Self {
            let mut mem = BTreeMap::new();
            // Pre-populate PDE1[0] -> existing PDE0 at 0x8_0000 (mirrors TU117 static prefix).
            let pde1 = 0x4_0000;
            let pde0 = 0x8_0000;
            mem.insert(pde1, directory_pointer(pde0));
            for slot in 0..256u64 {
                mem.insert(pde0 + slot * 16, BAR1_SPARSE_ENTRY);
                mem.insert(pde0 + slot * 16 + 8, 0);
            }
            Self {
                mem: RefCell::new(mem),
                next_pt: 0x10_0000,
            }
        }
    }

    impl DynBar1Io for MockBar1Io {
        fn hw_live(&self) -> bool {
            true
        }
        fn read64_checked(&self, phys: u64) -> Result<u64, NvStatus> {
            Ok(*self.mem.borrow().get(&phys).unwrap_or(&0))
        }
        fn write64_checked(&self, phys: u64, value: u64) -> Result<(), (NvStatus, bool)> {
            self.mem.borrow_mut().insert(phys, value);
            Ok(())
        }
        fn alloc_pt_page(&mut self) -> Option<u64> {
            let p = self.next_pt;
            self.next_pt += 4096;
            Some(p)
        }
        fn free_pt_page(&mut self, _phys: u64) {}
        fn invalidate_bar1(&self, _pde3: u64) -> Result<(), NvStatus> {
            Ok(())
        }
    }

    struct TestHybridOps {
        io: MockBar1Io,
        hw: DynamicBar1Hw,
        map_calls: usize,
    }

    impl HybridBar1Ops for TestHybridOps {
        fn map_dyn(
            &mut self,
            pairs: &[(u64, u64)],
            out_chunks: &mut crate::kernel_vec::KernelVec<nv_rs_core::rmapi::memory::Extent>,
        ) -> Result<u64, NvStatus> {
            self.map_calls += 1;
            self.hw.map(&mut self.io, pairs, false, true, out_chunks)
        }
        fn unmap_dyn(&mut self, cookie: u64) {
            self.hw.unmap(&self.io, cookie);
        }
    }

    /// The PTE kind UVM maps an object with: the one its allocation recorded, the default kind in the terms of the
    /// mapping GPU.
    #[test]
    fn uvm_maps_system_memory_with_its_pte_kind() {
        use nv_rs_core::{
            gpu::chip_arch::BootId,
            rmapi::memory::{Backing, Object},
        };
        const CLIENT: u32 = 0xc1d0_0001;
        // GPU 1 is run by GSP-RM, GPU 2 is a Volta
        const GSP: u32 = 1;
        const VOLTA: u32 = 2;
        const USER_PAGES: u32 = 0x100;
        let node = test_rmapi_node();
        for gpu in [GSP, VOLTA] {
            // Bit 8 distinguishes pinned pages from ordinary system memory.
            for kind in [0, 1, 6, 0x11, 0xfe, USER_PAGES, USER_PAGES | 1] {
                let backing = if kind & USER_PAGES != 0 {
                    Backing::UserPages {
                        lock: 1,
                        pages: 1,
                        writable: true,
                        gpu_cacheable: false,
                        pte_kind: kind as u8,
                    }
                } else {
                    Backing::System {
                        pages: 1,
                        contiguous: true,
                        cache: 0,
                        gpu_cacheable: false,
                        kernel_mapped: false,
                        shared: false,
                        pte_kind: kind as u8,
                        spilled: false,
                    }
                };
                unsafe { &mut *node.node }
                    .classes
                    .memory
                    .insert(Object {
                        client: CLIENT,
                        handle: gpu << 16 | kind,
                        gpu,
                        size: 0x1000,
                        backing,
                        p2p: 0,
                        device_read_only: false,
                        duped: false,
                    })
                    .unwrap();
            }
        }
        let on = |target: u32, owner: u32, kind: u32| {
            unsafe { lookup_memory(CLIENT, owner << 16 | kind) }
                .unwrap()
                .pte_kind_on(target)
        };
        // GB20x has no depth kinds (memmgrChooseKindZ_GB202)
        for (boot0, z16) in [(0x1640_00a1, 1), (0x1b20_00a1, 6)] {
            crate::ga10x_gsp::with_test_enodev_transport(false, |gsp| {
                gsp.boot_id = BootId::from_pmc_boot(boot0, boot0);
                crate::ga10x::with_test_control_gpu(GSP, gsp, || {
                    // target 0: the mapping GPU is not known, the owner's kind
                    for target in [GSP, 0] {
                        assert_eq!(
                            [0, 1, 6, 0xfe, USER_PAGES, USER_PAGES | 1].map(|k| on(target, GSP, k)),
                            [6, z16, 6, 6, 6, z16],
                            "{boot0:#x} on {target}"
                        );
                    }
                    for target in [VOLTA, 0] {
                        assert_eq!(
                            [0, 0x11, 0xfe, USER_PAGES].map(|k| on(target, VOLTA, k)),
                            [0, 0x11, 0xfe, 0]
                        );
                    }
                    // mapped on the other GPU: only the default kind changes
                    assert_eq!(
                        [0, 0x11, USER_PAGES].map(|k| on(GSP, VOLTA, k)),
                        [6, 0x11, 6]
                    );
                    assert_eq!([0, 6, USER_PAGES].map(|k| on(VOLTA, GSP, k)), [0, 0, 0]);
                    assert_eq!(on(VOLTA, GSP, 1), if z16 == 1 { 1 } else { 0 });
                });
            });
        }
    }

    #[test]
    fn tu117_hybrid_bar1_dmabuf_straddling_dynamic_overlap_and_fragmentation() {
        let mut ops = TestHybridOps {
            io: MockBar1Io::new(),
            hw: DynamicBar1Hw::new(),
            map_calls: 0,
        };
        // TU117 256 MiB BAR1 layout: static 1:1 [0, 72 MiB), dynamic [72 MiB, 255.9 MiB).
        let static_end = 72 * MIB;
        ops.hw
            .init_range(0x1_0000, 0x4_0000, static_end, 256 * MIB, true)
            .expect("init TU117 dynamic BAR1");
        let initial_avail = ops.hw.stats().unwrap().0;

        let mut ranges = crate::kernel_vec::AutoKernelVec::new();

        // 1. Pure static [70 MiB, 72 MiB) uses zero dynamic BAR1.
        let (c0, n0) = resolve_dmabuf_bar1_ranges_with(
            &[(70 * MIB, 2 * MIB)],
            static_end,
            true,
            true,
            4,
            &mut ops,
            &mut ranges.0,
        )
        .expect("pure static export");
        assert_eq!(c0, 0);
        assert_eq!(n0, 1);
        assert_eq!(ops.map_calls, 0);
        assert_eq!(ranges.0.as_slice()[0].bar1_offset, 70 * MIB);
        assert_eq!(ranges.0.as_slice()[0].size, 2 * MIB);
        assert_eq!(ops.hw.stats().unwrap().0, initial_avail);

        // 2. Straddling 4 MiB [70 MiB, 74 MiB): probe pass (max_ranges=0) leaks no cookie.
        let (c_probe, n_probe) = resolve_dmabuf_bar1_ranges_with(
            &[(70 * MIB, 4 * MIB)],
            static_end,
            true,
            true,
            0,
            &mut ops,
            &mut ranges.0,
        )
        .expect("probe pass");
        assert_eq!(c_probe, 0);
        assert_eq!(n_probe, 2);
        assert_eq!(ops.map_calls, 0);
        assert_eq!(ops.hw.stats().unwrap().0, initial_avail);

        // Straddling 4 MiB map pass: dynamic starts at 72 MiB, coalesces with [70, 72) into 1 range.
        let (c1, n1) = resolve_dmabuf_bar1_ranges_with(
            &[(70 * MIB, 4 * MIB)],
            static_end,
            true,
            true,
            n_probe,
            &mut ops,
            &mut ranges.0,
        )
        .expect("straddling 4 MiB export");
        assert_ne!(c1, 0);
        assert_eq!(n1, 1);
        assert_eq!(ranges.0.as_slice()[0].bar1_offset, 70 * MIB);
        assert_eq!(ranges.0.as_slice()[0].size, 4 * MIB);
        assert_eq!(ops.hw.stats().unwrap().0, initial_avail - 2 * MIB);

        // 3. Pure dynamic 4 MiB at 1 GiB + overlapping 1 MiB sub-range at +1 MiB reuses span.
        let (c2, n2) = resolve_dmabuf_bar1_ranges_with(
            &[(1024 * MIB, 4 * MIB)],
            static_end,
            true,
            true,
            4,
            &mut ops,
            &mut ranges.0,
        )
        .expect("pure dynamic 4 MiB export");
        assert_ne!(c2, 0);
        assert_eq!(n2, 1);
        let dyn_base = ranges.0.as_slice()[0].bar1_offset;
        assert!(dyn_base >= static_end);
        let avail_after_c2 = ops.hw.stats().unwrap().0;
        assert_eq!(avail_after_c2, initial_avail - 6 * MIB);

        let (c3, n3) = resolve_dmabuf_bar1_ranges_with(
            &[(1025 * MIB, MIB)],
            static_end,
            true,
            true,
            4,
            &mut ops,
            &mut ranges.0,
        )
        .expect("overlapping 1 MiB sub-range export");
        assert_ne!(c3, 0);
        assert_eq!(n3, 1);
        assert_eq!(ranges.0.as_slice()[0].bar1_offset, dyn_base + MIB);
        assert_eq!(ranges.0.as_slice()[0].size, MIB);
        // Span reuse consumes zero additional BAR1 VA.
        assert_eq!(ops.hw.stats().unwrap().0, avail_after_c2);

        // 4. Overflow (max_ranges too small for 2 non-adjacent segments) unmaps cleanly without leak.
        let (c_ovf, n_ovf) = resolve_dmabuf_bar1_ranges_with(
            &[(70 * MIB, MIB), (1536 * MIB, MIB)],
            static_end,
            true,
            true,
            1,
            &mut ops,
            &mut ranges.0,
        )
        .expect("overflow returns needed count");
        assert_eq!(c_ovf, 0);
        assert_eq!(n_ovf, 2);
        assert_eq!(ops.hw.stats().unwrap().0, avail_after_c2);

        // 5. Refused when dynamic BAR1 runtime is revoked (dyn_live=false).
        let calls_before = ops.map_calls;
        let err = resolve_dmabuf_bar1_ranges_with(
            &[(1536 * MIB, MIB)],
            static_end,
            true,
            false,
            4,
            &mut ops,
            &mut ranges.0,
        );
        assert_eq!(err, Err(nv_rs_core::rmapi::status::NOT_SUPPORTED));
        assert_eq!(ops.map_calls, calls_before);

        // A request larger than the remaining dynamic window fails with 0x1a, not host OOM.
        let err = resolve_dmabuf_bar1_ranges_with(
            &[(2048 * MIB, 200 * MIB)],
            static_end,
            true,
            true,
            8,
            &mut ops,
            &mut ranges.0,
        );
        assert_eq!(err, Err(nv_rs_core::rmapi::status::INSUFFICIENT_RESOURCES));
        assert_eq!(ops.hw.stats().unwrap().0, avail_after_c2);

        // The same full window seen by an RM/CPU map that straddles the static boundary is stock's 0x51.
        let mut pieces = crate::kernel_vec::AutoKernelVec::new();
        let mut dyn_pairs = crate::kernel_vec::AutoKernelVec::new();
        let mut extents = crate::kernel_vec::AutoKernelVec::new();
        split_hybrid_bar1_pairs(
            &[(70 * MIB, 200 * MIB)],
            static_end,
            &mut pieces.0,
            &mut dyn_pairs.0,
        )
        .unwrap();
        let err = map_hybrid_bar1_pieces(
            &mut ops,
            pieces.0.as_slice(),
            dyn_pairs.0.as_slice(),
            false,
            &mut extents.0,
        );
        assert_eq!(err, Err(nv_rs_core::rmapi::status::NO_MEMORY));
        assert_eq!(ops.hw.stats().unwrap().0, avail_after_c2);

        // 6. Unpin releases overlapping and straddling cookies back to full BAR1 availability.
        ops.unmap_dyn(c3);
        assert_eq!(ops.hw.stats().unwrap().0, avail_after_c2);
        ops.unmap_dyn(c2);
        assert_eq!(ops.hw.stats().unwrap().0, initial_avail - 2 * MIB);
        ops.unmap_dyn(c1);
        assert_eq!(ops.hw.stats().unwrap().0, initial_avail);
        ops.hw.clear_and_free();
    }

    /// An export inside the static window is deferred too, so one dma-buf never mixes VRAM offsets with bus
    /// addresses, but it needs no dynamic window: it maps while the runtime is not live, and takes no cookie.
    #[test]
    fn a_static_deferred_export_needs_no_live_dynamic_window() {
        let static_end = 72 * MIB;
        let fits = [(8 * MIB, MIB), (71 * MIB, MIB)];
        assert_eq!(dmabuf_deferral(&fits, static_end), BAR1_DEFERRED_STATIC);
        assert_eq!(
            dmabuf_deferral(&[(8 * MIB, MIB), (71 * MIB, 2 * MIB)], static_end),
            BAR1_DEFERRED_DYNAMIC
        );
        assert_eq!(
            dmabuf_deferral(&[(u64::MAX, 2)], static_end),
            BAR1_DEFERRED_DYNAMIC
        );

        let mut ops = TestHybridOps {
            io: MockBar1Io::new(),
            hw: DynamicBar1Hw::new(),
            map_calls: 0,
        };
        let mut ranges = crate::kernel_vec::AutoKernelVec::new();
        let placed = resolve_dmabuf_bar1_ranges_with(
            &fits,
            static_end,
            true,
            false,
            4,
            &mut ops,
            &mut ranges.0,
        );
        assert_eq!(placed, Ok((0, 2)));
        assert_eq!(ranges.0.as_slice()[1].bar1_offset, 71 * MIB);
        assert_eq!(ops.map_calls, 0);
    }

    /// The map call itself, on a GPU whose dynamic window is not active at all.
    #[test]
    fn a_static_deferred_export_maps_while_dynamic_bar1_is_inactive() {
        use nv_rs_core::rmapi::status;
        const GPU: u32 = 0x100;
        crate::ga10x_gsp::with_test_enodev_transport(false, |gsp| {
            crate::ga10x::with_test_control_gpu(GPU, gsp, || {
                crate::ga10x::get(GPU).unwrap().mem.bar1_mapped = 72 * MIB;
                let map = |bar1_offset| {
                    let vram = DmabufRange {
                        bar1_offset,
                        size: MIB,
                    };
                    let mut out = DmabufRange {
                        bar1_offset: 0,
                        size: 0,
                    };
                    let (mut cookie, mut num) = (u64::MAX, 0);
                    // SAFETY: every pointer names one live local, and the test owns the only GPU slot.
                    let st = unsafe {
                        nv_rs_rmapi_dmabuf_bar1_map(
                            GPU,
                            &vram,
                            1,
                            &mut out,
                            1,
                            &mut cookie,
                            &mut num,
                        )
                    };
                    (st, out.bar1_offset, cookie, num)
                };
                assert_eq!(map(71 * MIB), (status::OK.0, 71 * MIB, 0, 1));
                // A range above the static window still needs the dynamic one.
                assert_eq!(map(72 * MIB).0, status::NOT_SUPPORTED.0);
            })
        });
    }

    #[test]
    fn tu117_deferred_dmabuf_export_does_not_hold_bar1_until_map() {
        let mut ops = TestHybridOps {
            io: MockBar1Io::new(),
            hw: DynamicBar1Hw::new(),
            map_calls: 0,
        };
        let static_end = 72 * MIB;
        ops.hw
            .init_range(0x1_0000, 0x4_0000, static_end, 256 * MIB, true)
            .expect("init TU117 dynamic BAR1");
        let initial_avail = ops.hw.stats().unwrap().0;
        let mut ranges = crate::kernel_vec::AutoKernelVec::new();

        let n = defer_dmabuf_vram_ranges(&[(70 * MIB, 4 * MIB)], static_end, 4, &mut ranges.0)
            .expect("deferred straddling export");
        assert_eq!(n, 2);
        assert_eq!(ops.map_calls, 0);
        assert_eq!(ops.hw.stats().unwrap().0, initial_avail);
        assert_eq!(ranges.0.as_slice()[0].bar1_offset, 70 * MIB);
        assert_eq!(ranges.0.as_slice()[0].size, 2 * MIB);
        assert_eq!(ranges.0.as_slice()[1].bar1_offset, 72 * MIB);
        assert_eq!(ranges.0.as_slice()[1].size, 2 * MIB);

        let (cookie, mapped) = resolve_dmabuf_bar1_ranges_with(
            &[(70 * MIB, 2 * MIB), (72 * MIB, 2 * MIB)],
            static_end,
            true,
            true,
            4,
            &mut ops,
            &mut ranges.0,
        )
        .expect("map-time placement");
        assert_ne!(cookie, 0);
        assert_eq!(mapped, 1);
        assert_eq!(ops.hw.stats().unwrap().0, initial_avail - 2 * MIB);
        ops.unmap_dyn(cookie);
        assert_eq!(ops.hw.stats().unwrap().0, initial_avail);
        ops.hw.clear_and_free();
    }
}

#[cfg(all(test, not(nv_rs_edu_guest)))]
mod live_pdi_tests {
    use super::refresh_live_pdi_from_fuses;
    use nv_rs_core::rmapi::gpu::GpuFacts;

    #[test]
    fn refresh_live_pdi_populates_mapped_chips_and_clears_unmapped_or_faulted() {
        let mut facts = GpuFacts::new(0x1400_00a1, 0x1db5_10de, 0, 0); // GV100
        refresh_live_pdi_from_fuses(&mut facts, &|off| match off {
            0x2_1344 => Some(0x9b0d_ace3),
            0x2_1348 => Some(0x0000_59ab),
            0x2_1358 => Some(0xdead_beef),
            _ => None,
        });
        assert_eq!(facts.gp100_pdi, Some(0x59ab_9b0d_ace3));

        // Faulty high word clears prior PDI instead of keeping stale value.
        refresh_live_pdi_from_fuses(&mut facts, &|off| match off {
            0x2_1344 => Some(0x9b0d_ace3),
            0x2_1348 => Some(0xbadf_1100),
            _ => None,
        });
        assert_eq!(facts.gp100_pdi, None);

        // GP106 reads 0x21344/0x21348, GM200 leaves it cleared.
        let mut gp106 = GpuFacts::new(0x1360_00a1, 0x1c03_10de, 0, 0);
        refresh_live_pdi_from_fuses(&mut gp106, &|off| match off {
            0x2_1344 => Some(0x577c_0e88),
            0x2_1348 => Some(0x0000_2461),
            _ => None,
        });
        assert_eq!(gp106.gp100_pdi, Some(0x2461_577c_0e88));

        let mut gm200 = GpuFacts::new(0x1200_00a1, 0x17c8_10de, 0, 0);
        gm200.gp100_pdi = Some(0x1111_2222_3333);
        refresh_live_pdi_from_fuses(&mut gm200, &|_| Some(0x1234_5678));
        assert_eq!(gm200.gp100_pdi, None);
    }
}

/// `sysConstruct` (620.85.02 `system.c:202-204`) names the RM instance by the wall-clock time of the load in
/// microseconds; `nv_rs_rmapi_init` takes it from `nv_rs_clock_system_time` (7 s and 8 us in the fixture).
#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn init_takes_the_rm_instance_id_from_the_wall_clock() {
    let test_node = test_rmapi_node();
    // SAFETY: `test_rmapi_node` initialized the node and owns it until it is dropped.
    let node = unsafe { &*test_node.node };
    assert_eq!(node.gpus.props.rm_instance_id, 7_000_008);
}

#[cfg(test)]
mod kernel_status_tests {
    use super::kernel_status_is_failure;

    #[test]
    fn only_expected_answers_are_not_failures() {
        assert!(!kernel_status_is_failure(0x29, 0, 0));
        assert!(!kernel_status_is_failure(0x29, 0, 0x57));
        assert!(!kernel_status_is_failure(0x2a, 0x00da_0003, 0x7b));
        // A refused free, and the same statuses from any other op, stay failures.
        assert!(kernel_status_is_failure(0x29, 0, 0x40));
        assert!(kernel_status_is_failure(0x29, 0, 0x7b));
        assert!(kernel_status_is_failure(0x2b, 0xc570, 0x57));
        assert!(kernel_status_is_failure(0x2a, 0x00da_0003, 0x57));
        assert!(kernel_status_is_failure(0x2a, 0x00da_0004, 0x7b));
    }
}

#[cfg(all(test, not(nv_rs_edu_guest)))]
mod version_lock_tests {
    use super::*;
    use core::sync::atomic::{AtomicUsize, Ordering};
    use nv_rs_core::gpu::gsp_rpc::GspAbiVersion;
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    const PROBE_WAIT_TIMEOUT: Duration = Duration::from_secs(5);

    /// Bounded two-way rendezvous for pausing a worker inside `auto_default_version_for_abi`
    /// without risking an unbounded `Barrier::wait()` hang on regression.
    struct ProbeGate {
        state: Mutex<(bool, bool)>,
        cv: Condvar,
    }

    impl ProbeGate {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new((false, false)),
                cv: Condvar::new(),
            })
        }

        fn lock_state(&self) -> std::sync::MutexGuard<'_, (bool, bool)> {
            self.state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        }

        fn wait_until(
            &self,
            mut st: std::sync::MutexGuard<'_, (bool, bool)>,
            ready: impl Fn(&(bool, bool)) -> bool,
            label: &str,
            what: &str,
        ) {
            let deadline = Instant::now() + PROBE_WAIT_TIMEOUT;
            while !ready(&st) {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    panic!("{label}: timed out waiting for {what}");
                };
                let (next, res) = self
                    .cv
                    .wait_timeout(st, rem)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                st = next;
                if res.timed_out() && !ready(&st) {
                    panic!("{label}: timed out waiting for {what}");
                }
            }
        }

        fn worker_pause(&self, label: &str) {
            let mut st = self.lock_state();
            st.0 = true;
            self.cv.notify_all();
            self.wait_until(st, |s| s.1, label, "coordinator to release probe");
        }

        fn wait_entered(&self, label: &str) {
            let st = self.lock_state();
            self.wait_until(st, |s| s.0, label, "worker to enter probe");
        }

        fn release(&self) {
            let mut st = self.lock_state();
            st.1 = true;
            self.cv.notify_all();
        }
    }

    /// Joins a spawned probe worker on drop (after releasing its gate) so even a panicking
    /// coordinator assertion never leaves a detached worker racing against `VersionTestGuard::drop`.
    struct ProbeWorkerGuard {
        gate: Arc<ProbeGate>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl ProbeWorkerGuard {
        fn spawn(gate: &Arc<ProbeGate>, f: impl FnOnce() + Send + 'static) -> Self {
            Self {
                gate: Arc::clone(gate),
                handle: Some(std::thread::spawn(f)),
            }
        }

        fn release_and_join(mut self) {
            self.gate.release();
            if let Some(handle) = self.handle.take() {
                handle.join().expect("probe worker panicked");
            }
        }
    }

    impl Drop for ProbeWorkerGuard {
        fn drop(&mut self) {
            self.gate.release();
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    /// Installs a `TEST_AUTO_PROBE_HOOK` that pauses the first probe matching `target_abi`
    /// (recording total probe invocations in the returned counter).
    fn install_probe_pause_on_abi(
        target_abi: GspAbiVersion,
        label: &'static str,
    ) -> (Arc<ProbeGate>, Arc<AtomicUsize>) {
        let gate = ProbeGate::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let hook_gate = Arc::clone(&gate);
        let hook_calls = Arc::clone(&calls);
        *TEST_AUTO_PROBE_HOOK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::new(move |abi| {
            let n = hook_calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 && abi == target_abi {
                hook_gate.worker_pause(label);
            }
        }));
        (gate, calls)
    }

    static VERSION_TEST_SERIAL: Mutex<()> = Mutex::new(());

    struct VersionTestGuard {
        _serial: std::sync::MutexGuard<'static, ()>,
        saved_abi: GspAbiVersion,
        saved_auto: bool,
        saved_configured: [u8; 64],
        saved_configured_len: usize,
        saved_override: [u8; 64],
        saved_override_len: usize,
    }

    impl VersionTestGuard {
        fn enter() -> Self {
            let _serial = VERSION_TEST_SERIAL
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let (
                saved_abi,
                saved_auto,
                saved_configured,
                saved_configured_len,
                saved_override,
                saved_override_len,
            ) = {
                let _ver = VersionLockGuard::acquire();
                let mut cfg = [0u8; 64];
                let cfg_len = nv_rs_core::rmapi::client::copy_configured_driver_version(&mut cfg);
                let mut ovr = [0u8; 64];
                let ovr_len = nv_rs_core::rmapi::client::copy_driver_version(&mut ovr);
                (
                    crate::gsp_bringup::gsp_abi(),
                    nv_rs_core::rmapi::client::is_auto_driver_version(),
                    cfg,
                    cfg_len,
                    ovr,
                    ovr_len,
                )
            };
            TEST_FIRMWARE_PROBES.store(0, Ordering::Relaxed);
            TEST_GA10X_GSP_ENABLED_OVERRIDE.store(-1, Ordering::Release);
            TEST_FW_196_ONLY.store(false, Ordering::Release);
            *TEST_AUTO_PROBE_HOOK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
            Self {
                _serial,
                saved_abi,
                saved_auto,
                saved_configured,
                saved_configured_len,
                saved_override,
                saved_override_len,
            }
        }
    }

    impl Drop for VersionTestGuard {
        fn drop(&mut self) {
            *TEST_AUTO_PROBE_HOOK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
            TEST_FW_196_ONLY.store(false, Ordering::Release);
            TEST_GA10X_GSP_ENABLED_OVERRIDE.store(-1, Ordering::Release);
            let _ver = VersionLockGuard::acquire();
            crate::gsp_bringup::set_gsp_abi(self.saved_abi);
            VERSION_CONFIG_GEN.fetch_add(1, Ordering::Relaxed);
            nv_rs_core::rmapi::client::set_auto_driver_version(self.saved_auto);
            nv_rs_core::rmapi::client::set_configured_driver_version(
                &self.saved_configured[..self.saved_configured_len],
            );
            nv_rs_core::rmapi::client::set_driver_version_override(
                &self.saved_override[..self.saved_override_len],
            );
        }
    }

    fn set_version_bytes(raw: &[u8]) {
        // SAFETY: `raw` is a live Rust byte slice valid for `raw.len()` readable bytes.
        unsafe { nv_rs_rmapi_set_driver_version(raw.as_ptr(), raw.len()) };
    }

    fn get_version_vec() -> std::vec::Vec<u8> {
        let mut ver = [0u8; 64];
        // SAFETY: `ver` is a stack-allocated 64-byte writable buffer valid for `ver.len()` bytes.
        let n = unsafe { nv_rs_rmapi_get_driver_version(ver.as_mut_ptr(), ver.len()) };
        ver[..n].to_vec()
    }

    #[test]
    fn set_driver_version_and_gsp_abi_probe_firmware_outside_version_lock() {
        let _guard = VersionTestGuard::enter();
        assert!(nv_rs_rmapi_set_gsp_abi(580));

        // Explicit version does not probe firmware and leaves auto mode off.
        // Measure the delta across the explicit setter so inherited auto mode during the
        // `nv_rs_rmapi_set_gsp_abi(580)` setup call cannot pollute the assertion.
        let probes_before_explicit = TEST_FIRMWARE_PROBES.load(Ordering::Relaxed);
        set_version_bytes(b"580.178.04");
        assert_eq!(
            TEST_FIRMWARE_PROBES.load(Ordering::Relaxed),
            probes_before_explicit,
            "explicit driver_version must not probe firmware"
        );
        assert!(!TEST_VERSION_LOCK_HELD.with(|held| held.get()));

        // Auto mode with 580.196.07-only firmware probes outside the lock and picks 580.196.07.
        TEST_GA10X_GSP_ENABLED_OVERRIDE.store(1, Ordering::Release);
        TEST_FW_196_ONLY.store(true, Ordering::Release);
        set_version_bytes(b"auto");
        let after_196 = TEST_FIRMWARE_PROBES.load(Ordering::Relaxed);
        assert!(after_196 > 0, "auto driver_version should probe firmware");
        assert_eq!(get_version_vec(), b"580.196.07");
        assert!(!TEST_VERSION_LOCK_HELD.with(|held| held.get()));

        // Reconfiguring GSP ABI in auto mode also probes firmware outside VersionLockGuard.
        TEST_FW_196_ONLY.store(false, Ordering::Release);
        assert!(nv_rs_rmapi_set_gsp_abi(620));
        assert!(
            TEST_FIRMWARE_PROBES.load(Ordering::Relaxed) > after_196,
            "set_gsp_abi in auto mode should re-probe firmware outside version lock"
        );
        assert_eq!(get_version_vec(), b"580.178.04");

        // With `ga10x_gsp` disabled, ABI 580 and ABI 620 resolve distinct auto defaults.
        TEST_GA10X_GSP_ENABLED_OVERRIDE.store(0, Ordering::Release);
        assert!(nv_rs_rmapi_set_gsp_abi(620));
        assert_eq!(get_version_vec(), b"620.85.02");
        assert!(nv_rs_rmapi_set_gsp_abi(580));
        assert_eq!(get_version_vec(), b"580.178.04");
        assert!(!TEST_VERSION_LOCK_HELD.with(|held| held.get()));
    }

    #[test]
    fn set_driver_version_auto_retries_after_concurrent_gsp_abi_switch() {
        let _guard = VersionTestGuard::enter();
        // Use distinct ABI defaults: R580 -> 580.178.04, R620 -> 620.85.02.
        TEST_GA10X_GSP_ENABLED_OVERRIDE.store(0, Ordering::Release);
        assert!(nv_rs_rmapi_set_gsp_abi(580));
        set_version_bytes(b"580.178.04");

        let (gate, probe_calls) =
            install_probe_pause_on_abi(GspAbiVersion::R580, "auto_retry_abi_switch");

        // Thread A resolves `auto` starting from explicit mode + ABI 580.
        // Declared after `_guard` so `ProbeWorkerGuard::drop` always releases and joins
        // Thread A before `VersionTestGuard::drop` restores shared state, even on panic.
        let worker = ProbeWorkerGuard::spawn(&gate, || {
            set_version_bytes(b"auto");
        });

        // Wait until Thread A is paused inside its unlocked ABI-580 probe, then
        // switch ABI to 620 on Thread B (which observes explicit mode and returns
        // without re-probing) before letting Thread A resume.
        gate.wait_entered("auto_retry_abi_switch");
        assert!(nv_rs_rmapi_set_gsp_abi(620));
        worker.release_and_join();

        assert_eq!(
            probe_calls.load(Ordering::SeqCst),
            2,
            "stale ABI-580 auto probe must retry after concurrent set_gsp_abi(620)"
        );
        assert_eq!(crate::gsp_bringup::gsp_abi(), GspAbiVersion::R620);
        assert!(nv_rs_core::rmapi::client::is_auto_driver_version());
        assert_eq!(get_version_vec(), b"620.85.02");
    }

    #[test]
    fn uvm_open_reads_the_callers_610_libcuda_when_no_negotiation_arrived() {
        // A 610.43.03 libcuda can open /dev/nvidia-uvm before its 0x101 probe (or without one):
        // with driver_version=auto and strict off, the UVM file open must take 610 from the
        // caller's mapped libcuda.so.<ver> instead of the booted fallback.
        let _guard = VersionTestGuard::enter();
        let _node = test_rmapi_node();
        set_version_bytes(b"auto");
        assert!(nv_rs_core::rmapi::client::is_auto_driver_version());
        assert!(!nv_rs_core::rmapi::client::global_version_store().is_strict_check());
        let ver = b"610.43.03";
        let other = b"595.44.02";
        unsafe {
            nv_rs_rmapi_node_lock();
            let caller = negotiated_major_for_pid(4242, ver.as_ptr(), ver.len());
            let unsupported = negotiated_major_for_pid(4242, other.as_ptr(), other.len());
            let fallback = negotiated_major_for_pid(4242, ptr::null(), 0);
            nv_rs_rmapi_node_unlock();
            assert_eq!(caller, Some(610));
            assert_eq!(unsupported, fallback);
            assert_ne!(fallback, Some(610));
        }
    }

    #[test]
    fn set_driver_version_auto_retries_and_linearizes_after_concurrent_explicit_version() {
        let _guard = VersionTestGuard::enter();
        TEST_GA10X_GSP_ENABLED_OVERRIDE.store(0, Ordering::Release);
        assert!(nv_rs_rmapi_set_gsp_abi(620));
        set_version_bytes(b"auto");
        assert_eq!(get_version_vec(), b"620.85.02");

        let (gate, probe_calls) =
            install_probe_pause_on_abi(GspAbiVersion::R620, "auto_retry_explicit_ver");

        // Thread A calls `set_driver_version("auto")` and pauses inside its unlocked probe.
        let worker = ProbeWorkerGuard::spawn(&gate, || {
            set_version_bytes(b"auto");
        });

        // Thread B concurrently writes an explicit driver version, bumping VERSION_CONFIG_GEN.
        // Because Thread A is a direct `set_driver_version("auto")` call, it detects the
        // generation change, retries outside the lock, and linearizes cleanly after Thread B.
        gate.wait_entered("auto_retry_explicit_ver");
        set_version_bytes(b"580.178.04");
        assert!(!nv_rs_core::rmapi::client::is_auto_driver_version());
        assert_eq!(get_version_vec(), b"580.178.04");
        worker.release_and_join();

        assert_eq!(
            probe_calls.load(Ordering::SeqCst),
            2,
            "auto setter must retry after concurrent explicit version publication"
        );
        assert_eq!(crate::gsp_bringup::gsp_abi(), GspAbiVersion::R620);
        assert!(nv_rs_core::rmapi::client::is_auto_driver_version());
        assert_eq!(get_version_vec(), b"620.85.02");
    }

    #[test]
    fn set_gsp_abi_skips_stale_publish_after_concurrent_gsp_abi_switch() {
        let _guard = VersionTestGuard::enter();
        TEST_GA10X_GSP_ENABLED_OVERRIDE.store(0, Ordering::Release);
        assert!(nv_rs_rmapi_set_gsp_abi(620));
        set_version_bytes(b"auto");
        assert_eq!(get_version_vec(), b"620.85.02");

        let (gate, _calls) = install_probe_pause_on_abi(GspAbiVersion::R580, "stale_abi_switch");

        // Thread A switches to ABI 580 and pauses inside its unlocked probe.
        let worker = ProbeWorkerGuard::spawn(&gate, || {
            assert!(nv_rs_rmapi_set_gsp_abi(580));
        });

        // While Thread A holds stale ABI-580 resolution, Thread B switches to ABI 620
        // and publishes 620.85.02 to completion.
        gate.wait_entered("stale_abi_switch");
        assert!(nv_rs_rmapi_set_gsp_abi(620));
        assert_eq!(get_version_vec(), b"620.85.02");
        worker.release_and_join();

        // Thread A must detect the generation mismatch and NOT overwrite 620.85.02.
        assert_eq!(crate::gsp_bringup::gsp_abi(), GspAbiVersion::R620);
        assert!(nv_rs_core::rmapi::client::is_auto_driver_version());
        assert_eq!(get_version_vec(), b"620.85.02");
    }

    #[test]
    fn a_request_without_room_runs_again_with_its_original_arguments() {
        use nv_rs_core::rmapi::gpu::Shortfall;
        // The free memory is enough; memory moves for it; nothing can move.
        for (short, moved) in [(false, 0), (true, 1), (true, 0)] {
            let rm = test_rmapi_node();
            let node = rm.node;
            let (mut top, mut params) = ([7u8; 48], [9u8; 128]);
            let (top_at, params_at) = (top.as_mut_ptr(), params.as_mut_ptr());
            let runs = core::cell::Cell::new(0);
            let run = || unsafe {
                runs.set(runs.get() + 1);
                let (top, params) = (block(top_at, 48), block(params_at, 128));
                assert!(top.iter().all(|&b| b == 7) && params.iter().all(|&b| b == 9));
                top[40] = runs.get();
                params[64] = runs.get();
                let last = short && moved == 0 && runs.get() == 2;
                assert_eq!((*node).classes.hold_spill, !last, "only the run after nothing moved may spill");
                if short && runs.get() == 1 {
                    (*node).classes.shortfall = Some(Shortfall { gpu: 1, client: 2, parent: 3, bytes: 4096 });
                }
                i32::from(runs.get())
            };
            // The driver's lock is free while others' memory moves: another request with other arguments comes in between.
            let mut evicts = 0;
            let evict = |_, (_, _)| {
                evicts += 1;
                let (mut top, mut params) = ([1u8; 48], [2u8; 128]);
                let (top, params) = ((top.as_mut_ptr(), 48), (params.as_mut_ptr(), 128));
                assert_eq!(unsafe { with_mapped_eviction(node, top, params, || 0, |_, _| (0, 0)) }, 0);
                (moved, u64::from(moved) * 4096)
            };
            let result = unsafe { with_mapped_eviction(node, (top_at, 48), (params_at, 128), run, evict) };
            assert_eq!(evicts, i32::from(short));
            let expected = if short { 2 } else { 1 };
            assert_eq!((result, runs.get()), (i32::from(expected), expected));
            assert_eq!((top[40], params[64]), (expected, expected));
            assert!(unsafe { !(*node).classes.hold_spill && (*node).classes.shortfall.is_none() });
        }
    }

    #[test]
    fn a_request_that_never_fits_moves_no_more_than_it_asks_for() {
        use nv_rs_core::rmapi::gpu::Shortfall;
        let rm = test_rmapi_node();
        let node = rm.node;
        let (mut top, mut params) = ([7u8; 48], [9u8; 128]);
        let run = || unsafe {
            if (*node).classes.hold_spill {
                (*node).classes.shortfall = Some(Shortfall { gpu: 1, client: 2, parent: 3, bytes: 3 * 4096 });
            }
            81
        };
        let mut evicts = 0;
        let evict = |_, most| {
            assert_eq!(most, (MAPPED_MOVES_MAX - evicts, (3 - u64::from(evicts)) * 4096));
            evicts += 1;
            (1, 4096)
        };
        let (top, params) = ((top.as_mut_ptr(), 48), (params.as_mut_ptr(), 128));
        assert_eq!(unsafe { with_mapped_eviction(node, top, params, run, evict) }, 81);
        assert_eq!(evicts, 3);
    }

    #[test]
    fn set_gsp_abi_skips_stale_publish_after_concurrent_explicit_version() {
        let _guard = VersionTestGuard::enter();
        TEST_GA10X_GSP_ENABLED_OVERRIDE.store(0, Ordering::Release);
        assert!(nv_rs_rmapi_set_gsp_abi(580));
        set_version_bytes(b"auto");
        assert_eq!(get_version_vec(), b"580.178.04");

        let (gate, _calls) = install_probe_pause_on_abi(GspAbiVersion::R620, "stale_explicit_ver");

        let worker = ProbeWorkerGuard::spawn(&gate, || {
            assert!(nv_rs_rmapi_set_gsp_abi(620));
        });

        gate.wait_entered("stale_explicit_ver");
        set_version_bytes(b"580.178.04");
        worker.release_and_join();

        assert_eq!(crate::gsp_bringup::gsp_abi(), GspAbiVersion::R620);
        assert!(!nv_rs_core::rmapi::client::is_auto_driver_version());
        assert_eq!(get_version_vec(), b"580.178.04");
    }

    #[test]
    fn set_gsp_abi_paused_probe_keeps_readers_unblocked_and_converges_after_commit() {
        let _guard = VersionTestGuard::enter();
        TEST_GA10X_GSP_ENABLED_OVERRIDE.store(0, Ordering::Release);
        assert!(nv_rs_rmapi_set_gsp_abi(620));
        set_version_bytes(b"auto");
        assert_eq!(get_version_vec(), b"620.85.02");

        let (gate, _calls) = install_probe_pause_on_abi(GspAbiVersion::R580, "paused_probe_reader");

        let worker = ProbeWorkerGuard::spawn(&gate, || {
            assert!(nv_rs_rmapi_set_gsp_abi(580));
        });

        // While the writer is paused inside its unlocked firmware probe, `VersionLockGuard`
        // is not held: readers must complete immediately without blocking, observing the
        // updated ABI alongside the prior committed automatic version until commit.
        gate.wait_entered("paused_probe_reader");
        assert_eq!(crate::gsp_bringup::gsp_abi(), GspAbiVersion::R580);
        assert_eq!(
            get_version_vec(),
            b"620.85.02",
            "reader during paused ABI-switch probe must stay unblocked and see the prior committed version"
        );
        worker.release_and_join();

        assert_eq!(crate::gsp_bringup::gsp_abi(), GspAbiVersion::R580);
        assert!(nv_rs_core::rmapi::client::is_auto_driver_version());
        assert_eq!(get_version_vec(), b"580.178.04");
    }
}

#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
mod vbios_prom_test_support {
    pub(super) fn put_u32(buf: &mut [u8], off: usize, value: u32) {
        let bytes = value.to_le_bytes();
        buf[off..off + 4].copy_from_slice(&bytes);
    }

    pub(super) fn prom_token(buf: &mut [u8], off: usize, id: u8, version: u8, size: u16, ptr: u16) {
        buf[off] = id;
        buf[off + 1] = version;
        let size = size.to_le_bytes();
        buf[off + 2] = size[0];
        buf[off + 3] = size[1];
        let ptr = ptr.to_le_bytes();
        buf[off + 4] = ptr[0];
        buf[off + 5] = ptr[1];
    }
}

#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn read_vbios_facts_populates_turing_quadro_power_ecc_and_sku() {
    use crate::rmapi_node::vbios_prom_test_support::{prom_token, put_u32};

    // 4 KiB synthetic VBIOS image: BIT header at 0x100 with tokens B, P and i.
    let mut prom = [0u8; 0x1000];
    prom[0x100..0x106].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0]);
    prom[0x108] = 12;
    prom[0x109] = 6;
    prom[0x10a] = 3;
    prom_token(&mut prom, 0x10c, b'B', 0, 0, 0x200);
    prom_token(&mut prom, 0x112, b'P', 2, 0x9c, 0x300);
    prom_token(&mut prom, 0x118, b'i', 2, 0x60, 0x500);
    let mut sum = 0u8;
    for byte in &prom[0x100..0x10b] {
        sum = sum.wrapping_add(*byte);
    }
    prom[0x10b] = 0u8.wrapping_sub(sum);

    // BIOSDATA data: version + OEM byte.
    put_u32(&mut prom, 0x200, 0x0102_0304);
    prom[0x204] = 0x02;

    // BIT 'P' v2 data slot 0x2c -> PWR_POLICY table 3.x at 0x400.
    put_u32(&mut prom, 0x300 + 0x2c, 0x400);
    prom[0x400] = 0x30;
    prom[0x401] = 0x0b;
    prom[0x402] = 14;
    prom[0x403] = 1;
    prom[0x40a] = 0;
    put_u32(&mut prom, 0x40b + 2, 150_000);
    put_u32(&mut prom, 0x40b + 6, 260_000);
    put_u32(&mut prom, 0x40b + 10, 260_000);

    // BIT 'i' v2 data: ECC gate byte 0x43 = 1, chip SKU "1E3".
    prom[0x500 + 0x30] = b'1';
    prom[0x500 + 0x31] = b'E';
    prom[0x500 + 0x32] = b'3';
    prom[0x500 + 0x43] = 1;

    let rd = |addr: u64| -> u32 {
        let Some(off) = addr.checked_sub(0x30_0000) else {
            return 0;
        };
        let off = off as usize;
        if off + 4 <= prom.len() {
            u32::from_le_bytes([prom[off], prom[off + 1], prom[off + 2], prom[off + 3]])
        } else {
            0
        }
    };

    let gpu_id = 0xec00_0e30u32;
    let mut facts =
        nv_rs_core::rmapi::gpu::GpuFacts::new(0x1620_00a1, 0x1e30_10de, 0x12ba_10de, 0xa1);
    let expected_limits = nv_rs_core::rmapi::nvml_ctrl::PwrLimits {
        min_mw: 150_000,
        default_mw: 260_000,
        max_mw: 260_000,
    };
    let try_rd = |addr: u64| -> Option<u32> { Some(rd(addr)) };
    // An earlier envelope in the slot must survive the read itself: the reader returns the
    // PWR_POLICY limits, and the caller publishes them with apply_vbios_power_limits.
    let prior_limits = nv_rs_core::rmapi::nvml_ctrl::PwrLimits {
        min_mw: 100_000,
        default_mw: 200_000,
        max_mw: 250_000,
    };
    set_gpu_vbios_power_limits(
        gpu_id,
        prior_limits.min_mw,
        prior_limits.default_mw,
        prior_limits.max_mw,
    );
    // SAFETY: host test invokes `read_vbios_facts` with mock closures and null `pci` (PROM has valid 'B' token so ACPI fallback is unused).
    let (bios, power_limits) = unsafe {
        read_vbios_facts(
            core::ptr::null_mut(),
            &mut facts,
            rd,
            try_rd,
            true,
            None,
            None,
            None,
        )
    };
    assert_eq!(bios, Some((0x0102_0304, 0x02)));
    assert_eq!(facts.vbios_ecc_capable, Some(true));
    assert_eq!(facts.vbios_chip_sku, *b"1E3\0");
    assert_eq!(power_limits, Some(expected_limits));
    assert_eq!(
        facts.vbios_pwr_limits, None,
        "the read does not publish the envelope"
    );
    assert_eq!(
        gpu_vbios_power_limits(gpu_id),
        Some(prior_limits),
        "the read does not change the power-limit slot"
    );
    apply_vbios_power_limits(&mut facts, gpu_id, power_limits);
    assert_eq!(facts.power_limit_mw, 260_000);
    assert_eq!(facts.vbios_pwr_limits, Some(expected_limits));
    assert_eq!(gpu_vbios_power_limits(gpu_id), Some(expected_limits));
    assert!(!facts.vbios_pwr_limits_not_tgp);

    // No TGP policy (index 0xff): the index at header byte 0x0d gives the limits, and the facts
    // tell the two apart.
    prom[0x401] = 0x0e;
    prom[0x40a..0x40e].copy_from_slice(&[0xff, 0xff, 0xff, 0]);
    prom[0x40e] = 0x0a;
    put_u32(&mut prom, 0x40e + 2, 1);
    put_u32(&mut prom, 0x40e + 6, 5_001_000);
    put_u32(&mut prom, 0x40e + 10, 5_001_000);
    let rd = |addr: u64| -> u32 {
        addr.checked_sub(0x30_0000)
            .and_then(|off| prom.get(off as usize..off as usize + 4))
            .map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    let pci = core::ptr::null_mut();
    let try_rd = |addr: u64| -> Option<u32> { Some(rd(addr)) };
    let (_, limits) =
        // SAFETY: host unit test calls `read_vbios_facts` with a null `pci` token and mock closures.
        unsafe { read_vbios_facts(pci, &mut facts, rd, try_rd, true, None, None, None) };
    assert_eq!(limits.map(|l| l.default_mw), Some(5_001_000));
    assert!(facts.vbios_pwr_limits_not_tgp);
    // The mark goes with the limits when the next read finds nothing.
    let none = |_: u64| -> Option<u32> { None };
    let (_, limits) =
        // SAFETY: host unit test calls `read_vbios_facts` with a null `pci` token and mock closures.
        unsafe { read_vbios_facts(pci, &mut facts, |_| 0, none, true, None, None, None) };
    assert_eq!(limits, None);
    assert!(!facts.vbios_pwr_limits_not_tgp);

    // A legacy GPU starts again and its VBIOS read fails: such limits leave the facts and the
    // slot together, so no power control can bring them back without the mark.
    let mut facts = nv_rs_core::rmapi::gpu::GpuFacts::new(0x1170_00a2, 0x139b_10de, 0, 0xa1);
    // SAFETY: the test GPU has no PCI handle to use, and the facts are the test's own.
    unsafe { read_legacy_vbios_facts(pci, &mut facts, gpu_id, rd, try_rd, None, None, None) };
    assert!(facts.vbios_pwr_limits_not_tgp && facts.vbios_pwr_limits.is_some());
    assert_eq!(gpu_vbios_power_limits(gpu_id), facts.vbios_pwr_limits);
    // SAFETY: the test GPU has no PCI handle to use, and the facts are the test's own.
    unsafe { read_legacy_vbios_facts(pci, &mut facts, gpu_id, |_| 0, none, None, None, None) };
    assert!(!facts.vbios_pwr_limits_not_tgp && facts.vbios_pwr_limits.is_none());
    assert_eq!(gpu_vbios_power_limits(gpu_id), None);

    // All indices 0xff: a Maxwell or Pascal GPU has no limit. GV100 keeps the fallback for its
    // governor, and so does a GPU whose VBIOS read fails, also after a read that worked.
    prom[0x401] = 0x1e;
    prom[0x40d] = 0xff;
    let rd = |addr: u64| -> u32 {
        addr.checked_sub(0x30_0000)
            .and_then(|off| prom.get(off as usize..off as usize + 4))
            .map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    let try_rd = |addr: u64| -> Option<u32> { Some(rd(addr)) };
    let table_fails = |addr: u64| (addr & !0xff != 0x30_0400).then(|| rd(addr));
    for (boot0, device, expected) in [
        (0x1170_00a2, 0x139b_10de, true),
        (0x1370_00a1, 0x1c82_10de, true),
        (0x1400_00a1, 0x1db5_10de, false),
        (0x1620_00a1, 0x1e30_10de, false),
    ] {
        let mut facts = nv_rs_core::rmapi::gpu::GpuFacts::new(boot0, device, 0, 0xa1);
        let (_, limits) =
            // SAFETY: the test GPU has no PCI handle to use, and the facts are the test's own.
            unsafe { read_vbios_facts(pci, &mut facts, rd, try_rd, false, None, None, None) };
        assert_eq!((limits, facts.vbios_no_pwr_limit), (None, expected));
        assert_eq!(facts.pwr_limits().default_mw, if device == 0x1e30_10de { 260_000 } else { 300_000 });
        // SAFETY: the test GPU has no PCI handle to use, and the facts are the test's own.
        unsafe { read_vbios_facts(pci, &mut facts, rd, table_fails, false, None, None, None) };
        assert!(!facts.vbios_no_pwr_limit);
    }
    nv_rs_rmapi_gpu_release_power_slot(gpu_id);
    assert_eq!(gpu_vbios_power_limits(gpu_id), None);
}

#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn read_vbios_facts_reads_runtime_perf_spec_without_bios_version() {
    use crate::rmapi_node::vbios_prom_test_support::{prom_token, put_u32};
    use nv_rs_core::rmapi::nvml_ctrl::PerfTestSpec;

    // 4 KiB synthetic VBIOS image: BIT header at 0x100 with only a 'P' token, so
    // `read_prom_bios_version` finds no 'B' version but the PERF TEST SPEC is valid.
    let mut prom = [0u8; 0x1000];
    prom[0x100..0x106].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0]);
    prom[0x108] = 12;
    prom[0x109] = 6;
    prom[0x10a] = 1;
    prom_token(&mut prom, 0x10c, b'P', 2, 0x48, 0x300);
    let mut sum = 0u8;
    for byte in &prom[0x100..0x10b] {
        sum = sum.wrapping_add(*byte);
    }
    prom[0x10b] = 0u8.wrapping_sub(sum);
    // BIT 'P' dword 17 -> PERF TEST SPEC table at 0x400 in the 13-byte layout.
    put_u32(&mut prom, 0x300 + 0x44, 0x400);
    prom[0x401] = 13;
    prom[0x402] = 0x12;
    prom[0x403] = 0x56;
    prom[0x404] = 0x34;
    put_u32(&mut prom, 0x405, 0x89ab_cdef);
    prom[0x409..0x40d].copy_from_slice(&[1, 2, 3, 4]);

    let rd = |addr: u64| -> u32 {
        let Some(off) = addr.checked_sub(0x30_0000) else {
            return 0;
        };
        let off = off as usize;
        if off + 4 <= prom.len() {
            u32::from_le_bytes([prom[off], prom[off + 1], prom[off + 2], prom[off + 3]])
        } else {
            0
        }
    };
    let try_rd = |addr: u64| -> Option<u32> { Some(rd(addr)) };

    let mut expected = [0u8; 20];
    expected[1] = 0x12;
    expected[4] = 0x56;
    expected[5] = 0x34;
    expected[8..12].copy_from_slice(&0x89ab_cdefu32.to_le_bytes());
    expected[12..16].copy_from_slice(&[1, 2, 3, 4]);
    let expected = PerfTestSpec { reply: expected };
    let stale = PerfTestSpec { reply: [0xaa; 20] };

    // Runtime activation (GSP path): the independent PROM spec read still runs and
    // replaces an earlier activation's record even without a readable 'B' version.
    let mut runtime_facts =
        nv_rs_core::rmapi::gpu::GpuFacts::new(0x1600_00a1, 0x1f82_10de, 0x0000_10de, 0xa1);
    runtime_facts.perf_test_spec = Some(stale);
    // A prior envelope in the slot is neither replaced nor cleared by the read; the caller's
    // apply clears it when the PROM has no PWR_POLICY.
    let prior_limits = nv_rs_core::rmapi::nvml_ctrl::PwrLimits {
        min_mw: 100_000,
        default_mw: 200_000,
        max_mw: 250_000,
    };
    set_gpu_vbios_power_limits(
        0xec00_0f82,
        prior_limits.min_mw,
        prior_limits.default_mw,
        prior_limits.max_mw,
    );
    // SAFETY: host test invokes `read_vbios_facts` with mock closures and null `pci` (no ACPI ROM image configured).
    let (bios, power_limits) = unsafe {
        read_vbios_facts(
            core::ptr::null_mut(),
            &mut runtime_facts,
            rd,
            try_rd,
            true,
            None,
            None,
            None,
        )
    };
    assert_eq!(bios, None);
    assert_eq!(power_limits, None);
    assert_eq!(runtime_facts.perf_test_spec, Some(expected));
    assert_eq!(gpu_vbios_power_limits(0xec00_0f82), Some(prior_limits));
    // Runtime activation keeps the envelope the PMU level published when it read none itself.
    let limits = runtime_power_limits(0xec00_0f82, power_limits);
    apply_vbios_power_limits(&mut runtime_facts, 0xec00_0f82, limits);
    assert_eq!(runtime_facts.vbios_pwr_limits, Some(prior_limits));
    assert_eq!(runtime_facts.power_limit_mw, prior_limits.default_mw);
    assert_eq!(gpu_vbios_power_limits(0xec00_0f82), Some(prior_limits));
    // Limits it did read win over the slot, and an empty slot leaves nothing to keep.
    let read = nv_rs_core::rmapi::nvml_ctrl::PwrLimits {
        max_mw: 240_000,
        ..prior_limits
    };
    assert_eq!(runtime_power_limits(0xec00_0f82, Some(read)), Some(read));
    assert_eq!(runtime_power_limits(0xec00_0f83, None), None);
    // The legacy path applies its read as is, so `None` clears the slot.
    apply_vbios_power_limits(&mut runtime_facts, 0xec00_0f82, power_limits);
    assert_eq!(gpu_vbios_power_limits(0xec00_0f82), None);
    nv_rs_rmapi_gpu_release_power_slot(0xec00_0f82);

    // Legacy activation keeps its version gate: an earlier record is cleared and no
    // spec is read when the PROM 'B' version is unavailable.
    let mut legacy_facts =
        nv_rs_core::rmapi::gpu::GpuFacts::new(0x1600_00a1, 0x1f82_10de, 0x0000_10de, 0xa1);
    legacy_facts.perf_test_spec = Some(stale);
    // SAFETY: host test invokes `read_vbios_facts` with mock closures and null `pci` (no ACPI ROM image configured).
    let (bios, _) = unsafe {
        read_vbios_facts(
            core::ptr::null_mut(),
            &mut legacy_facts,
            rd,
            try_rd,
            false,
            None,
            None,
            None,
        )
    };
    assert_eq!(bios, None);
    assert_eq!(legacy_facts.perf_test_spec, None);
}

/// The PROM is read in two places: for a VBIOS with a readable version and for one without.
#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn a_gv100_takes_only_a_thermal_policy_table_that_was_read_completely() {
    use crate::rmapi_node::vbios_prom_test_support::{prom_token, put_u32};
    use nv_rs_core::rmapi::nvml_ctrl::{VbiosTableRef, VbiosThermalPolicy};
    let (mut rom, hdr) = ([0u8; 0x1000], [0x10, 10, 28, 1, 255, 255, 255, 0, 0, 0, 1, 3]);
    nv_rs_core::le::idx::copy(&mut rom[0x100..0x10b], b"\xff\xb8BIT\0\0\0\x0c\x06\x03"); rom[0x10b] = rom[0x100..0x10b].iter().fold(0u8, |s, b| s.wrapping_sub(*b));
    for (at, id, sz, ptr) in [(0x10c, b'P', 0x58, 0x200), (0x112, b'i', 0x60, 0x400), (0x118, b'B', 5, 0x380)] { prom_token(&mut rom, at, id, 2, sz, ptr); }
    for (at, v) in [(0x380, 0x8800_0000), (0x250, 0x300), (0x312, 0x4000_0000)] { put_u32(&mut rom, at, v); } nv_rs_core::le::idx::copy(&mut rom[0x300..0x30c], &hdr);
    let mut facts = nv_rs_core::rmapi::gpu::GpuFacts::new(0x1400_00a1, 0x1db4_10de, 0, 0xa1); facts.vbios_thermal_policy = Some(VbiosTableRef::Static(&VbiosThermalPolicy::EMPTY));
    let get = |b: &[u8], a: u64| usize::try_from(a.checked_sub(0x30_0000)?).ok().and_then(|o| b.get(o..o + 4).map(|s| nv_rs_core::le::idx::u32(s, 0)));
    for (at, val, ok) in [(0x4fc, None, true), (0x80, Some(0xbadf_5040), true), (0x80, Some(0xbadf_1300), true), (0x250, Some(0), false), (0x300, Some(0x001c_0a10), false), (0x30c, None, false), (0x30c, Some(0xbadf_1300), false), (0x434, None, false), (0x114, Some(0x60), false)] {
        let prom = |a: u64| if a == 0x30_0000 + at as u64 { val } else { get(&rom, a) };
        for ver in [true, false] {
            let (rd, mut got) = (|a| if ver { prom(a).unwrap_or(0) } else { 0 }, None);
            // SAFETY: `pci` is null (no ACPI); the closures read no hardware.
            unsafe { read_vbios_facts(ptr::null_mut(), &mut facts, rd, prom, true, None, Some(&mut got), None) };
            assert_eq!((got.is_some(), facts.vbios_thermal_policy.is_some()), (ok, true), "{at:#x} {val:x?} {ver}");
        }
    }
    let (mut acpi, mut moved, mut got) = (rom, rom, None); for (at, v) in [(0x80, 0xbadf_5040), (0x30c, 0xbadf_1300), (0x434, 0xbadf_5040)] { put_u32(&mut acpi, at, v); }
    // SAFETY: null PCI handle; test ACPI image outlives `read_vbios_facts`.
    unsafe { nv_rs_test_rom_acpi_set_image(acpi.as_ptr(), acpi.len()); read_vbios_facts(ptr::null_mut(), &mut facts, |_| 0, |_| None, true, None, Some(&mut got), None); nv_rs_test_rom_acpi_reset(); }
    assert_eq!(got.as_ref().map(|s| s.as_ref().policy_mask), Some(1));
    nv_rs_core::le::idx::copy(&mut moved[0..2], &[0x55, 0xaa]); nv_rs_core::le::idx::copy(&mut moved[0x40..0x56], b"PCIR\0\0\0\0\0\0\0\0\0\0\0\0\x02\0\0\0\0\x80"); nv_rs_core::le::idx::copy(&mut moved[0x80..0x8c], &hdr); for (at, v) in [(0x18, 0x40), (0x250, 0x80), (0x92, 0x4000_0000)] { put_u32(&mut moved, at, v); }
    for (at, bad, ok) in [(0usize, None, true), (0x18, None, false), (0x18, Some(0xbadf_0040), false), (0x80, None, false), (0x80, Some(0xbadf_0a10), false), (0x8c, None, false), (0x8c, Some(0xbadf_1300), false)] {
        let mut n = 0usize; assert_eq!(decode_vbios_thermal_policy_for(true, true, |a| { n += usize::from(at != 0 && a == 0x30_0000 + at as u64); if at != 0 && a == 0x30_0000 + at as u64 && n == 5 { bad } else { get(&moved, a) } }).is_some(), ok, "{at:#x} {bad:x?}");
    }
}

#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn read_vbios_facts_imports_chip_sku_from_acpi_rom_fallback() {
    use crate::rmapi_node::vbios_prom_test_support::{prom_token, put_u32};

    // ACPI `_ROM` image: BIT header at 0x100 with tokens B, P and i; chip SKU "1E3".
    let mut rom = [0u8; 0x1000];
    rom[0x100..0x106].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0]);
    rom[0x108] = 12;
    rom[0x109] = 6;
    rom[0x10a] = 3;
    prom_token(&mut rom, 0x10c, b'B', 0, 0, 0x200);
    prom_token(&mut rom, 0x112, b'P', 2, 0x9c, 0x300);
    prom_token(&mut rom, 0x118, b'i', 2, 0x60, 0x500);
    let mut sum = 0u8;
    for byte in &rom[0x100..0x10b] {
        sum = sum.wrapping_add(*byte);
    }
    rom[0x10b] = 0u8.wrapping_sub(sum);
    put_u32(&mut rom, 0x200, 0x0102_0304);
    rom[0x204] = 0x02;
    rom[0x500 + 0x30] = b'1';
    rom[0x500 + 0x31] = b'E';
    rom[0x500 + 0x32] = b'3';
    rom[0x500 + 0x43] = 1;

    // BAR0 PROM: no readable BIT header at all, so version and SKU only exist in `_ROM`.
    let rd = |_addr: u64| -> u32 { 0 };
    let try_rd = |_addr: u64| -> Option<u32> { None };

    let mut facts =
        nv_rs_core::rmapi::gpu::GpuFacts::new(0x1620_00a1, 0x1e30_10de, 0x12ba_10de, 0xa1);
    // SAFETY: host test installs a valid local `rom` buffer as the test ACPI ROM image for the duration of `read_vbios_facts` and clears it before returning.
    let (bios, _) = unsafe {
        nv_rs_test_rom_acpi_image_set(rom.as_ptr());
        let read = read_vbios_facts(
            core::ptr::null_mut(),
            &mut facts,
            rd,
            try_rd,
            true,
            None,
            None,
            None,
        );
        nv_rs_test_rom_acpi_image_set(core::ptr::null());
        read
    };
    assert_eq!(bios, Some((0x0102_0304, 0x02)));
    assert_eq!(
        facts.vbios_chip_sku, *b"1E3\0",
        "a chip SKU readable only from the ACPI `_ROM` image must be imported"
    );
}

/// The VBIOS part of a GV100's `MSENC_GET_CAPS_V2` comes from BIT 'B' in the PROM window.
#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn read_vbios_facts_takes_the_nvenc_flags_of_gv100() {
    use crate::rmapi_node::vbios_prom_test_support::{prom_token, put_u32};
    let mut prom = [0u8; 0x1000];
    prom[0x100..0x10b].copy_from_slice(b"\xff\xb8BIT\0\0\0\x0c\x06\x01");
    prom_token(&mut prom, 0x10c, b'B', 2, 0x25, 0x200);
    prom[0x10b] = prom[0x100..0x10b].iter().fold(0u8, |sum, &byte| sum.wrapping_sub(byte));
    put_u32(&mut prom, 0x20c, 0x4112);
    let try_rd = |addr: u64| {
        let at = addr.checked_sub(0x30_0000)? as usize;
        Some(u32::from_le_bytes(prom.get(at..at + 4)?.try_into().unwrap()))
    };
    for (boot0, expected) in [
        (0x1400_00a1, Some(0x4112)),
        (0x1340_00a1, Some(0x4112)),
        (0x1320_00a1, Some(0x4112)),
        (0x1240_00a1, Some(0x4112)),
        (0x1180_00a1, None),
        (0x1380_00a1, Some(0x4112)),
        (0x1620_00a1, None),
    ] {
        let mut facts = nv_rs_core::rmapi::gpu::GpuFacts::new(boot0, 0x1db5_10de, 0, 0xa1);
        // SAFETY: no PCI handle is used.
        unsafe {
            let rd = |addr| try_rd(addr).unwrap_or(0);
            read_vbios_facts(ptr::null_mut(), &mut facts, rd, try_rd, false, None, None, None);
        }
        assert_eq!(facts.vbios_nvenc_flags, expected, "{boot0:#x}");
    }
    // When BAR0 PROM faults on the BIT 'B' flags word (even if the BAR0 BIOS version read
    // succeeded and skipped the earlier ACPI block), fall back to the ACPI `_ROM` image.
    let prom_u32 = |buf: &[u8], addr: u64| -> Option<u32> {
        let at = addr.checked_sub(0x30_0000)? as usize;
        nv_rs_core::le::get::u32(buf, at)
    };
    let mut acpi = prom;
    put_u32(&mut acpi, 0x200, 0x8600_0000);
    put_u32(&mut acpi, 0x20c, 0x4118);
    let mut prom_with_ver = prom;
    put_u32(&mut prom_with_ver, 0x200, 0x8600_0000);
    let run_acpi_fallback = |acpi_img: &[u8; 0x1000], fault_all: bool| {
        let try_rd_fault = |addr: u64| {
            if fault_all || addr == 0x30_020c {
                return None;
            }
            prom_u32(&prom_with_ver, addr)
        };
        let mut facts = nv_rs_core::rmapi::gpu::GpuFacts::new(0x1340_00a1, 0x1bb3_10de, 0, 0xa1);
        // SAFETY: no PCI handle is used; `acpi_img` outlives its use by `read_vbios_facts`.
        unsafe {
            nv_rs_test_rom_acpi_image_set(acpi_img.as_ptr());
            let rd = |addr| try_rd_fault(addr).unwrap_or(0);
            read_vbios_facts(ptr::null_mut(), &mut facts, rd, try_rd_fault, false, None, None, None);
            nv_rs_test_rom_acpi_image_set(ptr::null());
        }
        facts
    };
    for fault_all in [false, true] {
        let facts = run_acpi_fallback(&acpi, fault_all);
        assert_eq!(facts.vbios_nvenc_flags, Some(0x4118), "fault_all={fault_all}");
        assert!(!facts.vbios_nvenc_flags_failed, "fault_all={fault_all}");
    }
    // If BAR0 faults and ACPI `_ROM` lacks a BIT 'B' v2 token (`Some(None)`), keep
    // `vbios_nvenc_flags_failed` set so a subsequent healthy BAR0 PROM retry recovers flags.
    let mut acpi_no_b = acpi;
    prom_token(&mut acpi_no_b, 0x10c, b'B', 1, 0x25, 0x200);
    let mut facts = run_acpi_fallback(&acpi_no_b, false);
    assert_eq!(facts.vbios_nvenc_flags, None);
    assert!(facts.vbios_nvenc_flags_failed);
    facts.read_vbios_nvenc_flags(|addr| prom_u32(&acpi, addr));
    assert_eq!(facts.vbios_nvenc_flags, Some(0x4118));
    assert!(!facts.vbios_nvenc_flags_failed);
}

/// The flags that the activation did not get are read by the open that hands over the attach
/// registers, from the PROM of the running engine, and only while they are missing.
#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn attach_registers_read_the_missing_nvenc_flags_from_the_prom() {
    use crate::rmapi_node::vbios_prom_test_support::{prom_token, put_u32};
    use core::ffi::c_void;
    struct Fixture(*mut c_void);
    impl Drop for Fixture {
        fn drop(&mut self) {
            // SAFETY: the test holds `lock_test_engine_pool`; this drops its engine, PROM and handle.
            unsafe {
                (*test_engine_pool()).clear_test_engine();
                fixture_prom_set(ptr::null(), 0);
                fixture_mmio_disable();
                let _ = fixture_pci_close(self.0);
            }
        }
    }

    let mut prom = [0u8; 0x1000];
    prom[0x100..0x10b].copy_from_slice(b"\xff\xb8BIT\0\0\0\x0c\x06\x01");
    prom_token(&mut prom, 0x10c, b'B', 2, 0x25, 0x200);
    put_u32(&mut prom, 0x20c, 0x4112);
    let _lock = lock_test_engine_pool();
    // SAFETY: fixture allocation; `Fixture` closes the handle.
    let pci = unsafe { fixture_pci_create() };
    let _fixture = Fixture(pci);
    // SAFETY: the MMIO table is test-only, and `prom` outlives `_fixture`'s reset of the pointer.
    unsafe {
        fixture_mmio_enable();
        fixture_prom_set(prom.as_ptr(), prom.len());
    }
    let test_node = test_rmapi_node();
    let gpu = add_test_gpu(test_node.node, 7, 0x1db4, 0x1400_00a1);
    // SAFETY: the test holds the pool lock, and slot 0 is not used elsewhere.
    let engine = unsafe { (*test_engine_pool()).test_engine() };
    engine.gpu_id = gpu;
    engine.active = true;
    engine.pci = pci;
    // SAFETY: the test owns the node.
    let node = unsafe { &mut *test_node.node };
    node.gpu_open(0).unwrap();
    // The read of the activation failed.
    node.gpus.facts_mut(gpu).unwrap().vbios_nvenc_flags_failed = true;
    let words = [0u32; ATTACH_REGISTERS.len()];
    let attach = || {
        // SAFETY: the node is valid and `words` holds all the registers.
        unsafe {
            nv_rs_rmapi_gpu_attach_registers(test_node.node, 0, words.as_ptr(), words.len() as u32)
        }
    };
    assert_eq!(attach(), 0);
    assert_eq!(node.gpus.facts(gpu).unwrap().vbios_nvenc_flags, Some(0x4112));
    // Nothing is missing now: a changed PROM is not read.
    put_u32(&mut prom, 0x20c, 0x8112);
    // SAFETY: as above.
    unsafe { fixture_prom_set(prom.as_ptr(), prom.len()) };
    assert_eq!(attach(), 0);
    assert_eq!(node.gpus.facts(gpu).unwrap().vbios_nvenc_flags, Some(0x4112));
}

/// The auto boost flag of `0x2080a084` comes from the ACPI `_ROM` image when that one gave the
/// version, else from the PROM window. A read that fails replaces the value of an earlier
/// activation, and a GPU that uses GSP-RM gets none.
#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn read_vbios_facts_takes_the_auto_boost_flag() {
    use crate::rmapi_node::vbios_prom_test_support::{prom_token, put_u32};
    const AUTO: Option<u32> = Some(0x0100_0001);
    // A version token and BIT 'i' data with the flag byte.
    let image = |flags: u8| {
        let mut rom = [0u8; 0x1000];
        rom[0x100..0x10b].copy_from_slice(b"\xff\xb8BIT\0\0\0\x0c\x06\x02");
        prom_token(&mut rom, 0x10c, b'B', 0, 0, 0x200);
        prom_token(&mut rom, 0x112, b'i', 2, 0x46, 0x500);
        rom[0x10b] = rom[0x100..0x10b].iter().fold(0u8, |sum, &byte| sum.wrapping_sub(byte));
        put_u32(&mut rom, 0x200, 0x8600_0000);
        rom[0x545] = flags;
        rom
    };
    let (with, without, none) = (image(0x12), image(0x02), [0u8; 0x1000]);
    let read = |boot0: u32, prom: &[u8], acpi: Option<&[u8; 0x1000]>, fails: bool| {
        let try_rd = |addr: u64| {
            let at = addr.checked_sub(0x30_0000)? as usize;
            let word = prom.get(at..at + 4)?;
            (!fails || at != 0x544).then(|| u32::from_le_bytes(word.try_into().unwrap()))
        };
        let mut facts = nv_rs_core::rmapi::gpu::GpuFacts::new(boot0, 0x1b38_10de, 0, 0xa1);
        facts.vbios_boost_caps = Some(0x5555);
        // SAFETY: no PCI handle is used; the `_ROM` image outlives its use by the reader.
        unsafe {
            nv_rs_test_rom_acpi_image_set(acpi.map_or(ptr::null(), |rom| rom.as_ptr()));
            let rd = |addr| try_rd(addr).unwrap_or(0);
            read_vbios_facts(ptr::null_mut(), &mut facts, rd, try_rd, false, None, None, None);
            nv_rs_test_rom_acpi_image_set(ptr::null());
        }
        facts.vbios_boost_caps
    };
    for boot0 in [0x1170_00a1, 0x1320_00a1, 0x1400_00a1] {
        assert_eq!(read(boot0, &with, None, false), AUTO, "{boot0:#x}");
        assert_eq!(read(boot0, &without, None, false), Some(0), "{boot0:#x}");
        assert_eq!(read(boot0, &with, None, true), None, "{boot0:#x}");
        assert_eq!(read(boot0, &none, Some(&without), false), Some(0), "{boot0:#x}");
        assert_eq!(read(boot0, &none, Some(&with), false), AUTO, "{boot0:#x}");
        assert_eq!(read(boot0, &none, None, false), None, "{boot0:#x}");
    }
    assert_eq!(read(0x1620_00a1, &with, None, false), None);
}

/// The boost flag, the maximum clocks and the P0 memory clock are on the second page of the `_ROM`
/// image, and the first fetch of that page fails. The flag is then unknown, but the clocks are still
/// read. A GPU that uses GSP-RM does not read the flag, so nothing fetches that page before its clock
/// read. The maximum clocks are read on GM107 only.
#[cfg(test)]
#[cfg(all(not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn read_vbios_facts_boost_flag_failure_does_not_cost_the_clocks() {
    use crate::rmapi_node::vbios_prom_test_support::{prom_token, put_u32};
    unsafe extern "C" {
        fn nv_rs_test_rom_acpi_set_image(image: *const u8, image_len: usize);
        fn nv_rs_test_rom_acpi_fail_once(offset: u32);
        fn nv_rs_test_rom_acpi_fail_call(call: u32);
        fn nv_rs_test_rom_acpi_stats(calls: *mut u32, offset: *mut u32, bytes: *mut u32, pci: *mut *mut core::ffi::c_void);
        fn nv_rs_test_rom_acpi_reset();
    }
    let mut rom = [0u8; 0x2000];
    rom[0x100..0x10b].copy_from_slice(b"\xff\xb8BIT\0\0\0\x0c\x06\x03");
    prom_token(&mut rom, 0x10c, b'B', 0, 0, 0x200);
    // The flag byte 0x45 is at 0x1000; the bytes that the other readers use are before it.
    prom_token(&mut rom, 0x112, b'i', 2, 0x46, 0xfbb);
    prom_token(&mut rom, 0x118, b'P', 2, 0x3c, 0x300);
    rom[0x10b] = rom[0x100..0x10b].iter().fold(0u8, |sum, &byte| sum.wrapping_sub(byte));
    put_u32(&mut rom, 0x200, 0x8200_0000);
    // BOOST (limit 2613 MHz, video 90 %) and CSTEP (one step, 2587 MHz) with only their P0 rows.
    put_u32(&mut rom, 0x330, 0x1200);
    put_u32(&mut rom, 0x334, 0x1300);
    rom[0x1200..0x1206].copy_from_slice(&[0x11, 6, 6, 6, 1, 1]);
    rom[0x1206..0x1212].copy_from_slice(&[0xe0, 1, 14, 1, 0x35, 10, 4, 90, 0x38, 4, 0x35, 10]);
    rom[0x1300..0x1307].copy_from_slice(&[0x10, 7, 8, 1, 5, 1, 0]);
    rom[0x1307..0x1314].copy_from_slice(&[0xe0, 1, 0, 0, 0, 0, 0, 0, 0x1b, 10, 0, 1, 76]);
    let max = Some((1_293_500, 1_164_150));
    // A virtual P-state table with a header of 0x17 bytes: no "Max Customer Boost".
    put_u32(&mut rom, 0x338, 0x1400);
    rom[0x1400..0x1406].copy_from_slice(&[0x10, 0x17, 5, 2, 1, 1]);
    rom[0x1000] = 0x10;
    // P-state table 4.0 with one entry: P0, memory clock (domain 3) 2700 MHz.
    put_u32(&mut rom, 0x300, 0x1100);
    rom[0x1100..0x1107].copy_from_slice(&[0x40, 6, 1, 2, 4, 1, 0x0f]);
    rom[0x110d..0x110f].copy_from_slice(&2700u16.to_le_bytes());
    let read = |boot0: u32, fail: u32| {
        let mut facts = nv_rs_core::rmapi::gpu::GpuFacts::new(boot0, 0x1380_10de, 0, 0xa1);
        // SAFETY: no PCI handle is used; the `_ROM` image outlives its use by the reader.
        unsafe {
            nv_rs_test_rom_acpi_set_image(rom.as_ptr(), rom.len());
            nv_rs_test_rom_acpi_fail_once(fail);
            let therm = |at| (at == 0x2_0798).then_some(0x1a8);
            read_vbios_facts(
                ptr::null_mut(),
                &mut facts,
                |_| 0,
                therm,
                false,
                None,
                None,
                None,
            );
            nv_rs_test_rom_acpi_reset();
        }
        assert_eq!(facts.vbios_no_customer_boost, boot0 == 0x1170_00a2);
        assert_eq!(
            facts.thermal_events,
            matches!(boot0, 0x1170_00a2 | 0x1240_00a1).then_some(0x1a8)
        );
        // The image's table names a row with a P-state for none of the header bytes.
        assert_eq!(facts.vbios_perf_points, (boot0 == 0x1170_00a2).then_some(1));
        (
            facts.vbios_boost_caps,
            facts.vbios_max_clocks.map(|clocks| (clocks.gpc_khz, clocks.video_khz)),
            facts.vbios_clocks.map(|clocks| clocks.p0_mclk_khz),
        )
    };
    assert_eq!(read(0x1170_00a2, 0), (Some(0x0100_0001), max, Some(2_700_000)));
    assert_eq!(read(0x1170_00a2, 0x1000), (None, max, Some(2_700_000)));
    assert_eq!(read(0x1240_00a1, 0), (Some(0x0100_0001), None, Some(2_700_000)));
    assert_eq!(read(0x1620_00a1, 0), (None, None, Some(2_700_000)));
    assert_eq!(
        read(0x1620_00a1, 0x1000),
        (None, None, None),
        "the clock read is the first to fetch it"
    );

    // The page of the BIT header also has row 0 with the rated clock (1000 MHz); row 2 is on the next page. The
    // clock and the "no power limit" reads find their page in the cache then. The reference points read row 2:
    // on a GM107 no more fetches may cost one of these facts than on a GM204, which has no reference points.
    prom_token(&mut rom, 0x112, b'i', 2, 0x46, 0xe00);
    put_u32(&mut rom, 0x338, 0xfdc);
    rom[0xfdc..0xfe2].copy_from_slice(&[0x10, 0x17, 5, 2, 1, 3]);
    (rom[0xfdc + 15], rom[0xfdc + 16], rom[0xfdc + 17]) = (0, 2, 2);
    (rom[0xff3], rom[0x1001]) = (0x0f, 0x0f);
    rom[0xff8..0xffa].copy_from_slice(&2000u16.to_le_bytes());
    let read = |boot0: u32, fail_call: u32| {
        let mut facts = nv_rs_core::rmapi::gpu::GpuFacts::new(boot0, 0x1380_10de, 0, 0xa1);
        let mut calls = 0;
        // SAFETY: no PCI handle is used; the `_ROM` image outlives its use by the reader.
        unsafe {
            nv_rs_test_rom_acpi_set_image(rom.as_ptr(), rom.len());
            nv_rs_test_rom_acpi_fail_call(fail_call);
            read_vbios_facts(ptr::null_mut(), &mut facts, |_| 0, |_| None, false, None, None, None);
            nv_rs_test_rom_acpi_stats(&mut calls, ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
            nv_rs_test_rom_acpi_reset();
        }
        let clock = facts.vbios_clocks.map(|clocks| clocks.base_gpc_khz);
        ((clock, facts.vbios_no_pwr_limit), facts.vbios_perf_points, calls)
    };
    let costly = |boot0: u32, points: Option<u32>| {
        let good = read(boot0, 0);
        assert_eq!((good.0, good.1), ((Some(1_000_000), true), points));
        let lost = |fact: fn((Option<u32>, bool)) -> bool| (1..=good.2).filter(|&call| !fact(read(boot0, call).0)).count();
        (lost(|(clock, _)| clock == Some(1_000_000)), lost(|(_, no_limit)| no_limit))
    };
    assert_eq!(costly(0x1170_00a2, Some(0xf)), costly(0x1240_00a1, None));
}

/// The power policy table and the voltage rail table are on the second page of the `_ROM` image,
/// and the first fetch of that page fails. The new "no limit" read fetches it again, but only
/// after the older readers: the rail table stays unknown, as without the new read.
#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn read_vbios_facts_no_power_limit_read_changes_no_older_read() {
    use crate::rmapi_node::vbios_prom_test_support::{prom_token, put_u32};
    let mut rom = [0u8; 0x2000];
    rom[0x100..0x10b].copy_from_slice(b"\xff\xb8BIT\0\0\0\x0c\x06\x02");
    prom_token(&mut rom, 0x10c, b'B', 0, 0, 0x200);
    prom_token(&mut rom, 0x112, b'P', 2, 0x74, 0x300);
    rom[0x10b] = rom[0x100..0x10b].iter().fold(0u8, |sum, &byte| sum.wrapping_sub(byte));
    put_u32(&mut rom, 0x200, 0x8600_0000);
    // A 3.0 policy table with each index 0xff, and a rail table without a rail.
    put_u32(&mut rom, 0x300 + 0x2c, 0x1100);
    rom[0x1100..0x1104].copy_from_slice(&[0x30, 0x1e, 14, 1]);
    (rom[0x110a], rom[0x110d]) = (0xff, 0xff);
    put_u32(&mut rom, 0x300 + 0x68, 0x1200);
    rom[0x1200..0x1205].copy_from_slice(&[0x10, 5, 11, 0, 0]);
    let read = |boot0: u32, fail: u32| {
        let mut facts = nv_rs_core::rmapi::gpu::GpuFacts::new(boot0, 0x1b80_10de, 0, 0xa1);
        // SAFETY: no PCI handle is used; the `_ROM` image outlives its use by the reader.
        unsafe {
            nv_rs_test_rom_acpi_set_image(rom.as_ptr(), rom.len());
            nv_rs_test_rom_acpi_fail_once(fail);
            read_vbios_facts(ptr::null_mut(), &mut facts, |_| 0, |_| None, false, None, None, None);
            nv_rs_test_rom_acpi_reset();
        }
        (facts.vbios_no_pwr_limit, facts.vbios_volt3x_built)
    };
    for (boot0, no_limit) in [(0x1170_00a2, true), (0x1340_00a1, true), (0x1400_00a1, false)] {
        assert_eq!(read(boot0, 0), (no_limit, Some(false)), "{boot0:#x}");
        assert_eq!(read(boot0, 0x1000), (no_limit, None), "{boot0:#x}");
    }

    // The rated clock of a Maxwell board (Virtual P-state Table 1.0, 1000 MHz) is read last but one.
    // A fetch that fails once costs the clock or the "no limit" fact, not both.
    put_u32(&mut rom, 0x300 + 0x38, 0x1300);
    rom[0x1300..0x1306].copy_from_slice(&[0x10, 0x17, 5, 2, 1, 7]);
    rom[0x1310] = 0xff;
    rom[0x1317] = 0x0f;
    rom[0x131c..0x131e].copy_from_slice(&2000u16.to_le_bytes());
    let read = |fail_call: u32| {
        let mut facts = nv_rs_core::rmapi::gpu::GpuFacts::new(0x1170_00a2, 0x139b_10de, 0, 0xa1);
        let mut calls = 0;
        // SAFETY: no PCI handle is used; the `_ROM` image outlives its use by the reader.
        let (bios, _) = unsafe {
            nv_rs_test_rom_acpi_set_image(rom.as_ptr(), rom.len());
            nv_rs_test_rom_acpi_fail_call(fail_call);
            let read = read_vbios_facts(ptr::null_mut(), &mut facts, |_| 0, |_| None, false, None, None, None);
            nv_rs_test_rom_acpi_stats(&mut calls, ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
            nv_rs_test_rom_acpi_reset();
            read
        };
        let rated = facts.vbios_clocks.is_some_and(|clocks| clocks.base_gpc_khz == 1_000_000);
        (calls, bios.map(|_| (rated, facts.vbios_no_pwr_limit)))
    };
    let (calls, all) = read(0);
    assert_eq!(all, Some((true, true)));
    let results: std::vec::Vec<_> = (1..=calls).filter_map(|call| read(call).1).collect();
    assert!(!results.contains(&(false, false)));
    assert!(results.contains(&(false, true)) && results.contains(&(true, false)));
}

/// The rated and the boost clock of a Maxwell board whose version comes from the ACPI `_ROM` image,
/// in both activation paths. Each clock falls back to the PROM window on its own, and a fetch that
/// only the rated clock, the maximum clocks or "Max Customer Boost" needs costs no other value.
#[cfg(test)]
#[cfg(all(not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn acpi_rated_and_boost_clocks_do_not_cost_each_other() {
    use crate::rmapi_node::vbios_prom_test_support::{prom_token, put_u32};
    unsafe extern "C" {
        fn nv_rs_test_rom_acpi_set_image(image: *const u8, image_len: usize);
        fn nv_rs_test_rom_acpi_fail_call(call: u32);
        fn nv_rs_test_rom_acpi_stats(calls: *mut u32, offset: *mut u32, bytes: *mut u32, pci: *mut *mut core::ffi::c_void);
        fn nv_rs_test_rom_acpi_reset();
    }
    // `vpstate` is where the Virtual P-state Table 1.0 starts. Of its seven rows, `rated` has the clock
    // 1000 MHz and `boost` 1100 MHz (the table holds twice the clock); 0xff is no row. An image without
    // a version, the PROM window here, has 10 MHz more in both.
    let image = |version: u32, vpstate: usize, policy: usize, rated: u8, boost: u8| {
        let mut rom = std::vec![0u8; 0x2000];
        rom[0x100..0x10b].copy_from_slice(b"\xff\xb8BIT\0\0\0\x0c\x06\x02");
        prom_token(&mut rom, 0x10c, b'B', 0, 0, 0x200);
        prom_token(&mut rom, 0x112, b'P', 2, 0x3c, 0x300);
        rom[0x10b] = rom[0x100..0x10b].iter().fold(0u8, |sum, &byte| sum.wrapping_sub(byte));
        put_u32(&mut rom, 0x200, version);
        for (slot, table) in [(0, 0x400), (0x2c, policy), (0x38, vpstate)] {
            put_u32(&mut rom, 0x300 + slot, table as u32);
        }
        // P-state table 4.0 with one entry: P0, memory clock (domain 3) 2700 MHz.
        rom[0x400..0x407].copy_from_slice(&[0x40, 6, 1, 2, 4, 1, 0x0f]);
        rom[0x40d..0x40f].copy_from_slice(&2700u16.to_le_bytes());
        rom[policy..policy + 4].copy_from_slice(&[0x30, 0x0b, 14, 1]);
        for (at, mw) in [(2, 30_000), (6, 38_500), (10, 38_500)] {
            put_u32(&mut rom, policy + 0x0b + at, mw);
        }
        // BOOST (limit 2613 MHz, video 90 %) and CSTEP (one step, 2587 MHz) with only their P0 rows.
        put_u32(&mut rom, 0x330, 0x1200);
        put_u32(&mut rom, 0x334, 0x1300);
        rom[0x1200..0x1206].copy_from_slice(&[0x11, 6, 6, 6, 1, 1]);
        rom[0x1206..0x1212].copy_from_slice(&[0xe0, 1, 14, 1, 0x35, 10, 4, 90, 0x38, 4, 0x35, 10]);
        rom[0x1300..0x1307].copy_from_slice(&[0x10, 7, 8, 1, 5, 1, 0]);
        rom[0x1307..0x1314].copy_from_slice(&[0xe0, 1, 0, 0, 0, 0, 0, 0, 0x1b, 10, 0, 1, 76]);
        rom[vpstate..vpstate + 6].copy_from_slice(&[0x10, 0x17, 5, 2, 1, 7]);
        (rom[vpstate + 15], rom[vpstate + 16]) = (rated, boost);
        let more = if version == 0 { 20 } else { 0 };
        for (row, mhz) in [(rated, 2000u16 + more), (boost, 2200 + more)] {
            if row != 0xff {
                let at = vpstate + 0x17 + 7 * usize::from(row);
                rom[at] = 0x0f;
                rom[at + 5..at + 7].copy_from_slice(&mhz.to_le_bytes());
            }
        }
        rom
    };
    // (rated MHz, boost MHz, memory MHz, power policy), then whether the maximum clocks and "no Max
    // Customer Boost" were found, whether the reference points were, and the number of `_ROM` reads.
    let read = |gsp: bool, acpi: &[u8], fail_call: u32, prom: &[u8]| {
        let rd = |addr: u64| {
            // Registers below the PROM window read 0 here.
            let at = addr.wrapping_sub(0x30_0000) as usize;
            prom.get(at..at + 4).map_or(0, |word| u32::from_le_bytes(word.try_into().unwrap()))
        };
        let mut calls = 0;
        // SAFETY: no PCI handle is used; the `_ROM` image outlives its use by the reader.
        let (clocks, policy, others, points) = unsafe {
            nv_rs_test_rom_acpi_set_image(acpi.as_ptr(), acpi.len());
            nv_rs_test_rom_acpi_fail_call(fail_call);
            let read = if gsp {
                let facts = read_ga10x_vbios_facts_from(ptr::null_mut(), rd);
                (facts.clocks, facts.pwr_limits, [false; 2], false)
            } else {
                let mut facts = GpuFacts::new(0x1170_00a2, 0x1380_10de, 0, 0xa1);
                let (_, limits) = read_vbios_facts(
                    ptr::null_mut(),
                    &mut facts,
                    rd,
                    |at| Some(rd(at)),
                    false,
                    None,
                    None,
                    None,
                );
                (
                    facts.vbios_clocks,
                    limits,
                    [
                        facts.vbios_max_clocks.is_some(),
                        facts.vbios_no_customer_boost,
                    ],
                    facts.vbios_perf_points.is_some(),
                )
            };
            nv_rs_test_rom_acpi_stats(&mut calls, ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
            nv_rs_test_rom_acpi_reset();
            read
        };
        let mhz = clocks.map(|c| [c.base_gpc_khz, c.boost_gpc_khz, c.p0_mclk_khz].map(|khz| khz / 1000));
        ((mhz, policy.map(|limits| limits.max_mw)), others, points, calls)
    };
    const VERSION: u32 = 0x8200_0000;
    // Row 6 of a table at 0xfc0 is at 0x1001. A `_ROM` of one page cannot give that page.
    const EDGE: usize = 0xfc0;
    let none = [0u8; 0];
    let prom = image(0, 0x500, 0x700, 3, 4);
    for gsp in [false, true] {
        for (what, vpstate, rated, boost, prom, want) in [
            ("no failure", 0x500, 6, 0, &none[..], [1000, 1100]),
            ("rated row", EDGE, 6, 0, &none, [0, 1100]),
            ("boost row", EDGE, 0, 6, &none, [1000, 0]),
            ("header", 0x1000, 0, 1, &none, [0, 0]),
            ("rated row, with a PROM", EDGE, 6, 0, &prom, [1010, 1100]),
            ("boost row, with a PROM", EDGE, 0, 6, &prom, [1000, 1110]),
            ("header, with a PROM", 0x1000, 0, 1, &prom, [1010, 1110]),
            ("no boost row in `_ROM`", 0x500, 2, 0xff, &prom, [1000, 1110]),
            ("no rated row in `_ROM`", 0x500, 0xff, 2, &prom, [1010, 1100]),
        ] {
            let acpi = image(VERSION, vpstate, 0x700, rated, boost);
            let (got, others, ..) = read(gsp, &acpi[..0x1000], 0, prom);
            assert_eq!(got, (Some([want[0], want[1], 2700]), Some(38_500)), "{what}, gsp {gsp}");
            // This `_ROM` has no table of the maximum clocks, and may lack the clock table's header.
            let from_prom = !prom.is_empty();
            let want = [from_prom, from_prom || what != "header"].map(|found| found && !gsp);
            assert_eq!(others, want, "{what}, gsp {gsp}");
        }

        // The usual board: the PROM window has the version, so `_ROM` is not read.
        let (got, others, _, calls) = read(gsp, &none, 0, &image(VERSION, 0x500, 0x700, 3, 4));
        assert_eq!((got.0, others, calls), (Some([1000, 1100, 2700]), [!gsp; 2], 0));

        // The power policy is on the page of the clock tables. Whichever read of `_ROM` fails: the
        // rated clock, the maximum clocks, "no Max Customer Boost" and the reference points are lost only
        // with one of the last reads, and then one of them alone.
        let acpi = image(VERSION, 0x1000, 0x1f00, 0, 1);
        let (all, others, points, calls) = read(gsp, &acpi, 0, &none);
        assert_eq!((all, others, points), ((Some([1000, 1100, 2700]), Some(38_500)), [!gsp; 2], !gsp));
        let (mut last, mut rated_lost) = (false, false);
        for call in 1..=calls {
            let (got, found, found_points, _) = read(gsp, &acpi, call, &none);
            let Some([rated, ..]) = got.0 else {
                assert!(!last, "read {call} of {calls}: no version");
                continue;
            };
            let rated = rated != 0;
            let lost = u32::from(!rated)
                + u32::from(found[0] != others[0])
                + u32::from(found[1] != others[1])
                + u32::from(found_points != points);
            last |= lost != 0;
            rated_lost |= !rated;
            let want = if rated { all } else { (Some([0, 1100, 2700]), Some(38_500)) };
            assert!(!last || (lost == 1 && got == want), "read {call} of {calls}: {got:?} {found:?}");
        }
        assert!(rated_lost, "gsp {gsp}");
    }
}

#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn read_vbios_facts_discards_clock_parse_on_bar0_pri_marker() {
    use crate::rmapi_node::vbios_prom_test_support::{prom_token, put_u32};
    use nv_rs_core::{le::idx, rmapi::gpu::GpuFacts};
    let build = |with_b, with_clocks| {
        let mut r = [0u8; 0x1000];
        idx::copy(&mut r[0x100..], &[0xff, 0xb8, b'B', b'I', b'T', 0, 0, 0, 12, 6, 3]);
        if with_b { prom_token(&mut r, 0x10c, b'B', 0, 0, 0x200); put_u32(&mut r, 0x200, 0x8800_0000); }
        if with_clocks {
            prom_token(&mut r, 0x112, b'C', 2, 12, 0x210); prom_token(&mut r, 0x118, b'P', 2, 0x40, 0x220);
            idx::copy(&mut r[0x300..], &[0x10, 7, 9, 10, 3]); idx::copy(&mut r[0x380..], &[0x50, 10, 2, 1, 6, 10]);
            idx::copy(&mut r[0x400..], &[0x20, 18, 1, 2, 4, 10, 0, 1, 0, 0, 0, 1]);
            (r[0x38a], r[0x412], r[0x43b]) = (0x0f, 15, 15);
            for (o, v) in [(0x218, 0x300), (0x220, 0x380), (0x258, 0x400), (0x38e, (1530 << 14) | 555),
                (0x39a, (877 << 14) | 877), (0x413, 1290), (0x43c, 1530)] { put_u32(&mut r, o, v); }
        }
        r[0x10b] = r[0x100..0x10b].iter().fold(0u8, |s, &b| s.wrapping_sub(b));
        r
    };
    let acpi = build(true, false);
    for (with_b, use_acpi) in [(true, false), (false, false), (false, true)] {
        let (prom, mut f) = (build(with_b, true), GpuFacts::new(0x1400_00a1, 0x1db4_10de, 0, 0xa1));
        for (fault, bad) in [(0usize, None), (6, Some(0xbadf_0600)), (6, None)] {
            let hits = core::cell::Cell::new(0usize);
            let rd = |a: u64| a.checked_sub(0x30_0000).filter(|&o| o < 0x4fd)
                .map_or(0, |o| idx::u32(&prom, o as usize));
            let try_rd = |a: u64| { hits.set(hits.get() + usize::from(a == 0x30_043c));
                if a == 0x30_043c && hits.get() == fault { bad } else { Some(rd(a)) } };
            // SAFETY: null PCI handle; test ACPI image outlives `read_vbios_facts`.
            let b = unsafe {
                if use_acpi { nv_rs_test_rom_acpi_set_image(acpi.as_ptr(), acpi.len()); }
                let b = read_vbios_facts(ptr::null_mut(), &mut f, rd, try_rd, true, None, None, None).0;
                nv_rs_test_rom_acpi_reset(); b
            };
            assert_eq!(b.is_some(), with_b || use_acpi);
            assert_eq!(f.vbios_clocks.map(|c| c.cuda_max_gpc_khz), (fault == 0).then_some(1_530_000));
        }
    }
    // Unrelated pre-BIT 0xbad* payload at 0x80 preserves 1530 MHz across PROM, fallback, and complete ACPI.
    for word in [0xbadf_5040u32, 0xbadf_1300] {
        let mut full_acpi = build(true, true);
        put_u32(&mut full_acpi, 0x80, word);
        for (with_b, acpi_img) in [(true, None), (false, None), (false, Some(&acpi)), (false, Some(&full_acpi))] {
            let mut prom = build(with_b, true);
            put_u32(&mut prom, 0x80, word);
            let rd = |a: u64| a.checked_sub(0x30_0000).filter(|&o| o < 0x4fd).map_or(0, |o| idx::u32(&prom, o as usize));
            let mut f = GpuFacts::new(0x1400_00a1, 0x1db4_10de, 0, 0xa1);
            // SAFETY: null PCI handle; test ACPI image outlives both readers.
            let g = unsafe {
                if let Some(img) = acpi_img { nv_rs_test_rom_acpi_set_image(img.as_ptr(), img.len()); }
                read_vbios_facts(ptr::null_mut(), &mut f, rd, |a| Some(rd(a)), true, None, None, None);
                let g = read_ga10x_vbios_facts_from(ptr::null_mut(), rd);
                nv_rs_test_rom_acpi_reset(); g
            };
            assert_eq!(f.vbios_clocks.map(|c| c.cuda_max_gpc_khz), Some(1_530_000), "{word:#x} {with_b}");
            assert_eq!(g.clocks.map(|c| c.cuda_max_gpc_khz), Some(1_530_000), "ga10x {word:#x} {with_b}");
        }
    }
}

#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
#[test]
fn read_vbios_facts_keeps_bar0_chip_sku_when_acpi_rom_lacks_it() {
    use crate::rmapi_node::vbios_prom_test_support::{prom_token, put_u32};

    // BAR0 PROM: valid BIT header with only the i token (chip SKU "1E8"), no B version,
    // so activation falls into the ACPI `_ROM` path while the BAR0 SKU read still works.
    let mut prom = [0u8; 0x1000];
    prom[0x100..0x106].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0]);
    prom[0x108] = 12;
    prom[0x109] = 6;
    prom[0x10a] = 1;
    prom_token(&mut prom, 0x10c, b'i', 2, 0x60, 0x500);
    let mut sum = 0u8;
    for byte in &prom[0x100..0x10b] {
        sum = sum.wrapping_add(*byte);
    }
    prom[0x10b] = 0u8.wrapping_sub(sum);
    prom[0x500 + 0x30] = b'1';
    prom[0x500 + 0x31] = b'E';
    prom[0x500 + 0x32] = b'8';

    // ACPI `_ROM` image: BIT header with a B token only, no i token.
    let mut rom = [0u8; 0x1000];
    rom[0x100..0x106].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0]);
    rom[0x108] = 12;
    rom[0x109] = 6;
    rom[0x10a] = 1;
    prom_token(&mut rom, 0x10c, b'B', 0, 0, 0x200);
    let mut sum = 0u8;
    for byte in &rom[0x100..0x10b] {
        sum = sum.wrapping_add(*byte);
    }
    rom[0x10b] = 0u8.wrapping_sub(sum);
    put_u32(&mut rom, 0x200, 0x0506_0708);
    rom[0x204] = 0x01;

    let rd = |addr: u64| -> u32 {
        let Some(off) = addr.checked_sub(0x30_0000) else {
            return 0;
        };
        let off = off as usize;
        if off + 4 <= prom.len() {
            u32::from_le_bytes([prom[off], prom[off + 1], prom[off + 2], prom[off + 3]])
        } else {
            0
        }
    };
    let try_rd = |addr: u64| -> Option<u32> { Some(rd(addr)) };

    let mut facts =
        nv_rs_core::rmapi::gpu::GpuFacts::new(0x1620_00a1, 0x1e30_10de, 0x12ba_10de, 0xa1);
    // SAFETY: host test installs a valid local `rom` buffer as the test ACPI ROM image for the duration of `read_vbios_facts` and clears it before returning.
    let (bios, _) = unsafe {
        nv_rs_test_rom_acpi_image_set(rom.as_ptr());
        let read = read_vbios_facts(
            core::ptr::null_mut(),
            &mut facts,
            rd,
            try_rd,
            true,
            None,
            None,
            None,
        );
        nv_rs_test_rom_acpi_image_set(core::ptr::null());
        read
    };
    assert_eq!(bios, Some((0x0506_0708, 0x01)));
    assert_eq!(
        facts.vbios_chip_sku, *b"1E8\0",
        "the BAR0 SKU must survive when the `_ROM` image carries none"
    );
}

#[cfg(all(test, not(nv_rs_edu_guest), feature = "host"))]
mod live_ecc_tests {
    use super::*;
    use nv_rs_core::gpu::hbm_clock::FbpaEccSnapshot;

    fn with_live_ecc_lock<R>(f: impl FnOnce() -> R) -> R {
        struct Guard;
        impl Drop for Guard {
            fn drop(&mut self) {
                // SAFETY: Balances `nv_rs_live_ecc_lock_acquire` below.
                unsafe { nv_rs_live_ecc_lock_release() };
            }
        }
        // SAFETY: Leaf spinlock `nv_rs_live_ecc_lock` protects all `LIVE_ECC_*` globals.
        unsafe { nv_rs_live_ecc_lock_acquire() };
        let _guard = Guard;
        f()
    }

    fn live_ecc_has_slot(gpu_id: u32) -> bool {
        // SAFETY: `with_live_ecc_lock` holds `nv_rs_live_ecc_lock`.
        with_live_ecc_lock(|| unsafe { live_ecc_slot_for(gpu_id, false).is_some() })
    }

    struct LiveEccRetiredStateGuard {
        owners: [u32; LIVE_ECC_RETIRED_SLOTS],
        active: [u64; LIVE_ECC_RETIRED_SLOTS],
        retired: [u64; LIVE_ECC_RETIRED_SLOTS],
        cursor: usize,
        evicted: [(u32, u64); LIVE_ECC_RETIRED_SLOTS],
        evicted_cursor: usize,
        overflow_floor: u64,
        floor: u64,
    }

    impl LiveEccRetiredStateGuard {
        fn save() -> Self {
            with_live_ecc_lock(|| {
                // SAFETY: `with_live_ecc_lock` holds `nv_rs_live_ecc_lock`.
                unsafe {
                    Self {
                        owners: *ptr::addr_of!(LIVE_ECC_RETIRED_OWNERS),
                        active: *ptr::addr_of!(LIVE_ECC_ACTIVE_GENS),
                        retired: *ptr::addr_of!(LIVE_ECC_RETIRED_GENS),
                        cursor: *ptr::addr_of!(LIVE_ECC_RETIRED_CURSOR),
                        evicted: *ptr::addr_of!(LIVE_ECC_EVICTED_RETIRED_ENTRIES),
                        evicted_cursor: *ptr::addr_of!(LIVE_ECC_EVICTED_RETIRED_CURSOR),
                        overflow_floor: *ptr::addr_of!(LIVE_ECC_EVICTED_OVERFLOW_FLOOR),
                        floor: *ptr::addr_of!(LIVE_ECC_EVICTED_RETIRED_FLOOR),
                    }
                }
            })
        }
    }

    impl Drop for LiveEccRetiredStateGuard {
        fn drop(&mut self) {
            with_live_ecc_lock(|| {
                // SAFETY: `with_live_ecc_lock` holds `nv_rs_live_ecc_lock`.
                unsafe {
                    *ptr::addr_of_mut!(LIVE_ECC_RETIRED_OWNERS) = self.owners;
                    *ptr::addr_of_mut!(LIVE_ECC_ACTIVE_GENS) = self.active;
                    *ptr::addr_of_mut!(LIVE_ECC_RETIRED_GENS) = self.retired;
                    *ptr::addr_of_mut!(LIVE_ECC_RETIRED_CURSOR) = self.cursor;
                    *ptr::addr_of_mut!(LIVE_ECC_EVICTED_RETIRED_ENTRIES) = self.evicted;
                    *ptr::addr_of_mut!(LIVE_ECC_EVICTED_RETIRED_CURSOR) = self.evicted_cursor;
                    *ptr::addr_of_mut!(LIVE_ECC_EVICTED_OVERFLOW_FLOOR) = self.overflow_floor;
                    *ptr::addr_of_mut!(LIVE_ECC_EVICTED_RETIRED_FLOOR) = self.floor;
                }
            });
        }
    }

    #[test]
    fn live_ecc_slot_updates_syncs_and_clears_safely() {
        let _pool = lock_test_engine_pool();
        let gpu_id = 0x4200;
        let mut facts = GpuFacts::new(0x1340_00a1, 0x1bb3_10de, 0x11d8_10de, 0xa1);
        facts.ecc_enabled = true;
        // Without fb_geo on non-GP100 Pascal, completeness requires all 32 subpartitions so
        // a 4-partition 0xff sample cannot be marked valid.
        assert_eq!(facts.expected_live_ecc_subp_mask(), u32::MAX);
        facts.fb_geo = Some(nv_rs_core::rmapi::gpu::FbGeometry {
            bus_width: 256,
            ram_type: 0x0c,
            fbp_count: 4,
            fbp_mask: 0x0f,
            partition_mask: 0x0f,
            l2_cache_bytes: 2 * 1024 * 1024,
            ltc_count: 8,
            lts_count: 16,
            active_subp_mask: 0xff,
        });
        assert_eq!(facts.expected_live_ecc_subp_mask(), 0xff);

        // SAFETY: Serialized test holds `_pool`; acquiring leaf lock resets static slot cleanly.
        unsafe {
            nv_rs_live_ecc_lock_acquire();
            let slot = live_ecc_slot_for(gpu_id, true).expect("live ecc slot");
            (&mut *ptr::addr_of_mut!(LIVE_ECC_STATES))[slot].clear();
            (&mut *ptr::addr_of_mut!(LIVE_ECC_EXPECTED_MASKS))[slot] = 0;
            (&mut *ptr::addr_of_mut!(LIVE_ECC_GENERATION))[slot] = 0;
            nv_rs_live_ecc_lock_release();
        }

        let mut base = FbpaEccSnapshot::zero();
        base.valid_subp_mask = 0xff;
        base.per_subp_sbe[0] = [10, 20];
        // SAFETY: Serialized test holds `_pool`; helpers acquire `nv_rs_live_ecc_lock` internally.
        unsafe {
            set_live_ecc_expected_mask(gpu_id, 1, facts.known_live_ecc_subp_mask());
            update_live_ecc_with_generation(gpu_id, 1, &base);
            sync_live_ecc_into_facts(gpu_id, 1, &mut facts);
        }
        assert!(facts.live_ecc.valid);
        assert_eq!(facts.live_ecc.dram_sbe, 0);

        let mut next = FbpaEccSnapshot::zero();
        next.valid_subp_mask = 0xff;
        next.per_subp_sbe[0] = [14, 21];
        // SAFETY: Serialized test holds `_pool`.
        unsafe {
            update_live_ecc_with_generation(gpu_id, 1, &next);
            sync_live_ecc_into_facts(gpu_id, 1, &mut facts);
        }
        assert!(facts.live_ecc.valid);
        assert_eq!(facts.live_ecc.per_subp_sbe[0], [4, 1]);
        assert_eq!(facts.live_ecc.dram_sbe, 5);

        // Reprobe at the same gpu_id with a newer generation must discard the old baseline,
        // and stale older non-zero generation (1 < 2) or mismatched sync generation must be rejected.
        let mut reprobe = FbpaEccSnapshot::zero();
        reprobe.valid_subp_mask = 0xff;
        reprobe.per_subp_sbe[0] = [30, 40];
        // SAFETY: Serialized test holds `_pool`.
        unsafe {
            set_live_ecc_expected_mask(gpu_id, 2, facts.known_live_ecc_subp_mask());
            update_live_ecc_with_generation(gpu_id, 2, &reprobe);
            sync_live_ecc_into_facts(gpu_id, 2, &mut facts);
        }
        assert!(facts.live_ecc.valid);
        assert_eq!(facts.live_ecc.dram_sbe, 0);

        let mut stale_gen1 = FbpaEccSnapshot::zero();
        stale_gen1.valid_subp_mask = 0xff;
        stale_gen1.per_subp_sbe[0] = [99, 99];
        // SAFETY: Serialized test holds `_pool`; delayed generation-1 worker poll OR teardown must not wipe gen 2.
        unsafe {
            set_live_ecc_expected_mask(gpu_id, 1, Some(0x03));
            update_live_ecc_with_generation(gpu_id, 1, &stale_gen1);
            release_live_ecc_slot_for_generation(gpu_id, Some(1));
            sync_live_ecc_into_facts(gpu_id, 2, &mut facts);
        }
        assert!(facts.live_ecc.valid);
        assert_eq!(facts.live_ecc.dram_sbe, 0);
        assert!(live_ecc_has_slot(gpu_id));
        // SAFETY: Serialized test holds `_pool`; syncing under wrong generation (3 != 2) clears live_ecc.
        unsafe {
            sync_live_ecc_into_facts(gpu_id, 3, &mut facts);
        }
        assert!(!facts.live_ecc.valid);
        assert_eq!(facts.live_ecc.dram_sbe, 0);

        // SAFETY: Serialized test holds `_pool`.
        unsafe {
            release_live_ecc_slot(gpu_id);
            // Retired generations (0, 1, 2) must never reclaim a slot or publish stale data after removal.
            update_live_ecc_with_generation(gpu_id, 0, &next);
            update_live_ecc_with_generation(gpu_id, 1, &stale_gen1);
            update_live_ecc_with_generation(gpu_id, 2, &next);
            set_live_ecc_expected_mask(gpu_id, 2, Some(0x03));
        }
        assert!(!live_ecc_has_slot(gpu_id));
        // SAFETY: Serialized test holds `_pool`.
        unsafe {
            sync_live_ecc_into_facts(gpu_id, 0, &mut facts);
            assert!(!facts.live_ecc.valid);
            sync_live_ecc_into_facts(gpu_id, 2, &mut facts);
            assert!(!facts.live_ecc.valid);
            // A strictly newer nonzero generation (3) may claim a fresh slot cleanly.
            set_live_ecc_expected_mask(gpu_id, 3, facts.known_live_ecc_subp_mask());
            update_live_ecc_with_generation(gpu_id, 3, &base);
            update_live_ecc_with_generation(gpu_id, 3, &next);
            sync_live_ecc_into_facts(gpu_id, 3, &mut facts);
            assert!(facts.live_ecc.valid);
            assert_eq!(facts.live_ecc.dram_sbe, 5);
            release_live_ecc_slot(gpu_id);
            sync_live_ecc_into_facts(gpu_id, 3, &mut facts);
        }
        assert!(!facts.live_ecc.valid);
        assert_eq!(facts.live_ecc.dram_sbe, 0);

        // GPU ID 0 (`0000:00:00.0`) must be accepted as a valid slot key for both live ECC and InfoROM v4.1.
        // SAFETY: Serialized test holds `_pool` and verifies gpu_id 0 cleanup before dropping.
        unsafe {
            set_live_ecc_expected_mask(0, 3, facts.known_live_ecc_subp_mask());
            update_live_ecc_with_generation(0, 3, &base);
            update_live_ecc_with_generation(0, 3, &next);
            sync_live_ecc_into_facts(0, 3, &mut facts);
            assert!(facts.live_ecc.valid);
            assert_eq!(facts.live_ecc.dram_sbe, 5);
            release_live_ecc_slot(0);
        }
        assert!(!live_ecc_has_slot(0));

        // SAFETY: Serialized test holds `_pool`.
        unsafe {
            let mut zero_gpu_entries = [[0u32; 8]; 16];
            zero_gpu_entries[0][4] = 99;
            let ir_handle = publish_inforom_ecc_v41(0, &zero_gpu_entries)
                .expect("inforom ecc v4.1 gpu_id 0 slot");
            ir_handle.with_table(|t| assert_eq!(t.map(|v| v[0][4]), Some(99)));
            release_inforom_slots(0);
            ir_handle.with_table(|t| assert!(t.is_none()));
        }

        // Regression (`gpt-6.3-astra`): round-robin churn of >64 removed GPUs must NOT evict
        // a suspended GPU's active generation record, so subsequent removal still retires it
        // and blocks delayed pollers from reclaiming a live-ECC slot.
        {
            let _retired_guard = LiveEccRetiredStateGuard::save();
            let suspended_gid = 0x0099_0000;
            // SAFETY: Serialized test holds `_pool`; helpers acquire `nv_rs_live_ecc_lock` internally.
            unsafe {
                set_live_ecc_expected_mask(suspended_gid, 7, Some(0xff));
                update_live_ecc_with_generation(suspended_gid, 7, &base);
                // Suspend (runtime stop without GPU removal): frees slot, keeps active_gen = 7.
                release_live_ecc_slot_for_generation(suspended_gid, Some(7));
                for k in 0..80u32 {
                    let churn_gid = 0x00a0_0000 + k;
                    set_live_ecc_expected_mask(churn_gid, 1, Some(0xff));
                    release_live_ecc_slot(churn_gid);
                }
                // Now remove the suspended GPU: its active_gen (7) must still be tracked and retired.
                release_live_ecc_slot(suspended_gid);
                update_live_ecc_with_generation(suspended_gid, 7, &next);
            }
            assert!(
                !live_ecc_has_slot(suspended_gid),
                "delayed poller from removed suspended GPU must not reclaim a slot after churn"
            );
        }

        // When full FbGeometry fails (e.g. L2/FBIO broadcast unavailable), refresh_live_fb_geometry
        // still decodes ecc_active_subp_mask from PTOP/FUSE so GV100 floorswept active polls succeed
        // while incomplete polls continue to fail closed.
        let mut gv100 = GpuFacts::new(0x1400_00a1, 0x1db6_10de, 0, 0xa1);
        gv100.ecc_enabled = true;
        refresh_live_fb_geometry(&mut gv100, &|off| match off {
            0x0002_2438 => Some(8),
            0x0002_243c => Some(16),
            0x0002_1d38 => Some(0x03),
            0x0002_1c14 => Some(0xf000), // FBPAs 0..11 active (12 FBPAs -> 0x00ff_ffff)
            0x0002_1c00 => Some(0),
            _ => Some(0xbad0_0000),
        });
        assert!(gv100.fb_geo.is_none());
        assert_eq!(gv100.ecc_active_subp_mask, Some(0x00ff_ffff));
        assert_eq!(gv100.expected_live_ecc_subp_mask(), 0x00ff_ffff);

        let mut gv100_snap = FbpaEccSnapshot::zero();
        gv100_snap.valid_subp_mask = 0x00ff_00ff;
        gv100_snap.per_subp_sbe[4] = [1, 2];
        gv100.update_live_ecc_from_snapshot(&gv100_snap);
        assert!(!gv100.live_ecc.valid);
        gv100_snap.valid_subp_mask = 0x00ff_ffff;
        gv100.update_live_ecc_from_snapshot(&gv100_snap);
        assert!(gv100.live_ecc.valid);
        assert_eq!(gv100.live_ecc.dram_sbe, 0);
        gv100_snap.per_subp_sbe[4] = [4, 2];
        gv100.update_live_ecc_from_snapshot(&gv100_snap);
        assert!(gv100.live_ecc.valid);
        assert_eq!(gv100.live_ecc.dram_sbe, 3);

        // Producer-established expected mask in slot survives sync_live_ecc_into_facts when
        // GpuFacts lacks both fb_geo and ecc_active_subp_mask.
        let gv100_id = 0x4201;
        let mut gv100_facts = GpuFacts::new(0x1400_00a1, 0x1db6_10de, 0, 0xa1);
        gv100_facts.ecc_enabled = true;
        // SAFETY: Serialized test holds `_pool` and cleans up slot `gv100_id` before exit.
        unsafe {
            set_live_ecc_expected_mask(gv100_id, 1, Some(0x00ff_ffff));
            let mut s0 = FbpaEccSnapshot::zero();
            s0.valid_subp_mask = 0x00ff_ffff;
            s0.per_subp_sbe[1] = [5, 0];
            update_live_ecc_with_generation(gv100_id, 1, &s0);
            s0.per_subp_sbe[1] = [9, 0];
            update_live_ecc_with_generation(gv100_id, 1, &s0);
            sync_live_ecc_into_facts(gv100_id, 1, &mut gv100_facts);
            assert!(gv100_facts.live_ecc.valid);
            assert_eq!(gv100_facts.live_ecc.dram_sbe, 4);
            assert_eq!(gv100_facts.ecc_active_subp_mask, Some(0x00ff_ffff));
            release_live_ecc_slot(gv100_id);
        }
    }

    #[test]
    fn live_ecc_suspend_resume_preserves_generation_until_gpu_remove() {
        let _pool = lock_test_engine_pool();
        let gpu_id = 0x4202;
        let mut facts = GpuFacts::new(0x1340_00a1, 0x1bb3_10de, 0x11d8_10de, 0xa1);
        facts.ecc_enabled = true;
        facts.ecc_active_subp_mask = Some(0xff);

        let mut base = FbpaEccSnapshot::zero();
        base.valid_subp_mask = 0xff;
        base.per_subp_sbe[0] = [10, 20];
        let mut next = FbpaEccSnapshot::zero();
        next.valid_subp_mask = 0xff;
        next.per_subp_sbe[0] = [13, 22];

        // SAFETY: Serialized test holds `_pool`; verifies suspend/resume preserves PCI generation
        // while subsequent GPU removal while suspended retires that generation.
        unsafe {
            set_live_ecc_expected_mask(gpu_id, 1, Some(0xff));
            update_live_ecc_with_generation(gpu_id, 1, &base);
            update_live_ecc_with_generation(gpu_id, 1, &next);
            sync_live_ecc_into_facts(gpu_id, 1, &mut facts);
            assert!(facts.live_ecc.valid);
            assert_eq!(facts.live_ecc.dram_sbe, 5);

            // Suspend runtime stop (`clear_live_ecc` -> `Some(1)`): clears slot without retiring gen 1.
            release_live_ecc_slot_for_generation(gpu_id, Some(1));
        }
        assert!(!live_ecc_has_slot(gpu_id));
        // SAFETY: Serialized test holds `_pool`.
        unsafe {
            sync_live_ecc_into_facts(gpu_id, 1, &mut facts);
            assert!(!facts.live_ecc.valid);

            // Resume restarts runtime with the SAME PCI generation (1) and establishes a fresh baseline.
            let mut resumed_base = FbpaEccSnapshot::zero();
            resumed_base.valid_subp_mask = 0xff;
            resumed_base.per_subp_sbe[0] = [2, 4];
            let mut resumed_next = FbpaEccSnapshot::zero();
            resumed_next.valid_subp_mask = 0xff;
            resumed_next.per_subp_sbe[0] = [5, 8];
            set_live_ecc_expected_mask(gpu_id, 1, Some(0xff));
            update_live_ecc_with_generation(gpu_id, 1, &resumed_base);
            update_live_ecc_with_generation(gpu_id, 1, &resumed_next);
            sync_live_ecc_into_facts(gpu_id, 1, &mut facts);
            assert!(facts.live_ecc.valid);
            assert_eq!(facts.live_ecc.dram_sbe, 7);

            // Suspend again, then remove the GPU while suspended: removal (`None`) must still retire gen 1.
            release_live_ecc_slot_for_generation(gpu_id, Some(1));
            release_live_ecc_slot(gpu_id);
            update_live_ecc_with_generation(gpu_id, 1, &resumed_base);
        }
        assert!(!live_ecc_has_slot(gpu_id));
        // SAFETY: Serialized test holds `_pool`.
        unsafe {
            sync_live_ecc_into_facts(gpu_id, 1, &mut facts);
            assert!(!facts.live_ecc.valid);
        }

        // Removal-before-churn regression: evicting a removed GPU's retired-gen record
        // after >64 distinct GPU IDs churn must raise `LIVE_ECC_EVICTED_RETIRED_FLOOR` so a
        // delayed poller for the removed GPU can NEVER reclaim a live telemetry slot, while
        // an active GPU that stayed in the table keeps publishing cleanly.
        let _retired_guard = LiveEccRetiredStateGuard::save();
        let active_gpu = 0x7700_0001u32;
        let removed_gpu = 0x7700_0002u32;
        let mut active_snap = FbpaEccSnapshot::zero();
        active_snap.valid_subp_mask = 0x3;
        active_snap.per_subp_sbe[0] = [1, 2];
        // SAFETY: Serialized test holds `_pool`; helpers acquire `nv_rs_live_ecc_lock` internally.
        unsafe {
            update_live_ecc_with_generation(active_gpu, 5, &active_snap);
            update_live_ecc_with_generation(removed_gpu, 10, &active_snap);
            release_live_ecc_slot(removed_gpu);
            for k in 0..80u32 {
                let churn_id = 0x7700_1000 + k;
                let churn_gen = 20 + u64::from(k);
                update_live_ecc_with_generation(churn_id, churn_gen, &active_snap);
                release_live_ecc_slot(churn_id);
            }
        }
        // Delayed poller for `removed_gpu` (gen 10) must stay blocked even if `gpu_registry`
        // still reports gen 10 live before worker join (via `LIVE_ECC_EVICTED_RETIRED_ENTRIES`),
        // and must STILL stay blocked after >128 distinct GPU churns overflow both 64-entry
        // tables (via `LIVE_ECC_EVICTED_OVERFLOW_FLOOR`).
        with_live_ecc_lock(|| {
            // SAFETY: `with_live_ecc_lock` holds `nv_rs_live_ecc_lock`.
            unsafe {
                assert_eq!(live_ecc_retired_gen_locked(removed_gpu, true), 10);
                assert_eq!(live_ecc_retired_gen_locked(removed_gpu, false), 10);
            }
        });
        // SAFETY: Serialized test holds `_pool`.
        unsafe {
            for k in 80..160u32 {
                let churn_id = 0x7700_1000 + k;
                let churn_gen = 20 + u64::from(k);
                update_live_ecc_with_generation(churn_id, churn_gen, &active_snap);
                release_live_ecc_slot(churn_id);
            }
        }
        with_live_ecc_lock(|| {
            // SAFETY: `with_live_ecc_lock` holds `nv_rs_live_ecc_lock`.
            unsafe {
                assert!(
                    live_ecc_retired_gen_locked(removed_gpu, true) >= 10,
                    "retired gen 10 must not bypass floor after >128 distinct GPU churns"
                );
                assert!(live_ecc_retired_gen_locked(removed_gpu, false) >= 10);
            }
        });
        // SAFETY: Serialized test holds `_pool`.
        unsafe {
            update_live_ecc_with_generation(removed_gpu, 10, &active_snap);
        }
        assert!(!live_ecc_has_slot(removed_gpu));
        // Active GPU (gen 5) remained in the table and still updates cleanly.
        active_snap.per_subp_sbe[0] = [4, 5];
        // SAFETY: Serialized test holds `_pool`.
        unsafe {
            update_live_ecc_with_generation(active_gpu, 5, &active_snap);
        }
        assert!(live_ecc_has_slot(active_gpu));
        // SAFETY: Serialized test holds `_pool`.
        unsafe {
            release_live_ecc_slot(active_gpu);
            // Concurrent publish vs remove under the real `nv_rs_live_ecc_lock` spinlock.
            // Seed `conc_gpu` at `conc_gen` first so `release_live_ecc_slot(conc_gpu)` retires
            // `conc_gen` deterministically regardless of OS thread scheduling.
            let conc_gpu = 0x7700_2000u32;
            let conc_gen = 200u64;
            let snap_copy = active_snap;
            update_live_ecc_with_generation(conc_gpu, conc_gen, &snap_copy);
            let publisher = std::thread::spawn(move || {
                for _ in 0..200 {
                    update_live_ecc_with_generation(conc_gpu, conc_gen, &snap_copy);
                }
            });
            for _ in 0..50 {
                release_live_ecc_slot_for_generation(conc_gpu, Some(conc_gen));
                std::thread::yield_now();
            }
            release_live_ecc_slot(conc_gpu);
            publisher.join().unwrap();
            assert!(!live_ecc_has_slot(conc_gpu));
        }
    }

    #[test]
    fn live_ecc_narrowing_expected_mask_recomputes_validity_and_unopened_registered_gpu_survives_floor()
    {
        let _pool = lock_test_engine_pool();
        let gpu_id = 0x4277;
        let gen_id = 3u64;
        let mut facts = GpuFacts::new(0x1340_00a1, 0x1bb3_10de, 0x11d8_10de, 0xa1);
        facts.ecc_enabled = true;
        // Before fb_geo is available, expected mask is unknown (`None` -> fail-closed `u32::MAX`),
        // so an 8-subp (0xff) snapshot leaves the slot invalid (`valid == false`).
        let mut snap = FbpaEccSnapshot::zero();
        for p in 0..4usize {
            for s in 0..2usize {
                snap.valid_subp_mask |= 1u32 << (p * 2 + s);
            }
        }
        // SAFETY: serialized under `_pool` in host unit test.
        unsafe {
            set_live_ecc_expected_mask(gpu_id, gen_id, None);
            update_live_ecc_with_generation(gpu_id, gen_id, &snap);
            sync_live_ecc_into_facts(gpu_id, gen_id, &mut facts);
        }
        assert!(!facts.live_ecc.valid);

        // A full 16-partition GPU (`Some(u32::MAX)`) marks `LIVE_ECC_EXPECTED_MASK_KNOWN` true so
        // runtime ticks do not re-read PTOP/FUSE registers every second.
        let full_gpu_id = 0x4278;
        // SAFETY: serialized under `_pool` in host unit test.
        unsafe { set_live_ecc_expected_mask(full_gpu_id, 1, None) };
        let slot_before = with_live_ecc_lock(|| {
            // SAFETY: `with_live_ecc_lock` holds `nv_rs_live_ecc_lock`.
            unsafe {
                let slot = live_ecc_slot_for(full_gpu_id, false).unwrap();
                assert!(!(*ptr::addr_of!(LIVE_ECC_EXPECTED_MASK_KNOWN))[slot]);
                slot
            }
        });
        // SAFETY: serialized under `_pool` in host unit test.
        unsafe { set_live_ecc_expected_mask(full_gpu_id, 1, Some(u32::MAX)) };
        with_live_ecc_lock(|| {
            // SAFETY: `with_live_ecc_lock` holds `nv_rs_live_ecc_lock`.
            unsafe {
                assert!((*ptr::addr_of!(LIVE_ECC_EXPECTED_MASK_KNOWN))[slot_before]);
                assert_eq!((*ptr::addr_of!(LIVE_ECC_EXPECTED_MASKS))[slot_before], u32::MAX);
            }
        });
        // SAFETY: serialized under `_pool` in host unit test.
        unsafe { release_live_ecc_slot(full_gpu_id) };

        // Once fb_geo narrows the expected mask to 0xff (all bits present in the slot),
        // `sync_live_ecc_into_facts` reconciles validity immediately without waiting for the next poll.
        facts.fb_geo = Some(nv_rs_core::rmapi::gpu::FbGeometry {
            bus_width: 256,
            ram_type: 0x0c,
            fbp_count: 4,
            fbp_mask: 0x0f,
            partition_mask: 0x0f,
            l2_cache_bytes: 2 * 1024 * 1024,
            ltc_count: 8,
            lts_count: 16,
            active_subp_mask: 0xff,
        });
        // SAFETY: serialized under `_pool` in host unit test.
        unsafe { sync_live_ecc_into_facts(gpu_id, gen_id, &mut facts) };
        assert!(facts.live_ecc.valid);
        assert_eq!(facts.live_ecc.valid_subp_mask, 0xff);

        // If expected mask widens to include an unpopulated partition (0x3ff), validity stays false.
        facts.fb_geo = Some(nv_rs_core::rmapi::gpu::FbGeometry {
            bus_width: 320,
            ram_type: 0x0c,
            fbp_count: 5,
            fbp_mask: 0x1f,
            partition_mask: 0x1f,
            l2_cache_bytes: 2 * 1024 * 1024,
            ltc_count: 10,
            lts_count: 20,
            active_subp_mask: 0x3ff,
        });
        // SAFETY: serialized under `_pool` in host unit test.
        unsafe { sync_live_ecc_into_facts(gpu_id, gen_id, &mut facts) };
        assert!(!facts.live_ecc.valid);

        // SAFETY: serialized under `_pool` in host unit test.
        unsafe { release_live_ecc_slot(gpu_id) };
        let _retired_guard = LiveEccRetiredStateGuard::save();
        // A registered-but-unopened GPU pins its generation in `LIVE_ECC_ACTIVE_GENS` before
        // first open, so advancing BOTH `LIVE_ECC_EVICTED_RETIRED_FLOOR` and
        // `LIVE_ECC_EVICTED_OVERFLOW_FLOOR` past its generation never rejects its later
        // ECC publication.
        let unopened_gpu = 0x9999u32;
        let unopened_gen = 5u64;
        // SAFETY: serialized under `_pool` in host unit test.
        unsafe { record_live_ecc_active_generation(unopened_gpu, unopened_gen) };
        with_live_ecc_lock(|| {
            // SAFETY: `with_live_ecc_lock` holds `nv_rs_live_ecc_lock`.
            unsafe {
                *ptr::addr_of_mut!(LIVE_ECC_EVICTED_RETIRED_FLOOR) = 100;
                *ptr::addr_of_mut!(LIVE_ECC_EVICTED_OVERFLOW_FLOOR) = 100;
                assert_eq!(
                    live_ecc_retired_gen_locked(unopened_gpu, true),
                    unopened_gen - 1
                );
                // Unlisted GPUs stay blocked by the overflow/retired floors (100).
                assert_eq!(live_ecc_retired_gen_locked(0x9998, true), 100);
                assert_eq!(live_ecc_retired_gen_locked(0x9998, false), 100);
            }
        });
        // SAFETY: serialized under `_pool` in host unit test.
        unsafe { set_live_ecc_expected_mask(unopened_gpu, unopened_gen, Some(0x3ff)) };
        assert!(live_ecc_has_slot(unopened_gpu));
        // SAFETY: serialized under `_pool` in host unit test.
        unsafe { release_live_ecc_slot(unopened_gpu) };

        // Remove -> evict into secondary table -> reprobe as newer gen -> delayed older-gen
        // publication must still be rejected while the newer reprobed gen is admitted.
        let reprobe_gpu = 0x9997u32;
        let old_gen = 10u64;
        let new_gen = 200u64;
        with_live_ecc_lock(|| {
            // SAFETY: `with_live_ecc_lock` holds `nv_rs_live_ecc_lock`.
            unsafe { live_ecc_record_evicted_retired_locked(reprobe_gpu, old_gen) };
        });
        // SAFETY: serialized under `_pool` in host unit test.
        unsafe { record_live_ecc_active_generation(reprobe_gpu, new_gen) };
        with_live_ecc_lock(|| {
            // SAFETY: `with_live_ecc_lock` holds `nv_rs_live_ecc_lock`.
            unsafe {
                assert!(live_ecc_retired_gen_locked(reprobe_gpu, true) >= old_gen);
                assert!(live_ecc_retired_gen_locked(reprobe_gpu, true) < new_gen);
            }
        });
        // SAFETY: serialized under `_pool` in host unit test.
        unsafe { set_live_ecc_expected_mask(reprobe_gpu, old_gen, Some(0x3ff)) };
        assert!(
            !live_ecc_has_slot(reprobe_gpu),
            "delayed publication from evicted old generation must be rejected after reprobe"
        );
        // SAFETY: serialized under `_pool` in host unit test.
        unsafe { set_live_ecc_expected_mask(reprobe_gpu, new_gen, Some(0x3ff)) };
        assert!(
            live_ecc_has_slot(reprobe_gpu),
            "reprobed active generation must still be admitted"
        );
        // SAFETY: serialized under `_pool` in host unit test.
        unsafe { release_live_ecc_slot(reprobe_gpu) };
    }
}
