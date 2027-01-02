//! Copied-buffer FFI for the isolated nvidia-rsctl control device.
#![cfg_attr(not(feature = "host"), no_std)]
mod acr_bringup;
mod adapter_start;
mod bar1_bringup;
mod bar1_dynamic_hw;
mod bar2_io;
#[allow(dead_code)]
mod bar2_tables;
#[allow(dead_code)]
mod clock;
#[allow(dead_code)]
mod clock_store;
#[cfg(feature = "codegen_audit")]
mod codegen_audit;
#[allow(dead_code)]
mod device_software;
#[cfg(not(nv_rs_edu_guest))]
mod devinit_bringup;
#[allow(dead_code)]
mod gp104_bar1_dynamic;
#[cfg(not(nv_rs_edu_guest))]
mod gp104_pmu_i2c;
#[cfg(not(nv_rs_edu_guest))]
#[allow(dead_code)]
mod gp104_video;
#[cfg(not(nv_rs_edu_guest))]
#[allow(dead_code)]
mod gp104_video_fw;
#[allow(dead_code)]
mod dma;
#[cfg(not(nv_rs_edu_guest))]
mod gp100_devinit;
#[cfg(not(nv_rs_edu_guest))]
mod gp100_events;
#[cfg(not(nv_rs_edu_guest))]
mod gp100_pmu_reset;
#[allow(dead_code)]
mod fault_bar2;
#[allow(dead_code)]
mod fault_owner;
#[allow(dead_code)]
mod fault_ring;
#[allow(dead_code)]
mod fault_thread;
#[allow(dead_code)]
mod fifo;
mod fifo_bringup;
#[allow(dead_code)]
mod fifo_ids;
#[allow(dead_code)]
mod fifo_init;
#[allow(dead_code)]
mod fifo_memory;
#[allow(dead_code)]
mod fifo_methods;
#[allow(dead_code)]
mod fifo_ramfc;
#[allow(dead_code)]
mod fifo_reset;
#[allow(dead_code)]
mod firmware;
mod firmware_pack;
#[cfg(not(nv_rs_edu_guest))]
mod ga10x;
#[cfg(not(nv_rs_edu_guest))]
mod ga10x_bar2;
#[cfg(not(nv_rs_edu_guest))]
mod ga10x_events;
#[cfg(not(nv_rs_edu_guest))]
mod ga10x_gsp;
#[cfg(not(nv_rs_edu_guest))]
#[allow(dead_code)]
mod ga10x_kchan;
#[cfg(not(nv_rs_edu_guest))]
mod ga10x_mem;
#[cfg(not(nv_rs_edu_guest))]
mod ga10x_objects;
#[cfg(not(nv_rs_edu_guest))]
mod ga10x_scrub;
#[cfg(not(nv_rs_edu_guest))]
mod gp100_signed_gr;
#[allow(dead_code)]
mod gpu;
#[allow(dead_code)]
mod gpu_registry;
#[cfg(not(nv_rs_edu_guest))]
mod gp102_events;
mod gr_bringup;
mod gsp_bringup;
mod gsp_quarantine;
#[cfg(not(nv_rs_edu_guest))]
mod gsp_retire;
#[cfg(not(nv_rs_edu_guest))]
mod gsp_route;
#[cfg(not(nv_rs_edu_guest))]
mod gv100_objbus_load;
#[allow(dead_code)]
mod gv11b_platform;
#[allow(dead_code)]
mod hypervisor;
#[allow(dead_code)]
mod instance;
#[allow(dead_code)]
mod irq;
mod kernel_vec;
#[allow(dead_code)]
mod lsf_image;
#[allow(dead_code)]
mod mmu_init;
#[allow(dead_code)]
mod modeset_ffi;
#[allow(dead_code)]
mod nano_timer;
#[allow(dead_code)]
mod native_channel;
#[allow(dead_code)]
mod native_program;
mod nvdec_bringup;
#[allow(dead_code)]
mod page_tables;
#[allow(dead_code)]
mod pci;
#[allow(dead_code)]
mod pf_software;
mod pmu_bringup;
mod protocol;
#[allow(dead_code)]
mod registry;
#[allow(dead_code)]
mod rm_device_controls;
#[allow(dead_code)]
mod rm_devices;
mod rmapi_engine;
mod rmapi_node;
#[allow(dead_code)]
mod rom;
#[allow(dead_code)]
mod rom_acquire;
#[allow(dead_code)]
mod rom_cache;
#[allow(dead_code)]
mod rom_fw;
#[allow(dead_code)]
mod rom_source;
#[allow(dead_code)]
mod runtime_threads;
#[allow(dead_code)]
mod scheduling;
#[allow(dead_code)]
mod shared_bar2;
#[allow(dead_code)]
mod small_vm;
#[allow(dead_code)]
mod software_manager;
#[allow(dead_code)]
mod system_memory;
mod system_memory_ffi;
#[allow(dead_code)]
mod system_os;
#[allow(dead_code)]
mod system_platform;
#[allow(dead_code)]
mod thread;
#[allow(dead_code)]
mod thread_state;
#[allow(dead_code)]
mod timeout_runtime;
#[allow(dead_code)]
mod timer;
#[allow(dead_code)]
mod timer_event;
#[allow(dead_code)]
mod uvm_interface_ffi;
#[cfg(not(nv_rs_edu_guest))]
mod uvm_kchan;
#[cfg(not(nv_rs_edu_guest))]
mod uvm_r620;
mod uvm_node;
#[allow(dead_code)]
mod vram;
#[allow(dead_code)]
mod wpr_shadow;
use core::{mem, ptr, slice};
use protocol::{Device, File};
#[cfg(not(feature = "host"))]
#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    #[cfg(target_arch = "x86_64")]
    // SAFETY: `ud2` is a defined trap instruction in kernel panic context and never returns.
    unsafe {
        core::arch::asm!("ud2", options(noreturn, nostack))
    }
    #[cfg(target_arch = "aarch64")]
    // SAFETY: `brk #0` is a defined trap instruction in kernel panic context and never returns.
    unsafe {
        core::arch::asm!("brk #0", options(noreturn, nostack))
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    loop {}
}
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_protocol_version() -> u32 {
    2
}
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_gpu_capabilities() -> u64 {
    0
}
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_device_size() -> usize {
    mem::size_of::<Device>()
}
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_file_size() -> usize {
    mem::size_of::<File>()
}
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_state_align() -> usize {
    mem::align_of::<Device>().max(mem::align_of::<File>())
}
fn valid<T>(p: *mut T) -> bool {
    !p.is_null() && (p as usize).is_multiple_of(mem::align_of::<T>())
}
// C provides valid exclusive storage and holds device/file mutexes. No wire
// user pointer is dereferenced in the Rust layer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_device_init(p: *mut Device) -> i32 {
    // SAFETY: Caller supplies exclusively owned, `size_of::<Device>()`-byte storage; `valid(p)`
    // checks non-null and alignment before writing zero bytes across `Device`.
    unsafe {
        if !valid(p) {
            return -22;
        }
        // Device is an EventTable made of zero-valid numeric/bool fields. Do not add
        // non-zero-valid variants here without changing this in-place initialization.
        for i in 0..mem::size_of::<Device>() {
            ptr::write_volatile(p.cast::<u8>().add(i), 0);
        }
        0
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_file_open(d: *mut Device, f: *mut File) -> i32 {
    // SAFETY: C (`nv_rs_open`) holds `nv_rs_device_lock` for initialized `d` and passes freshly
    // allocated, not-yet-published `File` storage `f` (`context->state`), giving exclusive access
    // to both; `valid(d)` and `valid(f)` check non-null and alignment.
    unsafe {
        if !valid(d) || !valid(f) {
            return -22;
        }
        match (&mut *d).open_handle() {
            Ok(handle) => {
                // Static valid template copied as MaybeUninit bytes preserves padding and
                // avoids large automatic File temporaries/GOT memcpy calls in kernel code.
                let src = ptr::addr_of!(protocol::EMPTY_FILE).cast::<mem::MaybeUninit<u8>>();
                let dst = f.cast::<mem::MaybeUninit<u8>>();
                for i in 0..mem::size_of::<File>() {
                    ptr::write_volatile(dst.add(i), ptr::read_volatile(src.add(i)));
                }
                ptr::write(ptr::addr_of_mut!((*f).handle), Some(handle));
                0
            }
            Err(e) => e,
        }
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_file_close(d: *mut Device, f: *mut File) -> i32 {
    // SAFETY: C holds the device/file mutexes and provides initialized, exclusively owned `Device`
    // and `File` pointers; `valid(d)` and `valid(f)` check non-null and alignment.
    unsafe {
        if !valid(d) || !valid(f) {
            return -22;
        }
        (&mut *d).close(&mut *f)
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_ioctl(
    d: *mut Device,
    f: *mut File,
    command: u32,
    data: *mut u8,
    length: usize,
) -> i32 {
    // SAFETY: C holds the device/file mutexes and provides initialized `d`/`f` plus a writable
    // kernel buffer `data[..length]`; pointer null/alignment and `length <= OUTER_MAX` are checked.
    unsafe {
        if !valid(d) || !valid(f) || data.is_null() || length > protocol::OUTER_MAX {
            return -22;
        }
        (&mut *d).ioctl(&mut *f, command, slice::from_raw_parts_mut(data, length))
    }
}
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_event_selftest() -> i32 {
    use nv_rs_core::events::{EventError, EventTable};
    let mut t = EventTable::<2, 1>::new();
    let Ok(f) = t.open_file() else { return -22 };
    let Ok(e) = t.allocate(f, 7, 9) else {
        return -22;
    };
    let Ok(p) = t.begin_post(e) else { return -22 };
    if t.close_file(f) != Err(EventError::Busy) {
        return -22;
    }
    if t.finish_post(p).is_err() {
        return -22;
    }
    if t.event_state(e) != Err(EventError::Stale) {
        return -22;
    }
    if t.close_file(f).is_err() {
        return -22;
    }
    0
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nested_plan(
    command: u32,
    data: *const u8,
    length: usize,
    pointer: *mut u64,
    size: *mut usize,
) -> i32 {
    // SAFETY: C provides readable `data[..length]` and writable out-pointers `pointer`/`size`;
    // null/alignment and `length <= OUTER_MAX` are checked before access.
    unsafe {
        if data.is_null() || !valid(pointer) || !valid(size) || length > protocol::OUTER_MAX {
            return -22;
        }
        match protocol::nested_plan(command, slice::from_raw_parts(data, length)) {
            Ok((address, bytes)) => {
                ptr::write(pointer, address);
                ptr::write(size, bytes);
                0
            }
            Err(e) => e,
        }
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rm_ioctl(
    d: *mut Device,
    f: *mut File,
    command: u32,
    data: *mut u8,
    length: usize,
    nested: *mut u8,
    nested_length: usize,
) -> i32 {
    // SAFETY: C holds device/file mutexes and provides initialized `d`/`f` plus disjoint writable
    // kernel buffers `data[..length]` and (when `nested_length > 0`) `nested[..nested_length]`;
    // null, alignment, and length bounds are checked before creating references.
    unsafe {
        if !valid(d)
            || !valid(f)
            || data.is_null()
            || length > protocol::OUTER_MAX
            || nested_length > isize::MAX as usize
        {
            return -22;
        }
        let params = if nested_length == 0 {
            None
        } else {
            if nested.is_null() {
                return -22;
            }
            Some(slice::from_raw_parts_mut(nested, nested_length))
        };
        (&mut *d).rm_ioctl(
            &mut *f,
            command,
            slice::from_raw_parts_mut(data, length),
            params,
        )
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rm_preflight(
    d: *mut Device,
    f: *mut File,
    command: u32,
    data: *mut u8,
    length: usize,
) -> i32 {
    // SAFETY: C holds device/file mutexes and provides initialized `d`/`f` plus writable
    // `data[..length]`; null, alignment, and `length <= OUTER_MAX` are checked before access.
    unsafe {
        if !valid(d) || !valid(f) || data.is_null() || length > protocol::OUTER_MAX {
            return -22;
        }
        (&mut *d).rm_preflight(&mut *f, command, slice::from_raw_parts_mut(data, length))
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nested_copy_error(
    command: u32,
    data: *mut u8,
    length: usize,
    output: bool,
) -> i32 {
    // SAFETY: C provides a writable kernel buffer `data[..length]`; null and `length <= OUTER_MAX`
    // are checked before constructing the mutable slice.
    unsafe {
        if data.is_null() || length > protocol::OUTER_MAX {
            return -22;
        }
        protocol::nested_copy_error(command, slice::from_raw_parts_mut(data, length), output)
    }
}
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_pci_admitted(
    class: u8,
    subclass: u32,
    vendor: u16,
    device: u16,
    subvendor: u16,
    subdevice: u16,
    named: bool,
) -> bool {
    if !nv_rs_core::hardware::pci_admitted(class, subclass, vendor, device, subvendor, subdevice) {
        return false;
    }
    unsafe extern "C" {
        fn nv_rs_hardware_inventory() -> bool;
    }
    // SAFETY: gpu_owner.c defines this with the same signature; it takes no arguments and
    // only returns a module parameter that is fixed at load.
    let inventory = unsafe { nv_rs_hardware_inventory() };
    nv_rs_core::hardware::claim_allowed(device, inventory, named)
}

/// Returns whether the user opted in via `experimental_kepler=1` (default: `false`).
/// Used to keep upcoming Kepler runtime and standalone `nvidia_rs_kepler_drm.ko`
/// display wiring fail-closed (`-EOPNOTSUPP`) by default.
#[allow(dead_code)]
pub(crate) fn experimental_kepler_enabled() -> bool {
    unsafe extern "C" {
        fn nv_rs_experimental_kepler() -> bool;
    }
    // SAFETY: gpu_owner.c defines this with the same signature; it takes no arguments and
    // only returns a module parameter that is fixed at load.
    unsafe { nv_rs_experimental_kepler() }
}

/// CPU manager startup precedes PCI registration; shutdown follows all owner
/// queues. Failed shutdown retains its resources and must prevent module unload.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_software_manager_init() -> i32 {
    hypervisor::BuildProduct::current()
        .map_err(|_| -95)
        .and_then(|product| {
            let detection =
                nv_rs_core::hypervisor::detect_current_with_passthru_x86(product.is_vgx_hyper());
            software_manager::initialize_detected(detection)
        })
        .and_then(|()| runtime_threads::initialize())
        .map_or_else(|error| error, |()| 0)
}
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_software_manager_shutdown() -> i32 {
    runtime_threads::shutdown()
        .and_then(|()| software_manager::shutdown())
        .map_or_else(|error| error, |()| 0)
}
/// # Safety
/// Caller owns a live managed GPU base and invokes the actual software adapter
/// factory boundary, not PCI preparation. Physical HAL/access-policy admission
/// is held by the parent RM procedure. This constructs CPU state only.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_software_prepare(storage: *mut gpu::KernelGpu) -> i32 {
    // SAFETY: Caller owns a live managed `KernelGpu` storage slot; `acquire_pinned` validates
    // and pins the storage before constructing CPU-only adapter state.
    unsafe {
        let lease = match gpu::GpuLease::acquire_pinned(storage) {
            Ok(lease) => lease,
            Err(error) => return error,
        };
        let mut guard = match lease.lock_register_io() {
            Ok(guard) => guard,
            Err(error) => return error,
        };
        guard
            .with_power(|guard| {
                device_software::prepare(&lease, guard).map_err(|error| error.kernel)?;
                adapter_start::configure_timeout(
                    &lease,
                    guard,
                    nv_rs_gpu_software_prepare as *const () as u64,
                )
            })
            .and_then(|result| result)
            .map_or_else(|error| error, |()| 0)
    }
}

/// Polls live telemetry for `/sys/class/hwmon` on an active GA10x+ (GSP-RM) or GP100/GP102 GPU.
///
/// # Safety
/// - If `out` is non-null, it must be valid, properly aligned, initialized, and exclusively
///   writable as `HwmonSample` for the duration of this call.
/// - Caller must hold `nv_rs_rmapi_node_lock`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_ga10x_hwmon_poll(
    gpu_id: u32,
    out: *mut nv_rs_core::gpu::hwmon_telemetry::HwmonSample,
) -> i32 {
    #[cfg(not(nv_rs_edu_guest))]
    {
        if !out.is_null() && !ga10x::is_ga10x(gpu_id) {
            // SAFETY: Caller guarantees `out` is valid, aligned, initialized, and exclusively
            // writable when non-null, and that `nv_rs_rmapi_node_lock` is held.
            if let Some(rc) = unsafe { rmapi_node::poll_legacy_hwmon_locked(gpu_id, &mut *out) } {
                return rc;
            }
        }
        ga10x::hwmon_poll(gpu_id, out)
    }
    #[cfg(nv_rs_edu_guest)]
    {
        let _ = (gpu_id, out);
        -19
    }
}

/// The RUSD session of `gpu_id` (0: none): the hwmon adapter serves a value it read from the buffer only while the
/// session it was read in is the current one. Needs no lock.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_ga10x_hwmon_session(gpu_id: u32) -> u32 {
    #[cfg(not(nv_rs_edu_guest))]
    {
        ga10x::rusd_session(gpu_id)
    }
    #[cfg(nv_rs_edu_guest)]
    {
        let _ = gpu_id;
        0
    }
}

/// ACPI NVPCF power-mode notify (`0xc0`): posts `NV2080_NOTIFIERS_NVPCF_EVENTS`.
/// Caller must hold `nv_rs_rmapi_node_lock`.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_ga10x_nvpcf_event() {
    #[cfg(not(nv_rs_edu_guest))]
    // SAFETY: Caller holds `nv_rs_rmapi_node_lock` per the C FFI contract above.
    unsafe {
        rmapi_node::ga10x_nvpcf_event();
    }
}

/// Reads the GSP-RM LibOS log stream of a GA10x+ GPU for debugfs (`gsp_log_adapter.c`).
/// After GSP-RM teardown the retained host mirrors are served until the GPU is removed or a new boot is attempted.
/// Caller must hold `nv_rs_rmapi_node_lock`.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_ga10x_gsp_log_read(gpu_id: u32, off: u64, dst: *mut u8, len: usize, layout: *mut u32) -> isize {
    #[cfg(not(nv_rs_edu_guest))]
    {
        ga10x::gsp_log_read(gpu_id, off, dst, len, layout)
    }
    #[cfg(nv_rs_edu_guest)]
    {
        let _ = (gpu_id, off, dst, len, layout);
        -19
    }
}

/// Ends the GPU work of every program on `gpu_id` without a reset (`ga10x_objects::end_clients`): 0, or an errno when some
/// may go on. Caller must be inside the entry gate and hold `nv_rs_rmapi_node_lock`.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_ga10x_end_programs(gpu_id: u32) -> i32 {
    #[cfg(not(nv_rs_edu_guest))]
    {
        gsp_route::end_programs(gpu_id).map_or_else(|e| e, |_| 0)
    }
    #[cfg(nv_rs_edu_guest)]
    {
        let _ = gpu_id;
        -19
    }
}

/// Applies AC/battery power-source state (`0x2080_205b`) on an active GA10x+ GPU.
/// Caller must hold `nv_rs_rmapi_node_lock`.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_ga10x_set_power_source(
    gpu_id: u32,
    on_battery: u32,
    out_aux_state: *mut u32,
    out_has_aux: *mut bool,
) -> i32 {
    #[cfg(not(nv_rs_edu_guest))]
    {
        ga10x::set_power_source(gpu_id, on_battery, out_aux_state, out_has_aux)
    }
    #[cfg(nv_rs_edu_guest)]
    {
        let _ = (gpu_id, on_battery, out_aux_state, out_has_aux);
        -19
    }
}

/// Applies ACPI D-notifier aux power state (`0x2080_2092`) on an active GA10x+ GPU.
/// Caller must hold `nv_rs_rmapi_node_lock`.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_ga10x_set_aux_power_state(
    gpu_id: u32,
    aux_state: u32,
    out_aux_state: *mut u32,
    out_has_aux: *mut bool,
) -> i32 {
    #[cfg(not(nv_rs_edu_guest))]
    {
        ga10x::set_aux_power_state(gpu_id, aux_state, out_aux_state, out_has_aux)
    }
    #[cfg(nv_rs_edu_guest)]
    {
        let _ = (gpu_id, aux_state, out_aux_state, out_has_aux);
        -19
    }
}

/// Synchronizes live sysfs GSP-RM clock offsets and GPC clock ceiling onto all active GA10x+ GPUs.
/// Returns `true` when every active GPU settled cleanly, or `false` if a bounded retry is needed.
/// Caller must hold `nv_rs_rmapi_node_lock`.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_ga10x_sync_clock_overrides() -> bool {
    #[cfg(not(nv_rs_edu_guest))]
    {
        ga10x::sync_clock_overrides()
    }
    #[cfg(nv_rs_edu_guest)]
    {
        true
    }
}

/// Synchronizes live sysfs opt-in laptop TGP target onto all active mobile GA10x+ GPUs.
/// Returns `0` when settled, `1` when bounded apply retries remain, `2` for a fresh apply retry
/// that resets apply backoff after a clean restore, or `3` when an unconfirmed rollback/restore
/// still requires retrying until confirmed.
/// Caller must hold `nv_rs_rmapi_node_lock`.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_ga10x_sync_laptop_tgp_overrides() -> u32 {
    #[cfg(not(nv_rs_edu_guest))]
    {
        ga10x::sync_laptop_tgp_overrides()
    }
    #[cfg(nv_rs_edu_guest)]
    {
        0
    }
}

/// Returns `true` (and writes the recorded failure status to `last_status_out` when non-null) if
/// a newly probed GPU with PCIe DSN `dsn` already has an unconfirmed teardown laptop TGP restore
/// obligation surviving across unbind/rebind. Caller must hold `nv_rs_rmapi_node_lock`.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_ga10x_pending_tgp_restore_for_probe(
    dsn: u64,
    last_status_out: *mut u32,
) -> bool {
    #[cfg(not(nv_rs_edu_guest))]
    {
        match ga10x::pending_tgp_restore_for_probe(dsn) {
            Some(st) => {
                if !last_status_out.is_null() {
                    // SAFETY: caller passes a valid writable `u32` pointer (or null).
                    unsafe { *last_status_out = st };
                }
                true
            }
            None => false,
        }
    }
    #[cfg(nv_rs_edu_guest)]
    {
        let _ = (dsn, last_status_out);
        false
    }
}
