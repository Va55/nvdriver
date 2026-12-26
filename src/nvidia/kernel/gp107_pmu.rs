//! GP107 PMU startup and shutdown on the authenticated firmware image.
//!
//! The caller owns the saved framebuffer range, the exclusive register lease,
//! and the ACR rollback. The transport lives until the caller closes it.

use crate::kernel_vec::KernelVec;
use core::{
    ffi::c_void,
    sync::atomic::{fence, Ordering},
};
use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::gp107_boost;
use nv_rs_core::gpu::gp107_clock_transition::{
    FllClocks, LogicRail, OperatingPoint, VoltageAction, GPC2CLK, SYS2CLK, XBAR2CLK,
};
use nv_rs_core::gpu::gp107_pmu_init::Framebuffer;
use nv_rs_core::gpu::{
    gp107_clock_control, gp107_clock_domains, gp107_clock_fll, gp107_clock_points,
    gp107_clock_programs, gp107_clock_pstate, gp107_clock_thermal, gp107_clock_transition,
    gp107_clock_vfe, gp107_clock_vin, gp107_pmu_init, gp107_voltage, gp10x_boost3, gp10x_fan,
    gp10x_mclk_p0, gr_level, pmgr_i2c, pmu_bar2, pmu_events, pmu_fbq, pmu_irq_service,
    pmu_level, pmu_ls_start, pmu_unload, pmu_volt,
};

use super::{
    instance_image, nv_rs_bringup_note, nv_rs_os_schedule_tick, reset_falcon, write_image,
    Aperture, ImageBuffer, PAGE, PMU, SEC2,
};
use crate::{clock::LinuxClock, gpu::LockedGpuRegisters};
use crate::gp107_firmware::read_snapshot;

const DEADLINE_NS: u64 = 2_000_000_000;
const INVALID_STATE: NvStatus = NvStatus(0x40);
const IO_ERROR: NvStatus = NvStatus(0xffff);
const BOOT_VECTOR: u32 = 0x5e00;
const OS_WORD: u32 = 0x0249_8436;
const BUILD_MAGIC_OFFSET: u64 = 0x1_0610;
const BUS_FLUSH: u32 = 0x7_0000;
const LTC_FLUSH: u32 = 0x7_0010;
// Controller IDs 3 and 4 (GPC), 2 (XBAR), and 0 (SYS).
const FLL_BASES: [u32; 4] = [0x1e0200, 0x1e0600, 0x136400, 0x136e00];
const FLL_LOCK_ENABLED: u32 = gp107_clock_fll::FLL_LOCK_ENABLED;
const LIVE_ROLLBACK_RETRIES: u8 = 2;

const FLL_CONTROLLERS: [(u32, u8, u32); 8] = [
    (GPC2CLK, 3, 0x1e0200), (GPC2CLK, 4, 0x1e0600),
    (GPC2CLK, 5, 0x1e0a00), (GPC2CLK, 6, 0x1e0e00),
    (GPC2CLK, 7, 0x1e1200), (GPC2CLK, 8, 0x1e1600),
    (XBAR2CLK, 2, 0x136400), (SYS2CLK, 0, 0x136e00),
];
const PROM_BASE: u32 = 0x30_0000;
const PROM_BYTES: usize = 0x40000;

pub(super) struct ClockState {
    words: [u32; 18],
    gp102: bool,
}

/// Snapshot the voltage command and active clock controllers before loading the
/// optional firmware policy. Keep the raw requests for comparison even when a
/// controller has not been initialized by the PMU yet.
#[inline(never)]
pub(super) fn read_clock_state(guard: &mut LockedGpuRegisters, gp102: bool) -> Result<ClockState, NvStatus> {
    let read = |guard: &mut LockedGpuRegisters, register| {
        let value = guard.read(register).map_err(|_| IO_ERROR)?;
        if value == u32::MAX || value & 0xfff0_0000 == 0xbad0_0000 {
            return Err(IO_ERROR);
        }
        Ok(value)
    };
    let mut state = [0; 18];
    state[0] = read(guard, gp107_voltage::VID_PERIOD_REGISTER)?;
    state[1] = read(guard, gp107_voltage::VID_DUTY_REGISTER)?;
    for (pair, base) in state[2..].chunks_exact_mut(2).zip(FLL_BASES) {
        pair[0] = read(guard, base)? & FLL_LOCK_ENABLED;
        pair[1] = read(guard, base + 0x58)?;
    }
    if gp102 {
        for (pair, &(_, _, base)) in state[10..].chunks_exact_mut(2).zip(&FLL_CONTROLLERS[2..6]) {
            pair[0] = read(guard, base)? & FLL_LOCK_ENABLED;
            pair[1] = read(guard, base + 0x58)?;
        }
    }
    Ok(ClockState { words: state, gp102 })
}

#[inline(never)]
pub(super) fn verify_clock_state(
    guard: &mut LockedGpuRegisters,
    state: &ClockState,
) -> Result<(), NvStatus> {
    let observed = read_clock_state(guard, state.gp102)?;
    if !gp107_clock_fll::clock_state_matches(&state.words, &observed.words, state.gp102) {
        let pci = guard.pci_token();
        for index in 0..state.words.len() {
            if state.words[index] != observed.words[index] {
                unsafe {
                    nv_rs_bringup_note(pci, 0x4c47_01f4, index as u32);
                    nv_rs_bringup_note(pci, 0x4c47_01f5, state.words[index]);
                    nv_rs_bringup_note(pci, 0x4c47_01f6, observed.words[index]);
                }
            }
        }
        return Err(INVALID_STATE);
    }
    Ok(())
}

unsafe extern "C" {
    fn nv_rs_gp10x_mclk_p0_gen() -> u32;
    fn nv_rs_mclk_dmem_shim() -> bool;
    fn nv_rs_mclk_heap_node() -> bool;
    fn nv_rs_mclk_heap_seed() -> bool;
    fn nv_rs_mclk_heap_handle() -> u32;
    fn nv_rs_scan_element() -> u32;
    fn nv_rs_p40_plain_rpc() -> bool;
    fn nv_rs_p40_stock_plain() -> bool;
    fn nv_rs_mclk_release() -> bool;
    fn nv_rs_mclk_w112() -> bool;
    fn nv_rs_mclk_dance() -> bool;
    fn nv_rs_mclk_keep() -> bool;
    fn nv_rs_mclk_down() -> bool;
    fn nv_rs_mclk_down_clear();
    fn nv_rs_p40_surface_dump() -> bool;
    fn nv_rs_fan_dry_run_log(
        pci: *mut c_void, pci_id: u32, pwm_cfg0: u32, therm_ref: u32, class_id: u8,
        surface_offset: u32, data: *const u8, len: usize,
    );
    fn nv_rs_gp10x_thermal_trip_c() -> u32;
    fn nv_rs_gp10x_p40_static_sm_mhz() -> u32;
    fn nv_rs_gp10x_boost3_consume_inject_fault(expected: u32) -> bool;
    fn nv_rs_runtime_set_fast_tick(pci: *mut c_void, fast: bool);
    fn nv_rs_os_busy_us(microseconds: u32);
}

/// `(note, register)` pairs of the error-only MCLK restore fault snapshot.
/// W108e: protected-port heap-seed observations from bring-up (boundary, PORT_ERROR bits,
/// read-back). PmuIo instances are per-call, so the Receipt stores them here for the
/// submit-time notes (bring-up's own emission can fall before a window script's log save).
static HEAP_SEED_OBS: [core::sync::atomic::AtomicU32; 3] = [
    core::sync::atomic::AtomicU32::new(0),
    core::sync::atomic::AtomicU32::new(0),
    core::sync::atomic::AtomicU32::new(0),
];

static MCLK_RESTORE_FAULT_REGISTERS: [(u32, u32); 9] = [
    (0x4c47_01e1, 0x0040_0700),
    (0x4c47_01e2, 0x0040_0100),
    (0x4c47_01e3, 0x0040_0110),
    (0x4c47_01e4, 0x0000_2100),
    (0x4c47_01e5, 0x0000_259c),
    (0x4c47_01e6, 0x0010_0e60),
    (0x4c47_01e7, 0x0010_a100),
    (0x4c47_01e8, 0x0010_a04c),
    (0x4c47_01e9, 0x0010_a008),
];

const GATING_REGISTERS: [u32; 4] = [
    pmu_ls_start::GATING_FIRST[0].0,
    pmu_ls_start::GATING_FIRST[1].0,
    pmu_ls_start::GATING_FIRST[2].0,
    pmu_ls_start::GATING_SECOND.0,
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum StartError {
    Init(i32),
    Stop(i32),
}

pub(super) fn errno(status: NvStatus) -> i32 {
    match status {
        pmu_ls_start::TIMEOUT => -110,
        NvStatus::NOT_SUPPORTED => -95,
        NvStatus::INVALID_ARGUMENT => -22,
        NvStatus::INSUFFICIENT_RESOURCES => -12,
        _ => -5,
    }
}

fn prepare(
    aperture: &mut Aperture<'_>,
    framebuffer: Framebuffer,
    saved_gating: &mut [u32; GATING_REGISTERS.len()],
) -> Result<ImageBuffer, StartError> {
    if Framebuffer::place(framebuffer.instance, framebuffer.end) != Ok(framebuffer) {
        return Err(StartError::Init(-22));
    }

    let mut tables =
        ImageBuffer::allocate(gp107_pmu_init::INSTANCE_BYTES as usize).map_err(StartError::Init)?;
    instance_image(
        framebuffer.instance,
        framebuffer.surface,
        gp107_pmu_init::SURFACE_VA,
        gp107_pmu_init::SURFACE_BYTES as usize,
        0,
        tables.bytes_mut(),
    )
    .map_err(StartError::Init)?;
    // NVIDIA's _nv052304rm programs an inclusive 0x23ff_ffff limit on GP107
    // for the PMU instance. The shared image builder uses the GR VA limit.
    tables.bytes_mut()[0x208..0x210].copy_from_slice(&pmu_bar2::VA_LIMIT.to_le_bytes());

    // Remove any previous framebuffer contents, including the INIT slot, before
    // a Falcon can use this instance. The caller already saved these pages.
    for address in (framebuffer.instance..framebuffer.end).step_by(4) {
        aperture.write(address, 0).map_err(StartError::Init)?;
    }
    for (register, value) in GATING_REGISTERS.into_iter().zip(saved_gating) {
        *value = aperture.guard.read(register).map_err(StartError::Init)?;
    }
    Ok(tables)
}

fn inputs(framebuffer: Framebuffer) -> pmu_ls_start::Inputs {
    pmu_ls_start::Inputs {
        instance_address: framebuffer.instance,
        surface_address: framebuffer.surface,
        surface_bytes: gp107_pmu_init::SURFACE_BYTES,
        buffer: false,
        boot_vector: BOOT_VECTOR,
        os_version: OS_WORD,
        gpu_90c: false,
        gpu_916: false,
        gpu_6d59: false,
        argument_cb0: 0,
        // GP107's PMU+2f8 returns immediately and the GCX child with
        // GPU+998 clear has no access. The GV100 prefix reads scratch here.
        gcx: false,
        // NVIDIA's GP107 driver reapplies both PMU gating tables after the CPU start.
        lpwr_gating: true,
        second_surface: false,
        heap_seed: unsafe { nv_rs_mclk_heap_seed() },
    }
}

pub(super) fn read_vin_fuses(
    guard: &mut LockedGpuRegisters,
    gp102: bool,
) -> Result<gp107_clock_vin::Fuses, i32> {
    Ok(gp107_clock_vin::Fuses {
        // nvgpu@1ae0167 hw_fuse_gp106.h:139-258 (fuse_vin_cal_*_r).
        revision: guard.read(0x2164c)?,
        gpc0: guard.read(0x21650)?,
        gpc1: guard.read(0x21654)?,
        gpc2: if gp102 { guard.read(0x21658)? } else { 0 },
        gpc3: if gp102 { guard.read(0x2165c)? } else { 0 },
        gpc4: if gp102 { guard.read(0x21660)? } else { 0 },
        gpc5: if gp102 { guard.read(0x21664)? } else { 0 },
        shared: guard.read(0x21668)?,
        sram: guard.read(0x2166c)?,
    })
}

pub(super) struct BoardGroups {
    gp102: bool,
    voltage: ImageBuffer,
    clock: ClockBoard,
}

struct ClockBoard {
    groups: ImageBuffer,
    rom: ImageBuffer,
}

struct ClockTables<'a> {
    fll: &'a [u8],
    points: &'a [u8],
    rom: &'a [u8],
}

pub(super) struct RuntimeClock {
    storage: ImageBuffer,
}

struct RuntimeClockData {
    hardware: ClockHardware,
    boost: gp107_boost::State,
    owners: KernelVec<Option<BoostOwner>>,
}

struct BoostOwner {
    client: u32,
    handle: u32,
    state: gp107_boost::Owner,
}

struct ClockHardware {
    gp102: bool,
    fll: ImageBuffer,
    rom: Option<ImageBuffer>,
    vid: gp107_voltage::ThermalVid,
    baseline: OperatingPoint,
    /// Pre-runtime hardware state captured by `apply_runtime_clock` before the P0 dance/raise;
    /// final runtime stop restores FLL/VID to this so the baseline snapshot matches.
    initial: OperatingPoint,
    peak: OperatingPoint,
    current: OperatingPoint,
    highest_target: u32,
    voltage_changed: bool,
    clock_changed: bool,
    raised: bool,
    fll_restore_accepted: bool,
    voltage_restore_accepted: bool,
    rollback_retries: u8,
    packet: ImageBuffer,
    seq_buf: Option<ImageBuffer>,
    mclk_gen: u32,
    /// Set once the tick has recorded its first decision (4c4702cf), so silence stops being ambiguous.
    mclk_tick_noted: bool,
    /// Set once the optional read-only element scan has run (`scan_element`).
    scan_done: bool,
    mclk_init_done: bool,
    mclk_p0_active: bool,
    /// W145 keep-P0: the P40 dance reached P0 and returned without the hold/DOWN.
    p40_mclk_held: bool,
    /// W150: the opt-in Tesla P40 static boost operating point is raised (thermal trip at 83 C).
    p40_static_boost_active: bool,
    mclk_restore_failed: bool,
    mclk_active_subp0: u8,
    /// Set immediately before the first FBPA/FBIO/SEQ write of an MCLK operation.
    mclk_touched: bool,
    mclk_scope_checked: bool,
    mclk_supported: bool,
    /// The admitted board is a Tesla P40: replay its own captured programmes instead of the
    /// GTX 1080 Ti builders (JOURNAL W20b/W20c).
    mclk_p40: bool,
    thermal_guard: gp10x_mclk_p0::ThermalGuard,
    thermal_last_sample_ns: u64,
    boost_tick_last_ns: u64,
    boost3: Option<Boost3Box>,
    p40_power: Option<P40PowerBox>,
}

struct Boost3Box {
    storage: ImageBuffer,
}

impl Boost3Box {
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn new(
        cfg: gp10x_boost3::Boost3VbiosConfig,
        vrel_uv: u32,
        rated_point: OperatingPoint,
        ladder: ImageBuffer,
        vf_status: ImageBuffer,
        vfe_get_buf: ImageBuffer,
        pmgr_status: ImageBuffer,
        last_refresh_ns: u64,
        last_logged_khz: u32,
    ) -> Result<Self, NvStatus> {
        let storage = ImageBuffer::allocate(core::mem::size_of::<Boost3State>())
            .map_err(|_| NvStatus::INSUFFICIENT_RESOURCES)?;
        let ptr = storage.ptr.as_ptr().cast::<Boost3State>();
        unsafe {
            core::ptr::addr_of_mut!((*ptr).cfg).write(cfg);
            core::ptr::addr_of_mut!((*ptr).vrel_uv).write(vrel_uv);
            core::ptr::addr_of_mut!((*ptr).rated_point).write(rated_point);
            core::ptr::addr_of_mut!((*ptr).gov).write(gp10x_boost3::Boost3Governor::new());
            core::ptr::addr_of_mut!((*ptr).ladder).write(ladder);
            core::ptr::addr_of_mut!((*ptr).vf_status).write(vf_status);
            core::ptr::addr_of_mut!((*ptr).vfe_get_buf).write(vfe_get_buf);
            core::ptr::addr_of_mut!((*ptr).pmgr_status).write(pmgr_status);
            core::ptr::addr_of_mut!((*ptr).last_step_ns).write(0);
            core::ptr::addr_of_mut!((*ptr).last_refresh_ns).write(last_refresh_ns);
            core::ptr::addr_of_mut!((*ptr).last_logged_khz).write(last_logged_khz);
            core::ptr::addr_of_mut!((*ptr).fast_tick_on).write(false);
            core::ptr::addr_of_mut!((*ptr).faulted).write(false);
            core::ptr::addr_of_mut!((*ptr).inject_transition_56).write(false);
            core::ptr::addr_of_mut!((*ptr).consumed_inject_map_gen).write(None);
        }
        Ok(Self { storage })
    }
}

impl core::ops::Deref for Boost3Box {
    type Target = Boost3State;
    fn deref(&self) -> &Self::Target {
        unsafe { &*self.storage.ptr.as_ptr().cast::<Boost3State>() }
    }
}

impl core::ops::DerefMut for Boost3Box {
    fn deref_mut(&mut self) -> &mut Self::Target {
        unsafe { &mut *self.storage.ptr.as_ptr().cast::<Boost3State>() }
    }
}

impl Drop for Boost3Box {
    fn drop(&mut self) {
        unsafe {
            core::ptr::drop_in_place(self.storage.ptr.as_ptr().cast::<Boost3State>());
        }
    }
}

struct P40PowerBox {
    storage: ImageBuffer,
}

impl P40PowerBox {
    fn new(cfg: gp10x_boost3::P40PowerConfig) -> Result<Self, NvStatus> {
        let storage = ImageBuffer::allocate(core::mem::size_of::<P40PowerState>())
            .map_err(|_| NvStatus::INSUFFICIENT_RESOURCES)?;
        let ptr = storage.ptr.as_ptr().cast::<P40PowerState>();
        unsafe {
            core::ptr::addr_of_mut!((*ptr).cfg).write(cfg);
            core::ptr::addr_of_mut!((*ptr).phase).write(0);
            core::ptr::addr_of_mut!((*ptr).last_poll_ns).write(0);
        }
        Ok(Self { storage })
    }
}

impl core::ops::Deref for P40PowerBox {
    type Target = P40PowerState;
    fn deref(&self) -> &Self::Target {
        unsafe { &*self.storage.ptr.as_ptr().cast::<P40PowerState>() }
    }
}

impl core::ops::DerefMut for P40PowerBox {
    fn deref_mut(&mut self) -> &mut Self::Target {
        unsafe { &mut *self.storage.ptr.as_ptr().cast::<P40PowerState>() }
    }
}

impl Drop for P40PowerBox {
    fn drop(&mut self) {
        unsafe { core::ptr::drop_in_place(self.storage.ptr.as_ptr().cast::<P40PowerState>()); }
    }
}

struct P40PowerState {
    cfg: gp10x_boost3::P40PowerConfig,
    phase: u8, // 0 = waiting for P0, 1 = ready, 2 = failed/disabled
    last_poll_ns: u64,
}

struct Boost3State {
    cfg: gp10x_boost3::Boost3VbiosConfig,
    vrel_uv: u32,
    rated_point: OperatingPoint,
    gov: gp10x_boost3::Boost3Governor,
    ladder: ImageBuffer,
    vf_status: ImageBuffer,
    vfe_get_buf: ImageBuffer,
    pmgr_status: ImageBuffer,
    last_step_ns: u64,
    last_refresh_ns: u64,
    last_logged_khz: u32,
    fast_tick_on: bool,
    faulted: bool,
    inject_transition_56: bool,
    consumed_inject_map_gen: Option<u32>,
}

impl Boost3State {
    fn ladder(&self) -> &gp10x_boost3::Boost3Ladder {
        unsafe { &*self.ladder.ptr.as_ptr().cast::<gp10x_boost3::Boost3Ladder>() }
    }
}

struct ClockGroup {
    class: u8,
    offset: u32,
    bytes: usize,
    scratch: usize,
}

const CLOCK_GROUPS: [ClockGroup; 6] = [
    ClockGroup {
        class: 1,
        offset: 0x079d30,
        bytes: gp107_clock_domains::GROUP_BYTES,
        scratch: 0x190,
    },
    ClockGroup {
        class: 2,
        offset: 0x07f3f0,
        bytes: gp107_clock_programs::GROUP_BYTES,
        scratch: 0xb0,
    },
    ClockGroup {
        class: 3,
        offset: 0x079500,
        bytes: gp107_clock_vin::GROUP_BYTES,
        scratch: 0x40,
    },
    ClockGroup {
        class: 4,
        offset: 0x07ebc0,
        bytes: gp107_clock_fll::GROUP_BYTES,
        scratch: 0x40,
    },
    ClockGroup {
        class: 5,
        offset: 0x08a370,
        bytes: gp107_clock_points::GROUP_BYTES,
        scratch: 0x110,
    },
    ClockGroup {
        class: 6,
        offset: 0x07cfa0,
        bytes: gp107_clock_control::GROUP_BYTES,
        scratch: 0xe0,
    },
];

const VFE_GROUPS: [ClockGroup; 2] = [
    ClockGroup {
        class: 0x19,
        offset: 0x1a23b0,
        bytes: gp107_clock_vfe::VARIABLE_GROUP_BYTES,
        scratch: 0x1e0,
    },
    ClockGroup {
        class: 0x1a,
        offset: 0x15a2a0,
        bytes: gp107_clock_vfe::EQUATION_GROUP_BYTES,
        scratch: 0x110,
    },
];

const THERMAL_GROUPS: [ClockGroup; 2] = [
    ClockGroup {
        class: 0x22,
        offset: 0x03c4b0,
        bytes: gp107_clock_thermal::DEVICE_GROUP_BYTES,
        scratch: 0x20,
    },
    ClockGroup {
        class: 0x23,
        offset: 0x0394b0,
        bytes: gp107_clock_thermal::CHANNEL_GROUP_BYTES,
        scratch: 0x30,
    },
];

impl BoardGroups {
    fn from_image(image: ImageBuffer, fuses: &gp107_clock_vin::Fuses, gp102: bool, boost3_delta_khz: i32) -> Result<Self, i32> {
        let mut voltage = ImageBuffer::allocate(gp107_voltage::GROUP_BYTES)?;
        gp107_voltage::serialize_groups(image.bytes(), voltage.bytes_mut()).map_err(errno)?;
        let clock = ClockBoard { groups: Self::make_clock_groups(image.bytes(), fuses, boost3_delta_khz)?, rom: image };
        Ok(Self { voltage, clock, gp102 })
    }

    pub(super) fn is_gp102(&self) -> bool { self.gp102 }

    /// Read the board's own legacy image from ACPI before locking its BAR.
    #[inline(never)]
    pub(super) unsafe fn from_acpi(
        pci: *mut c_void,
        fuses: &gp107_clock_vin::Fuses,
        gp102: bool,
    ) -> Result<Self, i32> {
        unsafe {
            let mut header = ImageBuffer::allocate(PAGE as usize)?;
            Self::read_rom(pci, 0, header.bytes_mut())?;
            let header = header.bytes();
            if header[..2] != [0x55, 0xaa] {
                return Err(-22);
            }
            let offset = usize::from(u16::from_le_bytes([header[0x18], header[0x19]]));
            let pcir = header.get(offset..offset + 0x18).ok_or(-22)?;
            // The board data and measured clock path are for Quadro P2000 Mobile.
            if pcir[..6] != *b"PCIR\xde\x10" || (!gp102 && pcir[6..8] != [0xba, 0x1c]) || pcir[0x14] != 0 {
                return Err(-95);
            }
            let size = usize::from(u16::from_le_bytes([pcir[0x10], pcir[0x11]])) * 512;
            if !(PAGE as usize..=nv_rs_core::gpu::rom_acpi::CAPACITY).contains(&size) {
                return Err(-22);
            }
            let mut image = ImageBuffer::allocate(size)?;
            for (index, page) in image.bytes_mut().chunks_mut(PAGE as usize).enumerate() {
                Self::read_rom(pci, index as u32 * PAGE as u32, page)?;
            }
            let mut voltage = ImageBuffer::allocate(gp107_voltage::GROUP_BYTES)?;
            gp107_voltage::serialize_groups(image.bytes(), voltage.bytes_mut()).map_err(errno)?;
            let clock = ClockBoard {
                groups: Self::make_clock_groups(image.bytes(), fuses, 0)?,
                rom: image,
            };
            Ok(Self { voltage, clock, gp102 })
        }
    }

    /// Read the board VBIOS from BAR0 PROM (0x300000..0x340000) and assemble its
    /// runtime image (skipping UEFI 0x03) when ACPI `_ROM` is unavailable.
    #[inline(never)]
    pub(super) fn from_prom(
        guard: &mut LockedGpuRegisters, fuses: &gp107_clock_vin::Fuses,
    ) -> Result<Self, i32> {
        let mut raw = ImageBuffer::allocate(PROM_BYTES)?;
        for (index, chunk) in raw.bytes_mut().chunks_exact_mut(4).enumerate() {
            let word = guard.read(PROM_BASE + (index as u32) * 4)?;
            for (dst, src) in chunk.iter_mut().zip(word.to_le_bytes()) {
                *dst = core::hint::black_box(src);
            }
        }
        let mut assembled = ImageBuffer::allocate(PROM_BYTES)?;
        let len = gp107_voltage::assemble_prom_image(raw.bytes(), assembled.bytes_mut())
            .map_err(errno)?;
        drop(raw);
        let mut image = ImageBuffer::allocate(len)?;
        for (dst, &src) in image.bytes_mut().iter_mut().zip(&assembled.bytes()[..len]) {
            *dst = core::hint::black_box(src);
        }
        drop(assembled);
        let boost3_delta_khz = if gp10x_boost3::Boost3Mode::from_param(
            crate::adapter_start::effective_gp10x_boost3(guard.pci_token()),
        ) == gp10x_boost3::Boost3Mode::Enable
        {
            let boot0 = guard.read(0x0000_0000)?;
            let pci_id = guard.read(gp10x_mclk_p0::PCI_CONFIG_MIRROR)?;
            gp10x_boost3::Boost3VbiosConfig::from_rom(image.bytes(), boot0, pci_id)
                .map_or(0, |cfg| cfg.factory_delta_khz)
        } else {
            0
        };
        Self::from_image(image, fuses, true, boost3_delta_khz)
    }

    #[inline(never)]
    fn make_clock_groups(
        rom: &[u8], fuses: &gp107_clock_vin::Fuses, boost3_delta_khz: i32,
    ) -> Result<ImageBuffer, i32> {
        let domains = gp107_clock_domains::ClockDomains::from_rom(rom).map_err(errno)?;
        let programs = gp107_clock_programs::ClockPrograms::from_rom(rom).map_err(errno)?;
        let vfe_bytes = VFE_GROUPS.iter().map(|group| group.bytes).sum();
        let thermal_bytes = THERMAL_GROUPS.iter().map(|group| group.bytes).sum();
        let clock_bytes: usize = CLOCK_GROUPS.iter().map(|group| group.bytes).sum();
        let mut groups = ImageBuffer::allocate(vfe_bytes + thermal_bytes + clock_bytes)?;
        let (vfe, rest) = groups.bytes_mut().split_at_mut(vfe_bytes);
        let (thermal, mut rest) = rest.split_at_mut(thermal_bytes);
        Self::make_vfe_groups(rom, &programs, vfe)?;
        Self::make_thermal_groups(rom, thermal)?;
        for group in &CLOCK_GROUPS {
            let (payload, tail) = rest.split_at_mut(group.bytes);
            rest = tail;
            match group.class {
                1 => domains.serialize_group_with_gpc_delta(payload, boost3_delta_khz),
                2 => programs.serialize_group(&domains, gp107_clock_fll::LUT_POINTS, payload),
                3 => gp107_clock_vin::serialize_group(rom, fuses, payload),
                4 => gp107_clock_fll::serialize_group(rom, &domains, payload),
                5 => gp107_clock_points::serialize_group(&programs, &domains, payload),
                6 => gp107_clock_control::serialize_group(rom, &domains, payload),
                _ => Err(INVALID_STATE),
            }
            .map_err(errno)?;
        }
        Ok(groups)
    }

    #[inline(never)]
    fn make_vfe_groups(
        rom: &[u8],
        programs: &gp107_clock_programs::ClockPrograms<'_>,
        groups: &mut [u8],
    ) -> Result<(), i32> {
        let vfe = gp107_clock_vfe::ClockVfe::from_rom(rom).map_err(errno)?;
        programs.validate_vfe(&vfe).map_err(errno)?;
        let (variables, equations) = groups.split_at_mut(gp107_clock_vfe::VARIABLE_GROUP_BYTES);
        vfe.serialize_variables(variables).map_err(errno)?;
        vfe.serialize_equations(equations).map_err(errno)
    }

    #[inline(never)]
    fn make_thermal_groups(rom: &[u8], groups: &mut [u8]) -> Result<(), i32> {
        let thermal = gp107_clock_thermal::ClockThermal::from_rom(rom).map_err(errno)?;
        let (devices, channels) = groups.split_at_mut(gp107_clock_thermal::DEVICE_GROUP_BYTES);
        thermal.serialize_devices(devices).map_err(errno)?;
        thermal.serialize_channels(channels).map_err(errno)
    }

    unsafe fn read_rom(pci: *mut c_void, offset: u32, bytes: &mut [u8]) -> Result<(), i32> {
        unsafe {
            unsafe extern "C" {
                fn nv_rs_rom_acpi_read(
                    pci: *mut c_void,
                    offset: u32,
                    bytes: u32,
                    destination: *mut c_void,
                    status: *mut u32,
                ) -> i32;
            }
            let mut result = IO_ERROR.0;
            let error = nv_rs_rom_acpi_read(
                pci,
                offset,
                bytes.len() as u32,
                bytes.as_mut_ptr().cast(),
                &mut result,
            );
            if error != 0 {
                return Err(error);
            }
            if result == NvStatus::OK.0 {
                Ok(())
            } else {
                Err(errno(NvStatus(result)))
            }
        }
    }

    #[inline(never)]
    fn try_load_fan(
        io: &mut PmuIo<'_, '_>, transport: &mut pmu_fbq::Transport, rom: &[u8], dry_run: bool,
    ) -> Result<bool, NvStatus> {
        let pci_id = io.register(gp10x_mclk_p0::PCI_CONFIG_MIRROR)?;
        let pwm_cfg0 = io.register(gp10x_fan::PWM_CONFIG_REG)?;
        let therm_ref = io.register(gp10x_fan::THERM_REF_REG)?;
        let tables = match gp10x_fan::FanTables::from_rom(rom, pci_id, pwm_cfg0, therm_ref) {
            Ok(tables) => tables,
            Err(reason) => {
                io.note(0x4c47_0220, reason as u32);
                return Ok(false);
            }
        };
        let mut cooler = ImageBuffer::allocate(gp10x_fan::COOLER_GROUP_BYTES)
            .map_err(|_| NvStatus::INSUFFICIENT_RESOURCES)?;
        let mut policy = ImageBuffer::allocate(gp10x_fan::POLICY_GROUP_BYTES)
            .map_err(|_| NvStatus::INSUFFICIENT_RESOURCES)?;
        tables.serialize_cooler(cooler.bytes_mut())?;
        tables.serialize_policy(policy.bytes_mut())?;

        if dry_run {
            io.log_fan_dry_run(
                pci_id,
                pwm_cfg0,
                therm_ref,
                gp10x_fan::CLASS_COOLER,
                gp10x_fan::COOLER_SURFACE_OFFSET,
                cooler.bytes(),
            );
            io.log_fan_dry_run(
                pci_id,
                pwm_cfg0,
                therm_ref,
                gp10x_fan::CLASS_POLICY,
                gp10x_fan::POLICY_SURFACE_OFFSET,
                policy.bytes(),
            );
            return Ok(false);
        }

        if let Err(status) = Self::upload_group(
            io,
            transport,
            gp10x_fan::UNIT_FAN,
            gp10x_fan::CLASS_COOLER,
            gp10x_fan::COOLER_SURFACE_OFFSET,
            gp10x_fan::COOLER_SCRATCH_BYTES,
            cooler.bytes(),
            0x4c47_0221,
        ) {
            return if transport.has_failed() { Err(status) } else { Ok(false) };
        }
        if let Err(status) = Self::upload_group(
            io,
            transport,
            gp10x_fan::UNIT_FAN,
            gp10x_fan::CLASS_POLICY,
            gp10x_fan::POLICY_SURFACE_OFFSET,
            gp10x_fan::POLICY_SCRATCH_BYTES,
            policy.bytes(),
            0x4c47_0222,
        ) {
            return if transport.has_failed() { Err(status) } else { Ok(false) };
        }
        let mut load_rpc = gp10x_fan::build_load_rpc(true);
        let status = transport.execute_on(io, pmu_fbq::Queue::Low, &mut load_rpc)?;
        io.note(0x4c47_0223, status.0);
        if status == NvStatus::OK {
            Ok(true)
        } else if transport.has_failed() {
            Err(status)
        } else {
            Ok(false)
        }
    }

    fn unload_fan(
        io: &mut PmuIo<'_, '_>, transport: &mut pmu_fbq::Transport,
    ) -> Result<(), NvStatus> {
        let mut unload_rpc = gp10x_fan::build_load_rpc(false);
        let status = transport.execute_on(io, pmu_fbq::Queue::Low, &mut unload_rpc)?;
        io.note(0x4c47_0224, status.0);
        if status == NvStatus::OK { Ok(()) } else { Err(status) }
    }

    fn note_fan_pwm(io: &mut PmuIo<'_, '_>, note_div: u32, note_duty: u32) {
        if let Ok(div) = io.register(gp10x_fan::PWM_CONFIG_REG) {
            io.note(note_div, div);
        }
        if let Ok(duty) = io.register(0x10_eb14) {
            io.note(note_duty, duty);
        }
    }

    #[inline(never)]
    fn load_tables(
        &self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        fan_loaded: &mut bool,
    ) -> Result<ClockTables<'_>, NvStatus> {
        let clock = &self.clock;
        let mut rest = clock.groups.bytes();
        for (index, group) in VFE_GROUPS.iter().enumerate() {
            let (payload, tail) = rest.split_at(group.bytes);
            rest = tail;
            Self::upload_group(
                io,
                transport,
                0x13,
                group.class,
                group.offset,
                group.scratch,
                payload,
                0x4c47_0197 + index as u32,
            )?;
        }
        self.load_voltage(io, transport)?;
        for (index, group) in THERMAL_GROUPS.iter().enumerate() {
            let (payload, tail) = rest.split_at(group.bytes);
            rest = tail;
            Self::upload_group(
                io,
                transport,
                0x14,
                group.class,
                group.offset,
                group.scratch,
                payload,
                0x4c47_019f + index as u32,
            )?;
        }
        let pci = io.aperture.guard.pci_token();
        let fan_mode = if self.gp102 {
            gp10x_fan::FanPmuMode::from_param(crate::adapter_start::effective_gp10x_fan_pmu(pci))
        } else {
            gp10x_fan::FanPmuMode::Off
        };
        if fan_mode != gp10x_fan::FanPmuMode::Off {
            *fan_loaded = Self::try_load_fan(
                io,
                transport,
                clock.rom.bytes(),
                fan_mode == gp10x_fan::FanPmuMode::DryRun,
            )?;
        }
        let mut fll = None;
        let mut vf_points = None;
        for group in &CLOCK_GROUPS {
            let (payload, tail) = rest.split_at(group.bytes);
            rest = tail;
            Self::upload_group(
                io,
                transport,
                0x0d,
                group.class,
                group.offset,
                group.scratch,
                payload,
                0x4c47_0190 + u32::from(group.class),
            )?;
            if group.class == 5 {
                Self::load_vin(io, transport)?;
                if self.gp102
                    && gp10x_boost3::Boost3Mode::from_param(
                        crate::adapter_start::effective_gp10x_boost3(pci),
                    ) == gp10x_boost3::Boost3Mode::Enable
                {
                    let boot0 = io.register(0x0000_0000)?;
                    let pci_id = io.register(gp10x_mclk_p0::PCI_CONFIG_MIRROR)?;
                    if gp10x_boost3::gp102_boost3_in_scope(boot0, pci_id) {
                        Self::load_fll(io, transport)?;
                    }
                }
            }
            match group.class {
                4 => fll = Some(payload),
                5 => vf_points = Some(payload),
                _ => {}
            }
        }
        Ok(ClockTables {
            fll: fll.ok_or(INVALID_STATE)?,
            points: vf_points.ok_or(INVALID_STATE)?,
            rom: clock.rom.bytes(),
        })
    }

    #[inline(never)]
    fn note_operating_point(
        io: &mut PmuIo<'_, '_>,
        rom: &[u8],
        fll: &[u8],
        status: &[u8],
    ) -> Result<OperatingPoint, NvStatus> {
        let pci_id = io.register(gp10x_mclk_p0::PCI_CONFIG_MIRROR)?;
        let p40_static_sm_mhz = unsafe { nv_rs_gp10x_p40_static_sm_mhz() };
        if pci_id == gp10x_mclk_p0::PCI_ID_TESLA_P40 && p40_static_sm_mhz != 0 {
            io.note(0x4c47_01c8, p40_static_sm_mhz);
        }
        let anchor = gp107_clock_transition::boost_anchor_for_board(pci_id, p40_static_sm_mhz);
        io.note(0x4c47_01bf, u32::from(anchor as u8));
        let selected = if pci_id == gp10x_mclk_p0::PCI_ID_TESLA_P40
            && p40_static_sm_mhz == gp107_clock_transition::P40_STATIC_SM_MHZ
        {
            gp107_clock_transition::boost_operating_point_p40_static_diag(rom, fll, status)
        } else {
            gp107_clock_transition::boost_operating_point_diag(rom, fll, status, anchor)
        };
        let point = match selected {
            Ok(point) => point,
            Err((error, stage)) => {
                io.note(0x4c47_01f7, error.0 | (u32::from(stage) << 16));
                match gp107_clock_pstate::ClockPstates::from_rom(rom) {
                    Ok(pstates) => {
                        let base = pstates
                            .boost_clock(0)
                            .map_or(0, |b| u32::from(b.frequency_mhz));
                        let turbo = pstates
                            .turbo_boost_clock(0)
                            .map_or(0, |b| u32::from(b.frequency_mhz));
                        io.note(0x4c47_01f8, base | (turbo << 16));
                    }
                    Err(parse) => io.note(0x4c47_01f8, 0x8000_0000 | parse.0),
                }
                let count = status
                    .get(4..6)
                    .map_or(0, |b| u16::from_le_bytes([b[0], b[1]]));
                let mut valid = 0u32;
                let mut max_mhz = 0u32;
                let mut min_mhz = 0xffffu32;
                for index in 0..usize::from(count) {
                    if let Ok(point) = gp107_clock_points::evaluated_point(status, index) {
                        valid += 1;
                        let mhz = u32::from(point.frequency_mhz);
                        io.note(0x4c47_01fc, (index as u32) | (mhz << 16));
                        io.note(0x4c47_01fd, point.voltage_uv);
                        max_mhz = max_mhz.max(mhz);
                        min_mhz = min_mhz.min(mhz);
                    }
                }
                io.note(0x4c47_01f9, valid);
                io.note(0x4c47_01fa, max_mhz);
                io.note(0x4c47_01fb, min_mhz.min(0xffff));
                return Err(error);
            }
        };
        io.note(0x4c47_01a1, point.clocks.gpc_khz);
        io.note(0x4c47_01a2, point.clocks.xbar_khz);
        io.note(0x4c47_01a3, point.clocks.sys_khz);
        io.note(0x4c47_01a4, point.rail.target_uv);
        io.note(0x4c47_01a5, point.rail.minimum_uv);
        if pci_id == gp10x_mclk_p0::PCI_ID_TESLA_P40
            && p40_static_sm_mhz != 0
            && (p40_static_sm_mhz != gp107_clock_transition::P40_STATIC_SM_MHZ
                || point.clocks.gpc_khz > gp107_clock_transition::P40_MAX_GPC2_KHZ
                || point.rail.target_uv > gp107_clock_transition::P40_STATIC_MAX_UV)
        {
            io.note(0x4c47_01c9, point.clocks.gpc_khz);
            return Err(NvStatus::NOT_SUPPORTED);
        }
        Ok(point)
    }

    fn load_vin(
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
    ) -> Result<(), NvStatus> {
        // GP107's observed CLK_LOAD subtype 2 turns on its VIN devices
        // before PERF starts evaluating the voltage-frequency curve.
        let mut request = [0u8; 0x20];
        request[1] = 0x0d;
        request[2] = 0x0a;
        request[0x10] = 2;
        request[0x14] = 0x18;
        let status = transport.execute(io, &mut request)?;
        io.note(0x4c47_01a9, status.0);
        if status == NvStatus::OK {
            Ok(())
        } else {
            Err(status)
        }
    }

    fn set_fll_requests(io: &mut PmuIo<'_, '_>, transport: &mut pmu_fbq::Transport, fll: &[u8], point: OperatingPoint, ascending: bool, packet: &mut [u8; gp107_clock_transition::REQUEST_BYTES]) -> Result<(), NvStatus> {
        if let Err(status) = Self::request_fll(io, transport, point, ascending, packet) {
            io.note(0x4c47_026c, (1u32 << 24) | (u32::from(packet[5]) << 16) | (status.0 & 0xffff));
            return Err(status);
        }
        Self::verify_fll(io, fll, point.clocks, true)
    }

    fn load_fll(
        io: &mut PmuIo<'_, '_>, transport: &mut pmu_fbq::Transport,
    ) -> Result<(), NvStatus> {
        // Stock GP102 CLK_LOAD subtype 4 loads FLL LUTs right after VIN load (mmiotrace L800878).
        let mut request = gp10x_boost3::build_clk_load_fll_rpc();
        let status = transport.execute(io, &mut request)?;
        io.note(0x4c47_0266, status.0);
        if status == NvStatus::OK { Ok(()) } else { Err(status) }
    }

    #[inline(never)]
    fn request_fll(
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        point: OperatingPoint,
        ascending: bool,
        packet: &mut [u8; gp107_clock_transition::REQUEST_BYTES],
    ) -> Result<(), NvStatus> {
        point
            .clocks
            .clock_request(point.rail, ascending, packet)
            .inspect_err(|status| io.note(0x4c47_01c6, status.0))?;
        let status = transport
            .execute(io, packet)
            .inspect_err(|status| io.note(0x4c47_01b8, status.0))?;
        if !ascending && status != NvStatus::OK {
            io.note(0x4c47_01c7, status.0);
        }
        if status == NvStatus::OK {
            Ok(())
        } else {
            Err(status)
        }
    }

    #[inline(never)]
    fn verify_fll(io: &mut PmuIo<'_, '_>, fll: &[u8], expected: FllClocks, gp102: bool) -> Result<(), NvStatus> {
        let start = io.clock.monotonic_ns();
        loop {
            let observed = Self::read_fll_requests(io, fll, gp102);
            if observed == Ok(expected) {
                return Ok(());
            }
            if io.clock.monotonic_ns().wrapping_sub(start) >= DEADLINE_NS {
                if gp102 { io.note(0x4c47_026c, (4u32 << 24) | (pmu_ls_start::TIMEOUT.0 & 0xffff)); }
                return match observed {
                    Ok(clocks) => {
                        io.note(0x4c47_01c0, expected.gpc_khz);
                        io.note(0x4c47_01c1, clocks.gpc_khz);
                        io.note(0x4c47_01c2, expected.xbar_khz);
                        io.note(0x4c47_01c3, clocks.xbar_khz);
                        io.note(0x4c47_01c4, expected.sys_khz);
                        io.note(0x4c47_01c5, clocks.sys_khz);
                        Err(pmu_ls_start::TIMEOUT)
                    }
                    Err(status) => Err(status),
                };
            }
            unsafe { nv_rs_os_schedule_tick() };
        }
    }

    #[inline(never)]
    fn read_fll_requests(io: &mut PmuIo<'_, '_>, fll: &[u8], gp102: bool) -> Result<FllClocks, NvStatus> {
        let read_with_scale = |io: &mut PmuIo<'_, '_>, scale: gp107_clock_fll::FllScale, base| {
            let control = super::read_pri_status(io.aperture.guard, base).map_err(|_| IO_ERROR)?;
            let request = super::read_pri_status(io.aperture.guard, base + 0x58).map_err(|_| IO_ERROR)?;
            let coefficient = ((request >> 4) & 0x1ff) as u16;
            let required = if gp102 { 1 } else { FLL_LOCK_ENABLED };
            if control & required != required || coefficient == 0 || !matches!((request >> 2) & 3, 1 | 3) {
                return Err(INVALID_STATE);
            }
            scale.coefficient_mhz(coefficient).checked_mul(1000).ok_or(INVALID_STATE)
        };
        let mut gpc_khz = None;
        for &(domain, id, base) in &FLL_CONTROLLERS[..6] {
            if !gp102 && id > 4 { continue; }
            let scale = gp107_clock_fll::frequency_scale(fll, domain, Some(id))?;
            let khz = read_with_scale(io, scale, base)?;
            if gpc_khz.is_some_and(|prev| prev != khz) {
                return Err(INVALID_STATE);
            }
            gpc_khz = Some(khz);
        }
        let gpc_khz = gpc_khz.ok_or(INVALID_STATE)?;
        let xbar_scale = gp107_clock_fll::frequency_scale(fll, XBAR2CLK, Some(2))?;
        let xbar_khz = read_with_scale(io, xbar_scale, FLL_CONTROLLERS[6].2)?;
        let sys_scale = gp107_clock_fll::frequency_scale(fll, SYS2CLK, Some(0))?;
        Ok(FllClocks {
            gpc_khz,
            xbar_khz,
            sys_khz: read_with_scale(io, sys_scale, FLL_CONTROLLERS[7].2)?,
        })
    }

    #[inline(never)]
    fn set_verified_voltage(
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        vid: &gp107_voltage::ThermalVid,
        rail: LogicRail,
        packet: &mut [u8; gp107_clock_transition::REQUEST_BYTES],
        gp102: bool,
    ) -> Result<u32, NvStatus> {
        let duty = vid.expected_duty(rail.target_uv)?;
        Self::set_logic_voltage(io, transport, rail, packet, gp102)?;
        Self::verify_voltage(io, transport, vid, duty, rail.target_uv)?;
        Ok(duty)
    }

    #[inline(never)]
    fn verify_voltage(
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        vid: &gp107_voltage::ThermalVid,
        duty: u32,
        target_uv: u32,
    ) -> Result<(), NvStatus> {
        Self::wait_for_vid(io, vid, duty, target_uv)?;
        if Self::read_logic_voltage(io, transport)? != target_uv {
            return Err(INVALID_STATE);
        }
        Ok(())
    }

    #[inline(never)]
    fn set_logic_voltage(
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        rail: LogicRail,
        packet: &mut [u8; gp107_clock_transition::REQUEST_BYTES],
        gp102: bool,
    ) -> Result<(), NvStatus> {
        for (step, action) in [(2u32, VoltageAction::Validate), (3u32, VoltageAction::Set)] {
            rail.voltage_request(action, packet)?;
            let status = transport
                .execute(io, packet)
                .inspect_err(|status| io.note(0x4c47_01ca, status.0))?;
            if status != NvStatus::OK {
                if gp102 { io.note(
                    0x4c47_026c,
                    (step << 24) | (u32::from(packet[5]) << 16) | (status.0 & 0xffff),
                ); }
                return Err(status);
            }
        }
        Ok(())
    }

    fn read_logic_voltage(
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
    ) -> Result<u32, NvStatus> {
        let mut request = pmu_volt::build_volt_rail_get_voltage_rpc(0);
        let status = transport
            .execute(io, &mut request)
            .inspect_err(|status| io.note(0x4c47_01cb, status.0))?;
        if status != NvStatus::OK {
            return Err(status);
        }
        Ok(pmu_volt::parse_volt_rail_get_voltage_reply(&request))
    }

    fn read_vid(
        io: &mut PmuIo<'_, '_>,
        vid: &gp107_voltage::ThermalVid,
    ) -> Result<(u32, u32), NvStatus> {
        let period = io.register(gp107_voltage::VID_PERIOD_REGISTER)?;
        let duty = io.register(gp107_voltage::VID_DUTY_REGISTER)?;
        vid.readback(period, duty)
    }

    fn wait_for_vid(
        io: &mut PmuIo<'_, '_>,
        vid: &gp107_voltage::ThermalVid,
        duty: u32,
        uv: u32,
    ) -> Result<(), NvStatus> {
        let start = io.clock.monotonic_ns();
        loop {
            if Self::read_vid(io, vid) == Ok((duty, uv)) {
                return Ok(());
            }
            if io.clock.monotonic_ns().wrapping_sub(start) >= DEADLINE_NS {
                return Err(pmu_ls_start::TIMEOUT);
            }
            unsafe { nv_rs_os_schedule_tick() };
        }
    }

    fn set_vfe_active(
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        enabled: bool,
    ) -> Result<(), NvStatus> {
        // _nv050799rm uses the legacy PERF VFE load RPC. The Falcon runs
        // 0x26e39 synchronously on enable to refresh the initial VF curve.
        let mut request = [0u8; 0x14];
        request[1] = 0x13;
        request[2] = 2;
        request[0x10] = u8::from(enabled);
        let result = transport.execute(io, &mut request);
        let observed = match result {
            Ok(status) | Err(status) => status,
        };
        io.note(if enabled { 0x4c47_0199 } else { 0x4c47_019c }, observed.0);
        let status = result?;
        if status == NvStatus::OK {
            Ok(())
        } else {
            Err(status)
        }
    }

    #[inline(never)]
    fn read_clock_curve(
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        surface: &mut [u8],
    ) -> Result<(), NvStatus> {
        Self::read_clock_curve_ex(io, transport, surface, true)
    }

    fn read_clock_curve_ex(
        io: &mut PmuIo<'_, '_>, transport: &mut pmu_fbq::Transport, surface: &mut [u8],
        verbose: bool,
    ) -> Result<(), NvStatus> {
        use pmu_fbq::{Io, Queue};
        const OFFSET: u32 = 0x0b8c50;
        let count = u16::from_le_bytes([surface[4], surface[5]]);
        if count == 0 {
            return Err(INVALID_STATE);
        }
        io.surface_write(OFFSET, surface)?;
        // _nv012207rm selects copy-out for the separate class 05 status
        // surface. The request header carries the SET group's object mask.
        let mut request = pmu_volt::build_volt_boardobjgrp_set_rpc(5);
        request[1] = 0x0d;
        request[0x11] = 1;
        let status = transport.execute_with_scratch(io, Queue::Low, &mut request, 0x110)?;
        if verbose || status != NvStatus::OK {
            io.note(0x4c47_019a, status.0);
        }
        if status != NvStatus::OK {
            return Err(status);
        }
        io.surface_read(OFFSET, surface)?;
        for index in 0..usize::from(count) {
            gp107_clock_points::evaluated_point(surface, index)?;
        }
        if verbose {
            io.note(0x4c47_019b, u32::from(count));
            let first = gp107_clock_points::evaluated_point(surface, 0)?;
            io.note(0x4c47_019d, u32::from(first.frequency_mhz));
            io.note(0x4c47_019e, first.voltage_uv);
        }
        Ok(())
    }

    #[inline(never)]
    fn upload_group(
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        unit: u8,
        class: u8,
        offset: u32,
        scratch: usize,
        group: &[u8],
        note: u32,
    ) -> Result<(), NvStatus> {
        use pmu_fbq::{Io, Queue};
        io.surface_write(offset, group)?;
        // All Pascal board-object units use the _nv012207rm envelope.
        let mut request = pmu_volt::build_volt_boardobjgrp_set_rpc(class);
        request[1] = unit;
        let status = transport.execute_with_scratch(io, Queue::Low, &mut request, scratch)?;
        io.note(note, status.0);
        if status == NvStatus::OK {
            Ok(())
        } else {
            Err(status)
        }
    }

    #[inline(never)]
    fn load_voltage(
        &self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
    ) -> Result<(), NvStatus> {
        let mut bytes = self.voltage.bytes();
        // GP107's _nv060941rm, _nv060968rm and _nv060945rm submit these
        // three group commands and their scratch sizes before VOLT_LOAD.
        for (index, (class, offset, size, scratch)) in [
            (0x13, 0x1e4b50, gp107_voltage::DEVICE_GROUP_BYTES, 0x40),
            (0x12, 0x1e5770, gp107_voltage::RAIL_GROUP_BYTES, 0x50),
            (0x14, 0x1e5360, gp107_voltage::POLICY_GROUP_BYTES, 0x20),
        ]
        .into_iter()
        .enumerate()
        {
            let (group, rest) = bytes.split_at(size);
            bytes = rest;
            Self::upload_group(
                io,
                transport,
                0x0e,
                class,
                offset,
                scratch,
                group,
                0x4c47_018b + index as u32,
            )?;
        }
        let mut load = pmu_volt::build_volt_load_rpc();
        let result = transport.execute(io, &mut load);
        let observed = match result {
            Ok(status) | Err(status) => status,
        };
        io.note(0x4c47_018e, observed.0);
        let status = result?;
        if status != NvStatus::OK {
            return Err(status);
        }
        let read = Self::read_logic_voltage(io, transport);
        io.note(
            0x4c47_018f,
            read.as_ref().err().map_or(0, |status| status.0),
        );
        let uv = read?;
        io.note(0x4c47_0190, uv);
        if uv == 0 {
            Err(INVALID_STATE)
        } else {
            Ok(())
        }
    }
}

pub(super) struct Session {
    framebuffer: Framebuffer,
    transport: pmu_fbq::Transport,
    gating: [u32; GATING_REGISTERS.len()],
    reset_on_stop: bool,
    fan_loaded: bool,
}

pub(super) struct SessionStorage(ImageBuffer);

impl SessionStorage {
    #[inline(never)]
    pub(super) fn allocate(framebuffer: Framebuffer) -> Result<Self, i32> {
        let storage = ImageBuffer::allocate(core::mem::size_of::<Session>())?;
        let session = core::mem::ManuallyDrop::new(Session::new(framebuffer));
        unsafe {
            unsafe extern "C" {
                fn nv_rs_copy_owned(destination: *mut c_void, source: *const c_void, bytes: usize);
            }
            nv_rs_copy_owned(
                storage.ptr.as_ptr().cast(),
                (&*session as *const Session).cast(),
                core::mem::size_of::<Session>(),
            );
        }
        Ok(Self(storage))
    }

    pub(super) fn get(&mut self) -> &mut Session {
        unsafe { &mut *self.0.ptr.cast::<Session>().as_ptr() }
    }
}

impl Drop for SessionStorage {
    fn drop(&mut self) {
        unsafe { core::ptr::drop_in_place(self.get()) };
    }
}

impl Session {
    pub(super) fn new(framebuffer: Framebuffer) -> Self {
        Self {
            framebuffer,
            transport: pmu_fbq::Transport::for_gp107(),
            gating: [0; GATING_REGISTERS.len()],
            reset_on_stop: false,
            fan_loaded: false,
        }
    }

    #[inline(never)]
    pub(super) fn start(&mut self, aperture: &mut Aperture<'_>) -> Result<(), StartError> {
        let tables = prepare(aperture, self.framebuffer, &mut self.gating)?;
        let mut io = PmuIo {
            aperture,
            framebuffer: self.framebuffer,
            tables: tables.bytes(),
            saved_gating: self.gating,
            clock: LinuxClock,
        };
        let result = gp107_pmu_init::start(
            &mut io,
            &inputs(self.framebuffer),
            &mut self.transport,
            || unsafe { nv_rs_os_schedule_tick() },
        );
        let result = match &result {
            Ok(receipt) => {
                io.note(0x4c47_00d1, u32::from(receipt.falcon_value));
                for (slot, value) in HEAP_SEED_OBS.iter().zip(receipt.heap_seed_obs) {
                    slot.store(value, core::sync::atomic::Ordering::Relaxed);
                }
                io.register_acr_region(&mut self.transport)
                    .and_then(|()| io.bootstrap_sec2(&mut self.transport))
            }
            Err(error) => Err(*error),
        };
        match result {
            Ok(()) => Ok(()),
            Err(error) => {
                io.note(0x4c47_00d2, error.0);
                io.stop(&mut self.transport, false).map_err(|status| {
                    io.note(0x4c47_00d3, status.0);
                    StartError::Stop(errno(status))
                })?;
                self.transport.shut_down();
                Err(StartError::Init(errno(error)))
            }
        }
    }

    #[inline(never)]
    pub(super) fn start_runtime_clock(
        &mut self,
        aperture: &mut Aperture<'_>,
        board: &BoardGroups,
    ) -> Result<RuntimeClock, StartError> {
        let mut io = PmuIo {
            aperture,
            framebuffer: self.framebuffer,
            tables: &[],
            saved_gating: self.gating,
            clock: LinuxClock,
        };
        let baseline = read_clock_state(io.aperture.guard, board.is_gp102())
            .map_err(|status| StartError::Init(errno(status)))?;
        let mut vfe_touched = false;
        let result =
            Self::configure_runtime_clock(&mut io, &mut self.transport, board, &mut vfe_touched, &mut self.fan_loaded);
        match result {
            Ok(clock) => Ok(clock),
            Err(error) => {
                if self.fan_loaded && !self.transport.has_failed() {
                    let _ = BoardGroups::unload_fan(&mut io, &mut self.transport);
                    self.fan_loaded = false;
                }
                let cleanup = if vfe_touched {
                    BoardGroups::set_vfe_active(&mut io, &mut self.transport, false)
                } else {
                    Ok(())
                };
                let cleanup =
                    cleanup.and_then(|()| verify_clock_state(io.aperture.guard, &baseline));
                if let Err(status) = cleanup {
                    io.note(0x4c47_01b6, status.0);
                    return Err(StartError::Stop(errno(status)));
                }
                // Before enabling VFE, a lost reply can only affect table
                // upload. Reset and verify the Falcon with its backing still
                // reserved if the queue can no longer acknowledge detach.
                self.reset_on_stop = !vfe_touched && self.transport.has_failed();
                io.note(0x4c47_01b5, error as u32);
                Err(StartError::Init(error))
            }
        }
    }

    #[inline(never)]
    fn configure_runtime_clock(
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        board: &BoardGroups,
        vfe_touched: &mut bool,
        fan_loaded: &mut bool,
    ) -> Result<RuntimeClock, i32> {
        // Stage markers so a refusal names the step it came from instead of only its code
        // (0x4c47_01b5 records just the error; JOURNAL W12 could not tell the sites apart).
        let tables = match board.load_tables(io, transport, fan_loaded) {
            Ok(tables) => tables,
            Err(status) => {
                io.note(0x4c47_01bb, 1);
                return Err(errno(status));
            }
        };
        let mut status = match ImageBuffer::allocate(gp107_clock_points::STATUS_BYTES) {
            Ok(status) => status,
            Err(error) => {
                io.note(0x4c47_01bb, 2);
                return Err(error);
            }
        };
        if let Err(status) = gp107_clock_points::serialize_status(tables.points, status.bytes_mut())
        {
            io.note(0x4c47_01bb, 3);
            return Err(errno(status));
        }
        *vfe_touched = true;
        if let Err(status) = BoardGroups::set_vfe_active(io, transport, true) {
            io.note(0x4c47_01bb, 4);
            return Err(errno(status));
        }
        match Self::apply_runtime_clock(io, transport, board, &tables, status) {
            Ok(clock) => Ok(clock),
            Err(status) => {
                io.note(0x4c47_01bb, 5);
                Err(errno(status))
            }
        }
    }

    #[inline(never)]
    fn init_pmgr_power(
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        ina: gp10x_boost3::Ina3221Config,
    ) -> Result<(ImageBuffer, u32), NvStatus> {
        // Upload PMGR I2C_DEVICE (0x2a), PWR_DEVICE (0x27), PWR_CHANNEL (0x28), then PMGR_LOAD.
        // Required on GP102 because NV_PMGR_I2C2_PRIV_LEVEL_MASK (0xd7a8=0xcf) locks I2C port 2
        // writes to the signed LS PMU falcon.
        let mut i2c_buf = ImageBuffer::allocate(gp10x_boost3::PMGR_I2C_DEVICE_BYTES)
            .map_err(|_| NvStatus::INSUFFICIENT_RESOURCES)?;
        gp10x_boost3::serialize_pmgr_i2c_device_group(ina, i2c_buf.bytes_mut())?;
        BoardGroups::upload_group(
            io,
            transport,
            gp10x_boost3::UNIT_PMGR,
            gp10x_boost3::PMGR_CLASS_I2C_DEVICE,
            gp10x_boost3::PMGR_I2C_DEVICE_OFFSET,
            gp10x_boost3::PMGR_I2C_DEVICE_SCRATCH,
            i2c_buf.bytes(),
            0x4c47_0270,
        )?;
        drop(i2c_buf);

        let mut pdev_buf = ImageBuffer::allocate(gp10x_boost3::PMGR_PWR_DEVICE_BYTES)
            .map_err(|_| NvStatus::INSUFFICIENT_RESOURCES)?;
        gp10x_boost3::serialize_pmgr_pwr_device_group(ina, pdev_buf.bytes_mut())?;
        BoardGroups::upload_group(
            io,
            transport,
            gp10x_boost3::UNIT_PMGR,
            gp10x_boost3::PMGR_CLASS_PWR_DEVICE,
            gp10x_boost3::PMGR_PWR_DEVICE_OFFSET,
            gp10x_boost3::PMGR_PWR_DEVICE_SCRATCH,
            pdev_buf.bytes(),
            0x4c47_0271,
        )?;
        drop(pdev_buf);

        let mut pch_buf = ImageBuffer::allocate(gp10x_boost3::PMGR_PWR_CHANNEL_BYTES)
            .map_err(|_| NvStatus::INSUFFICIENT_RESOURCES)?;
        gp10x_boost3::serialize_pmgr_pwr_channel_group(ina, pch_buf.bytes_mut())?;
        BoardGroups::upload_group(
            io,
            transport,
            gp10x_boost3::UNIT_PMGR,
            gp10x_boost3::PMGR_CLASS_PWR_CHANNEL,
            gp10x_boost3::PMGR_PWR_CHANNEL_OFFSET,
            gp10x_boost3::PMGR_PWR_CHANNEL_SCRATCH,
            pch_buf.bytes(),
            0x4c47_0272,
        )?;
        drop(pch_buf);

        let mut load = gp10x_boost3::build_pmgr_load_rpc();
        let status = transport.execute(io, &mut load)?;
        io.note(0x4c47_0273, status.0);
        if status != NvStatus::OK {
            return Err(status);
        }

        let mut status_buf = ImageBuffer::allocate(gp10x_boost3::PMGR_PWR_CHANNEL_STATUS_BYTES)
            .map_err(|_| NvStatus::INSUFFICIENT_RESOURCES)?;
        match Self::query_pmgr_power_mw(
            io,
            transport,
            ina,
            &mut status_buf,
            gp10x_boost3::Boost3InjectFault::Off,
            None,
        ) {
            Ok(Some(mw)) => Ok((status_buf, mw)),
            Ok(None) => {
                let _ = Self::unload_pmgr_power(io, transport);
                Err(INVALID_STATE)
            }
            Err(err) => {
                if !transport.has_failed() {
                    let _ = Self::unload_pmgr_power(io, transport);
                }
                Err(err)
            }
        }
    }

    #[inline(never)]
    fn unload_pmgr_power(
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
    ) -> Result<(), NvStatus> {
        let mut unload = gp10x_boost3::build_pmgr_unload_rpc();
        let status = transport.execute(io, &mut unload)?;
        io.note(0x4c47_0275, status.0);
        if status == NvStatus::OK { Ok(()) } else { Err(status) }
    }

    #[inline(never)]
    fn query_pmgr_power_mw(
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        ina: gp10x_boost3::Ina3221Config,
        status_buf: &mut ImageBuffer,
        inject: gp10x_boost3::Boost3InjectFault,
        inject_56_out: Option<&mut bool>,
    ) -> Result<Option<u32>, NvStatus> {
        use pmu_fbq::{Io, Queue};
        match inject {
            gp10x_boost3::Boost3InjectFault::PowerRpcOnce => {
                io.note(0x4c47_0274, pmu_fbq::GENERIC.0);
                io.note(0x4c47_0276, 0xfe);
                return Err(pmu_fbq::GENERIC);
            }
            gp10x_boost3::Boost3InjectFault::PowerRpcRepeat => {
                io.note(0x4c47_0274, pmu_fbq::GENERIC.0);
                io.note(0x4c47_0276, 0xfd);
                return Err(pmu_fbq::GENERIC);
            }
            gp10x_boost3::Boost3InjectFault::PowerImplausible => {
                return Ok(None);
            }
            gp10x_boost3::Boost3InjectFault::PowerRpcAndTransitionNotSupportedOnce => {
                if let Some(flag) = inject_56_out {
                    *flag = true;
                }
                io.note(0x4c47_0274, pmu_fbq::GENERIC.0);
                io.note(0x4c47_0276, 0xfc);
                return Err(pmu_fbq::GENERIC);
            }
            _ => {}
        }
        gp10x_boost3::init_pmgr_channel_status_request(ina, status_buf.bytes_mut())?;
        io.surface_write(gp10x_boost3::PMGR_PWR_CHANNEL_STATUS_OFFSET, status_buf.bytes())?;
        let mut request = pmu_volt::build_volt_boardobjgrp_set_rpc(gp10x_boost3::PMGR_CLASS_PWR_CHANNEL);
        request[1] = gp10x_boost3::UNIT_PMGR;
        request[0x11] = 1; // GET_STATUS (copy-out)
        let status = transport.execute_with_scratch(
            io,
            Queue::Low,
            &mut request,
            gp10x_boost3::PMGR_PWR_CHANNEL_STATUS_SCRATCH,
        )?;
        if status != NvStatus::OK {
            io.note(0x4c47_0274, status.0);
            io.note(
                0x4c47_0276,
                u32::from(request[5]) | (u32::from(request[4]) << 8),
            );
            return Err(status);
        }
        io.surface_read(gp10x_boost3::PMGR_PWR_CHANNEL_STATUS_OFFSET, status_buf.bytes_mut())?;
        Ok(gp10x_boost3::parse_pmgr_channel_status_mw(ina, status_buf.bytes()))
    }

    #[inline(never)]
    fn try_init_p40_power(
        io: &mut PmuIo<'_, '_>,
        rom: &[u8],
    ) -> Result<Option<P40PowerBox>, NvStatus> {
        let pci_id = io.register(gp10x_mclk_p0::PCI_CONFIG_MIRROR)?;
        if pci_id != gp10x_mclk_p0::PCI_ID_TESLA_P40 {
            return Ok(None);
        }
        let cfg = match gp10x_boost3::P40PowerConfig::from_rom(rom) {
            Ok(cfg) => cfg,
            Err(reason) => {
                io.note(0x4c47_02b0, reason as u32);
                return Ok(None);
            }
        };
        io.note(0x4c47_02b2, cfg.rated_power_mw);
        match P40PowerBox::new(cfg) {
            Ok(power) => Ok(Some(power)),
            Err(err) => {
                io.note(0x4c47_02b0, 0x8000_0000 | err.0);
                Ok(None)
            }
        }
    }

    #[inline(never)]
    fn try_init_boost3(
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        tables: &ClockTables<'_>,
        status: ImageBuffer,
        rated_peak: OperatingPoint,
        initial_uv: u32,
    ) -> Result<Option<Boost3Box>, NvStatus> {
        if gp10x_boost3::Boost3Mode::from_param(crate::adapter_start::effective_gp10x_boost3(
            io.aperture.guard.pci_token(),
        )) != gp10x_boost3::Boost3Mode::Enable
        {
            return Ok(None);
        }
        let boot0 = io.register(0x0000_0000)?;
        let pci_id = io.register(gp10x_mclk_p0::PCI_CONFIG_MIRROR)?;
        let cfg = match gp10x_boost3::Boost3VbiosConfig::from_rom(tables.rom, boot0, pci_id) {
            Ok(cfg) => cfg,
            Err(reason) => {
                io.note(0x4c47_0260, reason as u32);
                return Ok(None);
            }
        };
        let (pmgr_status, idle_power_mw) = match Self::init_pmgr_power(io, transport, cfg.ina3221) {
            Ok(pair) => pair,
            Err(err) => {
                io.note(0x4c47_0260, gp10x_boost3::Boost3Refusal::Ina3221LiveProbe as u32);
                return if transport.has_failed() { Err(err) } else { Ok(None) };
            }
        };
        io.note(0x4c47_0261, idle_power_mw);

        let mut vfe_set_buf = ImageBuffer::allocate(gp10x_boost3::VFE_MONITOR_SET_BYTES)
            .map_err(|_| NvStatus::INSUFFICIENT_RESOURCES)?;
        let set_arr: &mut [u8; gp10x_boost3::VFE_MONITOR_SET_BYTES] =
            vfe_set_buf.bytes_mut().try_into().map_err(|_| INVALID_STATE)?;
        gp10x_boost3::init_vfe_monitor_set_rpc(set_arr, cfg.rel_vfe_idx);
        let set_status = transport.execute(io, set_arr)?;
        if set_status != NvStatus::OK {
            io.note(0x4c47_0260, gp10x_boost3::Boost3Refusal::PmuVfeMonitor as u32);
            if !transport.has_failed() {
                let _ = Self::unload_pmgr_power(io, transport);
            }
            return if transport.has_failed() { Err(set_status) } else { Ok(None) };
        }
        drop(vfe_set_buf);

        let mut vfe_get_buf = ImageBuffer::allocate(gp10x_boost3::VFE_MONITOR_GET_BYTES)
            .map_err(|_| NvStatus::INSUFFICIENT_RESOURCES)?;
        let vrel_uv = match Self::query_vfe_vrel_uv(io, transport, &mut vfe_get_buf) {
            Ok(Some(uv)) => uv,
            Ok(None) => {
                io.note(0x4c47_0260, gp10x_boost3::Boost3Refusal::PmuVfeMonitor as u32);
                let _ = Self::unload_pmgr_power(io, transport);
                return Ok(None);
            }
            Err(err) => {
                io.note(0x4c47_0260, gp10x_boost3::Boost3Refusal::PmuVfeMonitor as u32);
                if !transport.has_failed() {
                    let _ = Self::unload_pmgr_power(io, transport);
                }
                return if transport.has_failed() { Err(err) } else { Ok(None) };
            }
        };
        io.note(0x4c47_0262, vrel_uv);

        let ladder_buf =
            ImageBuffer::allocate(core::mem::size_of::<gp10x_boost3::Boost3Ladder>())
                .map_err(|_| NvStatus::INSUFFICIENT_RESOURCES)?;
        let ladder =
            unsafe { &mut *ladder_buf.ptr.as_ptr().cast::<gp10x_boost3::Boost3Ladder>() };
        let count = match ladder.populate_from_curve(
            tables.rom,
            tables.fll,
            status.bytes(),
            rated_peak,
            cfg.factory_delta_khz,
            vrel_uv,
        ) {
            Ok(n) if n >= 2 => n,
            _ => {
                io.note(0x4c47_0260, gp10x_boost3::Boost3Refusal::LadderBuild as u32);
                let _ = Self::unload_pmgr_power(io, transport);
                return Ok(None);
            }
        };
        io.note(0x4c47_0263, count as u32);
        if let Some(top) = ladder.get(count - 1) {
            io.note(0x4c47_0264, top.clocks.gpc_khz);
            io.note(0x4c47_0265, top.rail.target_uv);
        }
        crate::rmapi_node::gp10x_publish_power_volt(
            io.aperture.guard.pci_token(),
            initial_uv,
            idle_power_mw,
            cfg.rated_power_mw,
            None,
        );
        Ok(Some(Boost3Box::new(
            cfg,
            vrel_uv,
            rated_peak,
            ladder_buf,
            status,
            vfe_get_buf,
            pmgr_status,
            io.clock.monotonic_ns(),
            rated_peak.clocks.gpc_khz,
        )?))
    }

    #[inline(never)]
    fn query_vfe_vrel_uv(
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        vfe_get_buf: &mut ImageBuffer,
    ) -> Result<Option<u32>, NvStatus> {
        let get_arr: &mut [u8; gp10x_boost3::VFE_MONITOR_GET_BYTES] =
            vfe_get_buf.bytes_mut().try_into().map_err(|_| INVALID_STATE)?;
        gp10x_boost3::init_vfe_monitor_get_rpc(get_arr);
        let status = transport.execute(io, get_arr)?;
        if status != NvStatus::OK {
            return Err(status);
        }
        Ok(gp10x_boost3::parse_vfe_monitor_get_uv(get_arr))
    }

    #[inline(never)]
    fn apply_runtime_clock(
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        board: &BoardGroups,
        tables: &ClockTables<'_>,
        mut status: ImageBuffer,
    ) -> Result<RuntimeClock, NvStatus> {
        io.note(0x4c47_01be, 1);
        BoardGroups::read_clock_curve(io, transport, status.bytes_mut())?;
        io.note(0x4c47_01be, 2);
        let point = BoardGroups::note_operating_point(io, tables.rom, tables.fll, status.bytes())?;
        io.note(0x4c47_01be, 3);
        let vid = gp107_voltage::ThermalVid::from_groups(board.voltage.bytes())?;
        vid.expected_duty(point.rail.target_uv)?;
        io.note(0x4c47_01be, 4);
        let (duty, initial_uv) = BoardGroups::read_vid(io, &vid)?;
        io.note(0x4c47_01be, 5);
        let initial = BoardGroups::read_fll_requests(io, tables.fll, board.gp102)?;
        // GP102 boots in P8 at 0.700 V below the P0 MCLK/video VFE floor (observed on GP102 only).
        if initial_uv != BoardGroups::read_logic_voltage(io, transport)?
            || (!board.is_gp102() && initial_uv < point.rail.minimum_uv)
            || initial_uv >= point.rail.target_uv
            || initial.gpc_khz >= point.clocks.gpc_khz
            || initial.xbar_khz > point.clocks.xbar_khz
            || initial.sys_khz > point.clocks.sys_khz
        {
            return Err(INVALID_STATE);
        }
        let baseline = OperatingPoint {
            clocks: initial,
            rail: LogicRail {
                target_uv: initial_uv,
                minimum_uv: initial_uv,
            },
        };
        if vid.expected_duty(initial_uv)? != duty {
            return Err(INVALID_STATE);
        }
        let (vid_period, vid_base_uv, vid_scale_uv) = vid.calibration();
        io.note(0x4c47_01be, 6);
        let levels = gp107_clock_pstate::ClockPstates::from_rom(tables.rom)?;
        io.note(0x4c47_01be, 7);
        let boost3 = if board.gp102 { Self::try_init_boost3(io, transport, tables, status, point, initial_uv)? } else { None };
        let p40_power = if board.gp102 && boost3.is_none() {
            Self::try_init_p40_power(io, tables.rom)?
        } else {
            None
        };
        io.note(0x4c47_01be, 8);
        let clock = RuntimeClock::allocate(tables.fll, tables.rom, vid, baseline, point, levels.highest_target(), board.gp102, boost3, p40_power);
        if board.gp102 {
            let pci = io.aperture.guard.pci_token();
            if clock.is_ok() {
                crate::rmapi_node::gp10x_publish_vid_calibration(pci, vid_period, vid_base_uv, vid_scale_uv);
            } else {
                crate::rmapi_node::gp10x_clear_vid_calibration(pci);
            }
        }
        clock
    }

    #[inline(never)]
    pub(super) fn stop_runtime_clock(
        &mut self,
        aperture: &mut Aperture<'_>,
        clock: &mut RuntimeClock,
    ) -> Result<(), i32> {
        let mut io = PmuIo {
            aperture,
            framebuffer: self.framebuffer,
            tables: &[],
            saved_gating: self.gating,
            clock: LinuxClock,
        };
        if clock.data().hardware.p40_mclk_held {
            let res = clock.data().hardware.p40_down_held(&mut io, &mut self.transport);
            io.note(0x4c47_15e4, res.as_ref().map_or_else(|e| 0x8000_0000 | e.0, |_| 0));
            if res.is_err() {
                // Fail closed at stop: DRAM may still be at P0 and the next driver must
                // not inherit it. teardown_last_resort will verify P8 before lowering
                // the rail or fail the stop.
                clock.data().hardware.mclk_restore_failed = true;
            }
        }
        if !clock.data().hardware.gp102 {
            clock.data().hardware.restore(&mut io, &mut self.transport).map_err(errno)?;
            return BoardGroups::set_vfe_active(&mut io, &mut self.transport, false).map_err(errno);
        }
        let latched_before = clock.data().hardware.mclk_restore_failed;
        let restored = clock.data().hardware.restore(&mut io, &mut self.transport);
        let restored = if restored.is_ok() {
            clock.data().hardware.restore_initial(&mut io, &mut self.transport)
        } else {
            restored
        };
        let pci = io.aperture.guard.pci_token();
        crate::rmapi_node::gp10x_publish_power_volt(pci, 0, 0, 0, None);
        crate::rmapi_node::gp10x_clear_vid_calibration(pci);
        if clock.data().hardware.boost3.is_some() && !self.transport.has_failed() {
            let _ = Self::unload_pmgr_power(&mut io, &mut self.transport);
        }
        if clock.data().hardware.mclk_restore_failed {
            // Nothing after this lowers the rail: without a last resort the next owner of
            // the GPU inherits boost voltage and possibly DRAM at P0.
            let outcome = clock.data().hardware
                .teardown_last_resort(&mut io, &mut self.transport, latched_before);
            io.note(0x4c47_01f0, outcome.note());
            if outcome != gp10x_mclk_p0::TeardownOutcome::Restored {
                // DRAM is not shown at P8: leave VFE running with the clocks and the rail.
                return restored.and(Err(INVALID_STATE)).map_err(errno);
            }
            return BoardGroups::set_vfe_active(&mut io, &mut self.transport, false).map_err(errno);
        }
        let disabled = BoardGroups::set_vfe_active(&mut io, &mut self.transport, false);
        restored.and(disabled).map_err(errno)
    }

    #[inline(never)]
    pub(super) fn service_runtime_clock(
        &mut self,
        aperture: &mut Aperture<'_>,
        clock: &mut RuntimeClock,
        request: Option<[u32; 5]>,
    ) -> Result<(), NvStatus> {
        let clock = clock.data();
        if request.is_none() && clock.hardware.gp102 && clock.hardware.mclk_restore_failed { return Ok(()); }
        let mut io = PmuIo {
            aperture,
            framebuffer: self.framebuffer,
            tables: &[],
            saved_gating: self.gating,
            clock: LinuxClock,
        };
        if request.is_none() && clock.hardware.p40_mclk_held && unsafe { nv_rs_mclk_down() } {
            let res = clock.hardware.p40_down_held(&mut io, &mut self.transport);
            io.note(0x4c47_15e3, res.as_ref().map_or_else(|e| 0x8000_0000 | e.0, |_| 0));
        }
        if clock.hardware.gp102 {
            let clearing_owner = match request {
                Some([client, handle, flags, _, destroy])
                    if destroy != 0 || flags == gp107_boost::CLEAR_CUDA =>
                {
                    Some((client, handle))
                }
                _ => None,
            };
            let has_active_owner = clock.owners.iter().any(|slot| {
                slot.as_ref().is_some_and(|owner| {
                    !clearing_owner
                        .is_some_and(|(c, h)| owner.client == c && owner.handle == h)
                })
            });
            clock.hardware.service_thermal_guard(
                &mut io,
                &mut self.transport,
                has_active_owner,
            );
        }
        if request.is_none() && clock.hardware.has_pending_rollback() {
            return clock.hardware.retry_rollback(&mut io, &mut self.transport);
        }
        let mut policy = RuntimeClockPolicy {
            io: &mut io,
            transport: &mut self.transport,
            hardware: &mut clock.hardware,
        };
        if let Some([client, handle, flags, duration, destroy]) = request {
            if policy.hardware.gp102 && (destroy != 0 || flags == gp107_boost::CLEAR_CUDA)
                && crate::adapter_start::effective_gp10x_mclk_p0(
                    policy.io.aperture.guard.pci_token(),
                ) != 0
            {
                policy.io.note(0x4c47_0201, destroy);
                policy.io.note(0x4c47_0202, client);
                policy.io.note(0x4c47_0203, handle);
                policy.io.note(0x4c47_0204, flags);
            }
            let existing = clock.owners.iter().position(|slot| {
                slot.as_ref()
                    .is_some_and(|owner| owner.client == client && owner.handle == handle)
            });
            let index = match existing {
                Some(index) => index,
                None if (flags, duration)
                    == (gp107_boost::ACQUIRE_CUDA, gp107_boost::PERMANENT) =>
                {
                    let owner = Some(BoostOwner {
                        client,
                        handle,
                        state: gp107_boost::Owner::default(),
                    });
                    if let Some(index) = clock.owners.iter().position(Option::is_none) {
                        clock.owners.as_mut_slice()[index] = owner;
                        index
                    } else {
                        clock
                            .owners
                            .push(owner)
                            .ok_or(NvStatus::INSUFFICIENT_RESOURCES)?
                    }
                }
                None => {
                    return clock.boost.control(
                        &mut gp107_boost::Owner::default(),
                        &mut policy,
                        flags,
                        duration,
                    );
                }
            };
            let slot = &mut clock.owners.as_mut_slice()[index];
            let owner = &mut slot.as_mut().ok_or(INVALID_STATE)?.state;
            let result = clock.boost.control(owner, &mut policy, flags, duration);
            if owner.is_empty() {
                *slot = None;
            }
            if clock.owners.iter().all(Option::is_none) {
                clock.hardware.thermal_guard.reset_context();
            }
            result
        } else {
            policy.hardware.service_boost3(policy.io, policy.transport);
            policy.hardware.service_p40_power(policy.io, policy.transport);
            let fast_tick = policy.hardware.boost3_fast_tick();
            let now = if policy.hardware.gp102 { policy.io.clock.monotonic_ns() } else { 0 };
            let run_boost_tick = if !fast_tick {
                policy.hardware.boost_tick_last_ns = now;
                true
            } else if policy.hardware.boost_tick_last_ns == 0
                || now.wrapping_sub(policy.hardware.boost_tick_last_ns) >= 950_000_000
            {
                policy.hardware.boost_tick_last_ns = now;
                true
            } else {
                false
            };
            let tick_res = if run_boost_tick {
                clock.boost.tick(&mut policy).map(|_| ())
            } else {
                Ok(())
            };
            let all_idle = clock.owners.iter().all(|slot| slot.is_none())
                && !clock.hardware.raised
                && !clock.hardware.clock_changed
                && !clock.hardware.voltage_changed;
            // W22 saw a mode write produce no notes at all, so the tick's own decision is now
            // recorded: 4c470213 = (gen << 8) | reason bits, emitted whenever the generation moved
            // (bit0 = not all_idle, bit1 = not gp102, bit2 = thermal latched, bit3 = restore_failed);
            // 4c470214 = (gen << 8) | mode when the service pass is actually entered.
            // W60a: read-only scan for a vendor command element left in framebuffer by a previous
            // driver. FB is not cleared on unload, so this recovers the vendor's own bytes instead of
            // reconstructing them (W59a showed the trace has no payload). It only reads.
            if !clock.hardware.scan_done {
                clock.hardware.scan_done = true;
                let mib = unsafe { nv_rs_scan_element() };
                if mib != 0 {
                    let limit = u64::from(mib).saturating_mul(1 << 20);
                    let mut found = 0xffff_ffffu32;
                    let mut reads_ok = 0u32;
                    let mut reads_failed = 0u32;
                    // W62: starting at the surface meant zero iterations when the surface sits above the
                    // limit (02ee = 02ef = 0 while the planted self-test passed). Scan FB from 0, and
                    // record where our surface is (02f2) so that fact is visible rather than implied.
                    io.note(0x4c47_02f2, io.framebuffer.surface as u32);
                    let mut address = 0u64;
                    while address < limit && found == 0xffff_ffff {
                        let mut counts = [0u8; 8];
                        if read_snapshot(io.aperture, address + 0x718, &mut counts).is_ok() {
                            reads_ok = reads_ok.saturating_add(1);
                            let words = u32::from_le_bytes(counts[0..4].try_into().unwrap());
                            let bytes = u32::from_le_bytes(counts[4..8].try_into().unwrap());
                            // W61 searched for the header (byte1 0x02, byte2 0x01) that came from
                            // _nv016035rm - a function nothing calls (A110) - and found nothing in
                            // 2 GiB. Search instead for the *length pair*, which is independent of
                            // that model: a word count of one of the P40 programmes with a byte count
                            // of exactly four times it.
                            if matches!(words, 0x280 | 0x4f0 | 0x42c) && bytes == words * 4 {
                                found = address as u32;
                                io.note(0x4c47_02e8, words);
                                io.note(0x4c47_02e9, bytes);
                            }
                        } else {
                            reads_failed = reads_failed.saturating_add(1);
                        }
                        if found != 0xffff_ffff {
                            let mut first = [0u8; 0x10];
                            if read_snapshot(io.aperture, u64::from(found), &mut first).is_ok() {
                                for (index, chunk) in first.chunks_exact(4).enumerate() {
                                    io.note(
                                        0x4c47_02ea + index as u32,
                                        u32::from_le_bytes(chunk.try_into().unwrap()),
                                    );
                                }
                            }
                        }
                        address += 0x800;
                    }
                    io.note(0x4c47_02e7, found);
                    // W62a: a negative only means something if the reads worked and the test can fire.
                    // 02ee/02ef count successful/failed slot reads; the planted self-test then writes a
                    // marker of our own inside our surface tail (never read by the PMU) and checks that
                    // the same read path and the same length-pair predicate find it - 02f0 read-back,
                    // 02f1 predicate. The marker is zeroed again afterwards.
                    io.note(0x4c47_02ee, reads_ok);
                    io.note(0x4c47_02ef, reads_failed);
                    let plant = (io.framebuffer.surface & !0x7ff) + 0x20_0000; // inside our surface tail
                    let marker = [0x80u8, 0x02, 0, 0, 0x00, 0x0a, 0, 0]; // 0x280 words, 0x0a00 bytes
                    let mut planted = 0u32;
                    let mut matched = 0u32;
                    if write_image(io.aperture, plant + 0x718, &marker).is_ok() {
                        let mut back = [0u8; 8];
                        if read_snapshot(io.aperture, plant + 0x718, &mut back).is_ok() && back == marker {
                            planted = 1;
                            let words = u32::from_le_bytes(back[0..4].try_into().unwrap());
                            let bytes = u32::from_le_bytes(back[4..8].try_into().unwrap());
                            if words == 0x280 && bytes == words * 4 {
                                matched = 1;
                            }
                        }
                        let zero = [0u8; 8];
                        let _ = write_image(io.aperture, plant + 0x718, &zero);
                    }
                    io.note(0x4c47_02f0, planted);
                    io.note(0x4c47_02f1, matched);
                }
            }
            let mclk_gen = unsafe { nv_rs_gp10x_mclk_p0_gen() };
            let gen_changed = mclk_gen != clock.hardware.mclk_gen;
            if !clock.hardware.mclk_tick_noted {
                // First decision, recorded even when nothing is done (4c4702cf): bit0 gen_changed,
                // bit1 all_idle, bit2 gp102, and the generation in bits 8+. Without this, "the
                // service never ran" and "it ran and correctly did nothing" look identical in dmesg -
                // five windows were spent in exactly that ambiguity (W38-W42).
                clock.hardware.mclk_tick_noted = true;
                let mut flags = 0u32;
                if !all_idle {
                    flags |= 1;
                }
                if !clock.hardware.gp102 {
                    flags |= 2;
                }
                io.note(0x4c47_02cf, (mclk_gen << 8) | flags);
                if !gen_changed {
                    // The request predates this tick, so nothing will happen: still show the memory
                    // state the card was handed over in (was stock's teardown at P0 or P8?).
                    let _ = ClockHardware::read_mclk_snapshot(&mut io);
                }
            }
            if gen_changed {
                const REASON_NOT_IDLE: u32 = 1 << 0;
                const REASON_NOT_GP102: u32 = 1 << 1;
                const REASON_LATCHED: u32 = 1 << 2;
                const REASON_RESTORE_FAILED: u32 = 1 << 3;
                let mut flags = 0u32;
                if !all_idle {
                    flags |= REASON_NOT_IDLE;
                }
                if !clock.hardware.gp102 {
                    flags |= REASON_NOT_GP102;
                }
                if clock.hardware.thermal_guard.is_latched() {
                    flags |= REASON_LATCHED;
                }
                if clock.hardware.mclk_restore_failed {
                    flags |= REASON_RESTORE_FAILED;
                }
                io.note(0x4c47_0213, (mclk_gen << 8) | flags);
                if clock.hardware.gp102 && all_idle {
                    clock.hardware.mclk_gen = mclk_gen;
                    let mode = crate::adapter_start::effective_gp10x_mclk_p0(
                        io.aperture.guard.pci_token(),
                    );
                    io.note(0x4c47_0214, (mclk_gen << 8) | mode);
                    let _ = clock.hardware.service_mclk_p0(&mut io, &mut self.transport, mode);
                }
            }
            tick_res
        }
    }

    #[inline(never)]
    pub(super) fn start_graphics(&mut self, aperture: &mut Aperture<'_>) -> Result<(), i32> {
        if !self.transport.region_sent() {
            return Err(-5);
        }
        let mut io = PmuIo {
            aperture,
            framebuffer: self.framebuffer,
            tables: &[],
            saved_gating: self.gating,
            clock: LinuxClock,
        };
        for (index, falcon) in [pmu_fbq::FALCON_FECS, pmu_fbq::FALCON_GPCCS]
            .into_iter()
            .enumerate()
        {
            let mut request = pmu_fbq::bootstrap_request(falcon, true);
            let status = self
                .transport
                .execute(&mut io, &mut request)
                .map_err(errno)?;
            io.note(0x4c47_0189 + index as u32, status.0);
            if status != NvStatus::OK {
                return Err(errno(status));
            }
        }
        Ok(())
    }

    #[inline(never)]
    pub(super) fn stop(&mut self, aperture: &mut Aperture<'_>) -> Result<(), i32> {
        let mut io = PmuIo {
            aperture,
            framebuffer: self.framebuffer,
            tables: &[],
            saved_gating: self.gating,
            clock: LinuxClock,
        };
        let was_fan_loaded = self.fan_loaded;
        if was_fan_loaded {
            BoardGroups::note_fan_pwm(&mut io, 0x4c47_0225, 0x4c47_0226);
            if !self.transport.has_failed() { let _ = BoardGroups::unload_fan(&mut io, &mut self.transport); }
            self.fan_loaded = false;
            BoardGroups::note_fan_pwm(&mut io, 0x4c47_022b, 0x4c47_022c);
        }
        io.stop(&mut self.transport, self.reset_on_stop).map_err(|status| {
            io.note(0x4c47_00d3, status.0);
            errno(status)
        })?;
        if was_fan_loaded {
            BoardGroups::note_fan_pwm(&mut io, 0x4c47_0231, 0x4c47_0232);
        }
        self.transport.shut_down();
        Ok(())
    }
}

impl RuntimeClock {
    pub(super) fn destroy(&mut self, client: u32, handle: u32, pci: *mut c_void) -> Result<(), NvStatus> {
        let clock = self.data();
        if clock.hardware.gp102 && crate::adapter_start::effective_gp10x_mclk_p0(pci) != 0 {
            unsafe {
                nv_rs_bringup_note(pci, 0x4c47_0201, 1);
                nv_rs_bringup_note(pci, 0x4c47_0202, client);
                nv_rs_bringup_note(pci, 0x4c47_0203, handle);
                nv_rs_bringup_note(pci, 0x4c47_0204, 0);
            }
        }

        let existing = clock.owners.iter().position(|slot| {
            slot.as_ref()
                .is_some_and(|owner| owner.client == client && owner.handle == handle)
        });
        if let Some(index) = existing {
            let slot = &mut clock.owners.as_mut_slice()[index];
            clock
                .boost
                .destroy(&mut slot.as_mut().ok_or(INVALID_STATE)?.state)?;
            *slot = None;
            if clock.owners.iter().all(Option::is_none) {
                clock.hardware.thermal_guard.reset_context();
            }
        }
        Ok(())
    }

    pub(super) fn has_pending_rollback(&mut self) -> bool {
        self.data().hardware.has_pending_rollback()
    }

    #[inline(never)]
    fn allocate(
        fll: &[u8],
        rom: &[u8],
        vid: gp107_voltage::ThermalVid,
        baseline: OperatingPoint,
        peak: OperatingPoint,
        highest_target: u32,
        gp102: bool,
        boost3: Option<Boost3Box>,
        p40_power: Option<P40PowerBox>,
    ) -> Result<Self, NvStatus> {
        let allocation =
            |bytes| ImageBuffer::allocate(bytes).map_err(|_| NvStatus::INSUFFICIENT_RESOURCES);
        let packet = allocation(gp107_clock_transition::REQUEST_BYTES)?;
        let seq_buf = if gp102 { Some(allocation(gp10x_mclk_p0::SEQ_MAX_BYTES)?) } else { None };
        let mut fll_group = allocation(fll.len())?;
        for (byte, source) in fll_group.bytes_mut().iter_mut().zip(fll) {
            *byte = core::hint::black_box(*source);
        }
        let rom_image = if boost3.is_some() {
            let mut image = allocation(rom.len())?;
            for (byte, source) in image.bytes_mut().iter_mut().zip(rom) { *byte = core::hint::black_box(*source); }
            Some(image)
        } else { None };
        let storage = allocation(core::mem::size_of::<RuntimeClockData>())?;
        let data = storage.ptr.as_ptr().cast::<RuntimeClockData>();
        // The zeroed kernel allocation provides the alignment of all fields.
        // Initialize in place to avoid copying the aggregate in kernel code.
        unsafe {
            let hardware = core::ptr::addr_of_mut!((*data).hardware);
            core::ptr::addr_of_mut!((*hardware).gp102).write(gp102);
            core::ptr::addr_of_mut!((*hardware).fll).write(fll_group);
            core::ptr::addr_of_mut!((*hardware).rom).write(rom_image);
            core::ptr::addr_of_mut!((*hardware).vid).write(vid);
            core::ptr::addr_of_mut!((*hardware).baseline).write(baseline);
            core::ptr::addr_of_mut!((*hardware).initial).write(baseline);
            core::ptr::addr_of_mut!((*hardware).peak).write(peak);
            core::ptr::addr_of_mut!((*hardware).current).write(baseline);
            core::ptr::addr_of_mut!((*hardware).highest_target).write(highest_target);
            core::ptr::addr_of_mut!((*hardware).voltage_changed).write(false);
            core::ptr::addr_of_mut!((*hardware).clock_changed).write(false);
            core::ptr::addr_of_mut!((*hardware).raised).write(false);
            core::ptr::addr_of_mut!((*hardware).fll_restore_accepted).write(false);
            core::ptr::addr_of_mut!((*hardware).voltage_restore_accepted).write(false);
            core::ptr::addr_of_mut!((*hardware).rollback_retries).write(0);
            core::ptr::addr_of_mut!((*hardware).packet).write(packet);
            core::ptr::addr_of_mut!((*hardware).seq_buf).write(seq_buf);
            // W43: seeding with the *current* generation swallows a request that was made before
            // this runtime existed - the probe wrote mode 2 during insmod, the runtime pooled the
            // hardware here afterwards, the seed recorded gen 2, so the first tick saw
            // gen_changed = 0 and serviced nothing. Seed one below when a request is pending
            // (gen != 0): the first tick then services exactly that request once. With no request
            // (gen == 0) the seed is unchanged, so a plain boot still services nothing.
            let current = if gp102 { nv_rs_gp10x_mclk_p0_gen() } else { 0 };
            let seed = if current == 0 { 0 } else { current.wrapping_sub(1) };
            core::ptr::addr_of_mut!((*hardware).mclk_gen).write(seed);
            core::ptr::addr_of_mut!((*hardware).mclk_tick_noted).write(false);
            core::ptr::addr_of_mut!((*hardware).scan_done).write(false);
            core::ptr::addr_of_mut!((*hardware).mclk_init_done).write(false);
            core::ptr::addr_of_mut!((*hardware).mclk_p0_active).write(false);
            core::ptr::addr_of_mut!((*hardware).p40_mclk_held).write(false);
            core::ptr::addr_of_mut!((*hardware).p40_static_boost_active).write(false);
            core::ptr::addr_of_mut!((*hardware).mclk_restore_failed).write(false);
            core::ptr::addr_of_mut!((*hardware).mclk_active_subp0).write(0);
            core::ptr::addr_of_mut!((*hardware).mclk_touched).write(false);
            core::ptr::addr_of_mut!((*hardware).mclk_scope_checked).write(false);
            core::ptr::addr_of_mut!((*hardware).mclk_supported).write(false);
            core::ptr::addr_of_mut!((*hardware).mclk_p40).write(false);
            core::ptr::addr_of_mut!((*hardware).thermal_guard).write(gp10x_mclk_p0::ThermalGuard::new());
            core::ptr::addr_of_mut!((*hardware).thermal_last_sample_ns).write(0);
            core::ptr::addr_of_mut!((*hardware).boost_tick_last_ns).write(0);
            core::ptr::addr_of_mut!((*hardware).boost3).write(boost3);
            core::ptr::addr_of_mut!((*hardware).p40_power).write(p40_power);
            core::ptr::addr_of_mut!((*data).boost).write(gp107_boost::State::default());
            core::ptr::addr_of_mut!((*data).owners).write(KernelVec::new());
        }
        Ok(Self { storage })
    }

    fn data(&mut self) -> &mut RuntimeClockData {
        unsafe { &mut *self.storage.ptr.as_ptr().cast::<RuntimeClockData>() }
    }
}

impl Drop for RuntimeClock {
    fn drop(&mut self) {
        let data = self.data();
        data.owners.clear_and_free();
        unsafe { core::ptr::drop_in_place(data) }
    }
}


// W115 dance staging scratch (.bss; see submit_dance_phase - no runtime zeroing there).
static mut P40_DANCE_SCRATCH: [u8; gp10x_mclk_p0::DANCE_MAX_REQ_BYTES] = [0u8; gp10x_mclk_p0::DANCE_MAX_REQ_BYTES];


// W126: function-0 request buffer (.bss, zeroed at module load)
static mut FUNC0_REQ: [u8; 256] = [0u8; 256];

impl ClockHardware {
    fn raise(&mut self, io: &mut PmuIo<'_, '_>, transport: &mut pmu_fbq::Transport) -> Result<(), NvStatus> {
        if self.mclk_restore_failed || self.thermal_guard.is_latched() {
            return Err(INVALID_STATE);
        }
        if self.raised {
            return Ok(());
        }
        self.p40_static_boost_active = false;
        let p40_static_requested = self.gp102
            && io.register(gp10x_mclk_p0::PCI_CONFIG_MIRROR)?
                == gp10x_mclk_p0::PCI_ID_TESLA_P40
            && unsafe { nv_rs_gp10x_p40_static_sm_mhz() }
                == gp107_clock_transition::P40_STATIC_SM_MHZ;
        self.restore(io, transport)?;
        // Decide the MCLK scope from register reads alone, before the rail or any clock moves:
        // a board outside the observed scope boosts its core clocks and leaves DRAM at P8.
        let mclk_p0 = self.gp102
            && crate::adapter_start::effective_gp10x_mclk_p0(io.aperture.guard.pci_token()) == 3
            && !self.thermal_guard.p0_denied()
            && self.mclk_in_scope(io)?;
        let packet: &mut [u8; gp107_clock_transition::REQUEST_BYTES] =
            self.packet.bytes_mut().try_into().map_err(|_| INVALID_STATE)?;
        let (duty, actual_uv) = BoardGroups::read_vid(io, &self.vid)?;
        let clocks = BoardGroups::read_fll_requests(io, self.fll.bytes(), self.gp102)?;
        if self.vid.expected_duty(actual_uv)? != duty
            || actual_uv != BoardGroups::read_logic_voltage(io, transport)?
            || (!self.gp102 && actual_uv < self.peak.rail.minimum_uv)
            || actual_uv >= self.peak.rail.target_uv
            || clocks.gpc_khz >= self.peak.clocks.gpc_khz
            || clocks.xbar_khz > self.peak.clocks.xbar_khz
            || clocks.sys_khz > self.peak.clocks.sys_khz
        {
            return Err(INVALID_STATE);
        }
        self.baseline = OperatingPoint {
            clocks,
            rail: LogicRail {
                target_uv: actual_uv,
                minimum_uv: actual_uv,
            },
        };
        io.note(0x4c47_01a6, duty);
        self.voltage_changed = true;
        let result = (|| {
            let raised = BoardGroups::set_verified_voltage(
                io,
                transport,
                &self.vid,
                self.peak.rail,
                packet,
                self.gp102,
            )?;
            io.note(0x4c47_01a7, raised);
            io.note(0x4c47_01aa, 1);
            self.clock_changed = true;
            BoardGroups::request_fll(io, transport, self.peak, true, packet)?;
            BoardGroups::verify_fll(io, self.fll.bytes(), self.peak.clocks, self.gp102)?;
            Ok(())
        })();
        if let Err(error) = result {
            self.restore(io, transport)?;
            return Err(error);
        }
        if mclk_p0 {
            // An untouched failure leaves `mclk_restore_failed` clear, so this restore
            // lowers the core clocks and the rail again; a touched one refuses to.
            if let Err(error) = self.raise_mclk_p0(io, transport) {
                let _ = self.restore(io, transport);
                return Err(error);
            }
        }
        self.p40_static_boost_active =
            p40_static_requested && self.peak.clocks.gpc_khz > self.baseline.clocks.gpc_khz;
        self.raised = true;
        self.current = self.peak;
        if let Some(b3) = self.boost3.as_mut() {
            if !b3.faulted {
                b3.rated_point = self.peak;
                b3.gov.reset();
                b3.inject_transition_56 = false;
                b3.last_step_ns = 0;
                b3.last_refresh_ns = io.clock.monotonic_ns();
                b3.last_logged_khz = self.peak.clocks.gpc_khz;
                b3.fast_tick_on = true;
                unsafe { nv_rs_runtime_set_fast_tick(io.aperture.guard.pci_token(), true) };
            }
        }
        io.note(0x4c47_01b3, self.peak.clocks.gpc_khz);
        Ok(())
    }

    fn has_pending_rollback(&self) -> bool {
        !self.raised && (self.clock_changed || self.voltage_changed)
    }

    #[inline(never)]
    fn retry_rollback(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
    ) -> Result<(), NvStatus> {
        if transport.has_failed() || self.rollback_retries == LIVE_ROLLBACK_RETRIES {
            return Err(INVALID_STATE);
        }
        self.rollback_retries += 1;
        io.note(0x4c47_01bd, u32::from(self.rollback_retries));
        self.restore(io, transport)
    }

    #[inline(never)]
    fn restore(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
    ) -> Result<(), NvStatus> {
        if self.gp102 { return self.restore_gp102(io, transport); }
        if !self.voltage_changed && !self.clock_changed {
            return Ok(());
        }
        self.raised = false;
        if transport.has_failed() {
            io.note(0x4c47_01be, INVALID_STATE.0);
            return Err(INVALID_STATE);
        }
        let packet: &mut [u8; gp107_clock_transition::REQUEST_BYTES] = self
            .packet
            .bytes_mut()
            .try_into()
            .map_err(|_| INVALID_STATE)?;
        let fll_needed_restore = self.clock_changed;
        if fll_needed_restore {
            if !self.fll_restore_accepted {
                BoardGroups::request_fll(io, transport, self.baseline, false, packet)?;
                self.fll_restore_accepted = true;
            }
            BoardGroups::verify_fll(io, self.fll.bytes(), self.baseline.clocks, self.gp102)
                .inspect_err(|status| io.note(0x4c47_01b9, status.0))?;
            self.clock_changed = false;
            self.fll_restore_accepted = false;
            io.note(0x4c47_01ae, 1);
        }
        if self.voltage_changed {
            // A previous restore attempt may have reached the FLL baseline
            // before failing to lower the rail. Verify it is still there.
            if !fll_needed_restore {
                BoardGroups::verify_fll(io, self.fll.bytes(), self.baseline.clocks, self.gp102)
                    .inspect_err(|status| io.note(0x4c47_01b9, status.0))?;
            }
            let target = self.baseline.rail.target_uv;
            let duty = self.vid.expected_duty(target)?;
            if !self.voltage_restore_accepted {
                BoardGroups::set_logic_voltage(io, transport, self.baseline.rail, packet, false)
                    .inspect_err(|status| io.note(0x4c47_01ba, status.0))?;
                self.voltage_restore_accepted = true;
            }
            BoardGroups::verify_voltage(io, transport, &self.vid, duty, target)
                .inspect_err(|status| io.note(0x4c47_01bb, status.0))?;
            self.voltage_changed = false;
            self.voltage_restore_accepted = false;
            io.note(0x4c47_01a8, duty);
        }
        self.rollback_retries = 0;
        Ok(())
    }
}

impl ClockHardware {
    /// Final-stop restore to the pre-runtime hardware point (`initial`): lower FLL clocks and
    /// the logic rail back to what `apply_runtime_clock` observed before the P0 dance/raise,
    /// so the firmware baseline snapshot verifies again even when the card started in P8.
    #[inline(never)]
    fn restore_initial(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
    ) -> Result<(), NvStatus> {
        unsafe { nv_rs_runtime_set_fast_tick(io.aperture.guard.pci_token(), false) };
        self.thermal_guard.reset_context();
        if let Some(b3) = self.boost3.as_mut() {
            b3.gov.reset();
            b3.fast_tick_on = false;
            b3.inject_transition_56 = false;
        }
        if self.mclk_restore_failed {
            return Err(INVALID_STATE);
        }
        if transport.has_failed() {
            io.note(0x4c47_01be, INVALID_STATE.0);
            return Err(INVALID_STATE);
        }
        let initial = self.initial;
        let fll = self.fll.bytes();
        let vid = &self.vid;
        let (_, actual_uv) = BoardGroups::read_vid(io, vid)?;
        let clocks = BoardGroups::read_fll_requests(io, fll, self.gp102)?;
        if clocks == initial.clocks && actual_uv == initial.rail.target_uv {
            self.current = initial;
            self.raised = false;
            self.clock_changed = false;
            self.voltage_changed = false;
            self.p40_static_boost_active = false;
            return Ok(());
        }
        let packet: &mut [u8; gp107_clock_transition::REQUEST_BYTES] =
            self.packet.bytes_mut().try_into().map_err(|_| INVALID_STATE)?;
        BoardGroups::set_fll_requests(io, transport, fll, initial, false, packet)?;
        io.note(0x4c47_01ae, 1);
        let duty = BoardGroups::set_verified_voltage(
            io,
            transport,
            vid,
            initial.rail,
            packet,
            self.gp102,
        )?;
        io.note(0x4c47_01a8, duty);
        self.current = initial;
        self.raised = false;
        self.clock_changed = false;
        self.voltage_changed = false;
        self.p40_static_boost_active = false;
        Ok(())
    }

    fn restore_gp102(&mut self, io: &mut PmuIo<'_, '_>, transport: &mut pmu_fbq::Transport) -> Result<(), NvStatus> {
        unsafe { nv_rs_runtime_set_fast_tick(io.aperture.guard.pci_token(), false) };
        self.thermal_guard.reset_context();
        if let Some(b3) = self.boost3.as_mut() {
            b3.gov.reset();
            b3.fast_tick_on = false;
            b3.inject_transition_56 = false;
        }
        let transport_failed = transport.has_failed();
        let mclk_p0_active = self.mclk_p0_active;
        let fll = self.fll.bytes();
        let vid = &self.vid;
        let baseline = self.baseline;
        let active_subp0 = self.mclk_active_subp0;
        let seq_buf = self.seq_buf.as_mut().ok_or(INVALID_STATE)?;
        let packet_buf = &mut self.packet;
        let mclk_active_flag = &mut self.mclk_p0_active;
        let pci = io.aperture.guard.pci_token();
        let mut ctx = (io, transport, seq_buf, packet_buf, mclk_active_flag);
        let res = gp10x_mclk_p0::restore_mclk_clock_and_voltage(
            &mut ctx,
            transport_failed,
            gp10x_mclk_p0::RestoreFlags {
                mclk_restore_failed: &mut self.mclk_restore_failed,
                mclk_p0_active,
                clock_changed: &mut self.clock_changed,
                voltage_changed: &mut self.voltage_changed,
                raised: &mut self.raised,
            },
            |(io, transport, seq_buf, _, mclk_active_flag)| {
                Self::restore_mclk_p8_inner(io, transport, seq_buf, active_subp0, mclk_active_flag)
            },
            |(io, transport, _, packet_buf, _)| {
                let packet: &mut [u8; gp107_clock_transition::REQUEST_BYTES] =
                    packet_buf.bytes_mut().try_into().map_err(|_| INVALID_STATE)?;
                BoardGroups::set_fll_requests(io, transport, fll, baseline, false, packet)?;
                io.note(0x4c47_01ae, 1);
                Ok(())
            },
            |(io, transport, _, packet_buf, _)| {
                let packet: &mut [u8; gp107_clock_transition::REQUEST_BYTES] =
                    packet_buf.bytes_mut().try_into().map_err(|_| INVALID_STATE)?;
                let duty = BoardGroups::set_verified_voltage(io, transport, vid, baseline.rail, packet, true)?;
                io.note(0x4c47_01a8, duty);
                Ok(())
            },
        );
        if res.is_ok() {
            let (io_ref, transport_ref, _, _, _) = ctx;
            self.current = self.baseline;
            self.p40_static_boost_active = false;
            if let Some(p) = self.p40_power.as_mut() {
                if p.phase == 1 {
                    let cfg = p.cfg;
                    let idle_mw = if !transport_ref.has_failed() {
                        Self::query_p40_pmu_i2c(io_ref, transport_ref, cfg, false).unwrap_or(0)
                    } else {
                        0
                    };
                    crate::rmapi_node::gp10x_publish_power_volt(
                        pci,
                        baseline.rail.target_uv,
                        idle_mw,
                        cfg.rated_power_mw,
                        Some(baseline.clocks.gpc_khz / 2000),
                    );
                }
            }
            if let Some(b3) = self.boost3.as_mut() {
                let idle_mw = if !transport_ref.has_failed() {
                    Session::query_pmgr_power_mw(
                        io_ref,
                        transport_ref,
                        b3.cfg.ina3221,
                        &mut b3.pmgr_status,
                        gp10x_boost3::Boost3InjectFault::Off,
                        None,
                    )
                    .ok()
                    .flatten()
                    .unwrap_or(0)
                } else {
                    0
                };
                crate::rmapi_node::gp10x_publish_power_volt(
                    pci,
                    self.baseline.rail.target_uv,
                    idle_mw,
                    b3.cfg.rated_power_mw,
                    Some(self.baseline.clocks.gpc_khz / 2000),
                );
            }
        }
        res
    }

    fn boost3_fast_tick(&self) -> bool {
        self.boost3.as_ref().is_some_and(|b3| b3.fast_tick_on)
    }

    fn boost3_above_rated(&self) -> bool {
        let rated_khz = self
            .boost3
            .as_ref()
            .map_or(self.peak.clocks.gpc_khz, |b3| b3.rated_point.clocks.gpc_khz);
        self.raised && self.current.clocks.gpc_khz > rated_khz
    }

    #[inline(never)]
    fn transition_operating_point(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        target: OperatingPoint,
    ) -> Result<(), NvStatus> {
        if target.rail.target_uv > gp10x_boost3::MAX_BOOST3_VOLTAGE_UV
            || target.clocks.gpc_khz > u32::from(gp10x_boost3::MAX_BOOST3_GPC2_MHZ) * 1000
        {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let cur = self.current;
        if target == cur {
            return Ok(());
        }
        let packet: &mut [u8; gp107_clock_transition::REQUEST_BYTES] =
            self.packet.bytes_mut().try_into().map_err(|_| INVALID_STATE)?;
        if target.rail.target_uv > cur.rail.target_uv {
            // Raising: voltage first, then clocks (ascending).
            let _ = BoardGroups::set_verified_voltage(io, transport, &self.vid, target.rail, packet, true)?;
            BoardGroups::set_fll_requests(io, transport, self.fll.bytes(), target, true, packet)?;
        } else if target.rail.target_uv < cur.rail.target_uv {
            // Lowering: clocks first (descending), then voltage.
            BoardGroups::set_fll_requests(io, transport, self.fll.bytes(), target, false, packet)?;
            let _ = BoardGroups::set_verified_voltage(io, transport, &self.vid, target.rail, packet, true)?;
        } else {
            let ascending = target.clocks.gpc_khz >= cur.clocks.gpc_khz;
            BoardGroups::set_fll_requests(io, transport, self.fll.bytes(), target, ascending, packet)?;
        }
        self.current = target;
        Ok(())
    }

    #[inline(never)]
    fn emit_boost3_transition(
        &mut self,
        io: &PmuIo<'_, '_>,
        point: OperatingPoint,
        power_mw: Option<u32>,
        force_note: bool,
    ) {
        let rated_power_mw = if let Some(b3) = self.boost3.as_mut() {
            if force_note || point.clocks.gpc_khz != b3.last_logged_khz {
                b3.last_logged_khz = point.clocks.gpc_khz;
                io.note(0x4c47_0268, point.clocks.gpc_khz);
                io.note(0x4c47_0269, point.rail.target_uv);
                io.note(0x4c47_026a, power_mw.unwrap_or(0));
            }
            b3.cfg.rated_power_mw
        } else {
            0
        };
        crate::rmapi_node::gp10x_publish_power_volt(
            io.aperture.guard.pci_token(),
            point.rail.target_uv,
            power_mw.unwrap_or(0),
            rated_power_mw,
            Some(point.clocks.gpc_khz / 2000),
        );
    }

    #[inline(never)]
    fn fail_closed_step_down(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        rated: OperatingPoint,
        power_mw: Option<u32>,
    ) {
        let pci = io.aperture.guard.pci_token();
        let rated_power_mw = self.boost3.as_ref().map_or(0, |b3| b3.cfg.rated_power_mw);
        if !self.raised {
            if let Some(b3) = self.boost3.as_mut() {
                b3.inject_transition_56 = false;
            }
            crate::rmapi_node::gp10x_publish_power_volt(
                pci,
                self.current.rail.target_uv,
                power_mw.unwrap_or(0),
                rated_power_mw,
                None,
            );
            return;
        }
        let mut current = self.current;
        let mut ctx = (self, io, transport);
        let outcome = gp10x_boost3::execute_fail_closed_step_down(
            &mut ctx,
            &mut current,
            rated,
            |(_, _, transport)| transport.has_failed(),
            |(hw, io, transport), target| {
                let inject_56 = hw.boost3.as_mut().is_some_and(|b3| {
                    let armed = b3.inject_transition_56;
                    b3.inject_transition_56 = false;
                    armed
                });
                if inject_56 {
                    io.note(0x4c47_026c, (1u32 << 24) | (0xfeu32 << 16) | NvStatus::NOT_SUPPORTED.0);
                    return Err(NvStatus::NOT_SUPPORTED);
                }
                hw.transition_operating_point(io, transport, target)
            },
            |(hw, io, transport), clocks_at_cur_rail| {
                let packet: &mut [u8; gp107_clock_transition::REQUEST_BYTES] =
                    hw.packet.bytes_mut().try_into().map_err(|_| INVALID_STATE)?;
                BoardGroups::set_fll_requests(io, transport, hw.fll.bytes(), clocks_at_cur_rail, false, packet)
            },
            |(hw, io, transport), rated_rail| {
                let packet: &mut [u8; gp107_clock_transition::REQUEST_BYTES] =
                    hw.packet.bytes_mut().try_into().map_err(|_| INVALID_STATE)?;
                BoardGroups::set_verified_voltage(io, transport, &hw.vid, rated_rail, packet, true).map(|_| ())
            },
            |(hw, io, transport)| hw.restore(io, transport),
        );
        let (hw, io, transport) = ctx;
        if let Some(b3) = hw.boost3.as_mut() {
            b3.inject_transition_56 = false;
        }
        match outcome {
            gp10x_boost3::FailClosedOutcome::AlreadyAtRated => {
                crate::rmapi_node::gp10x_publish_power_volt(
                    pci,
                    hw.current.rail.target_uv,
                    power_mw.unwrap_or(0),
                    rated_power_mw,
                    Some(hw.current.clocks.gpc_khz / 2000),
                );
            }
            gp10x_boost3::FailClosedOutcome::SteppedToRated => {
                hw.current = current;
                hw.emit_boost3_transition(io, current, power_mw, true);
            }
            gp10x_boost3::FailClosedOutcome::SteppedToRatedTwoPhase(err) => {
                io.note(0x4c47_026f, err.0);
                io.note(0x4c47_026b, 6u32 << 16 | 1);
                hw.current = current;
                if let Some(b3) = hw.boost3.as_mut() {
                    b3.gov.record_transition_failure();
                    b3.fast_tick_on = false;
                }
                unsafe { nv_rs_runtime_set_fast_tick(pci, false) };
                hw.emit_boost3_transition(io, current, None, true);
            }
            gp10x_boost3::FailClosedOutcome::RestoredToBaseline(err) => {
                io.note(0x4c47_026f, err.0);
                io.note(0x4c47_026b, 6u32 << 16 | 2);
                if let Some(b3) = hw.boost3.as_mut() {
                    b3.gov.record_transition_failure();
                    b3.fast_tick_on = false;
                }
                unsafe { nv_rs_runtime_set_fast_tick(pci, false) };
            }
            gp10x_boost3::FailClosedOutcome::Failed { err, clocks_lowered } => {
                if clocks_lowered {
                    hw.current.clocks = current.clocks;
                }
                io.note(0x4c47_026f, err.0);
                if let Some(b3) = hw.boost3.as_mut() {
                    b3.gov.record_transition_failure();
                    b3.fast_tick_on = false;
                    if transport.has_failed() {
                        b3.faulted = true;
                    }
                }
                unsafe { nv_rs_runtime_set_fast_tick(pci, false) };
                let volt_uv = if transport.has_failed() {
                    0
                } else {
                    hw.current.rail.target_uv
                };
                let gpc_mhz = if transport.has_failed() {
                    Some(0)
                } else {
                    Some(hw.current.clocks.gpc_khz / 2000)
                };
                crate::rmapi_node::gp10x_publish_power_volt(
                    pci,
                    volt_uv,
                    0,
                    rated_power_mw,
                    gpc_mhz,
                );
            }
        }
    }

    #[inline(never)]
    fn step_down_boost3_to_rated(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
    ) {
        let rated = if let Some(b3) = self.boost3.as_mut() {
            b3.gov.reset();
            b3.rated_point
        } else {
            self.peak
        };
        if self.raised {
            self.fail_closed_step_down(io, transport, rated, None);
        }
    }

    #[inline(never)]
    fn refresh_boost3_curve(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        now: u64,
    ) -> Result<(), NvStatus> {
        let rom = self.rom.as_ref().ok_or(INVALID_STATE)?.bytes();
        let fll = self.fll.bytes();
        let initial_peak = self.peak;
        let Some(b3) = self.boost3.as_mut() else {
            return Ok(());
        };
        b3.last_refresh_ns = now;
        let vrel = match Session::query_vfe_vrel_uv(io, transport, &mut b3.vfe_get_buf) {
            Ok(Some(uv)) => uv,
            Ok(None) => return Err(INVALID_STATE),
            Err(err) => return Err(err),
        };
        b3.vrel_uv = vrel;
        BoardGroups::read_clock_curve_ex(io, transport, b3.vf_status.bytes_mut(), false)?;
        let b3: &mut Boost3State = b3;
        let vf_bytes = b3.vf_status.bytes();
        // Refresh rated_point from live temperature-compensated VF curve so warm step-downs
        // never request a stale cold-boot voltage below the live VF floor.
        if let Ok(live_rated) = gp107_clock_transition::boost_operating_point(rom, fll, vf_bytes) {
            if live_rated.clocks.gpc_khz <= initial_peak.clocks.gpc_khz
                && live_rated.rail.target_uv <= gp10x_boost3::MAX_BOOST3_VOLTAGE_UV
            {
                b3.rated_point = live_rated;
            }
        }
        let rated_point = b3.rated_point;
        let delta = b3.cfg.factory_delta_khz;
        let ladder = unsafe { &mut *b3.ladder.ptr.as_ptr().cast::<gp10x_boost3::Boost3Ladder>() };
        ladder
            .populate_from_curve(rom, fll, vf_bytes, rated_point, delta, vrel)
            .map(|_| ())
    }

    fn p40_put_u16(out: &mut [u8; 0x20], off: usize, v: u16) {
        let [lo, hi] = v.to_le_bytes();
        out[off] = core::hint::black_box(lo);
        out[off + 1] = core::hint::black_box(hi);
    }

    fn p40_put_u32(out: &mut [u8; 0x20], off: usize, v: u32) {
        let [a, b, c, d] = v.to_le_bytes();
        out[off] = core::hint::black_box(a);
        out[off + 1] = core::hint::black_box(b);
        out[off + 2] = core::hint::black_box(c);
        out[off + 3] = core::hint::black_box(d);
    }

    fn p40_pmu_i2c_read_reg16(
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        port: u32,
        addr_7bit: u8,
        reg: u8,
    ) -> Result<u16, NvStatus> {
        use pmu_fbq::{Io, Queue};
        const UNIT_I2C: u8 = 0x01;
        const FUNC_I2C_RX_QUEUE: u8 = 0x01;
        const SURFACE_I2C_OFFSET: u32 = 0x1_b8f0;
        let mut req = [0u8; 0x20];
        req[1] = UNIT_I2C;
        req[2] = FUNC_I2C_RX_QUEUE;
        Self::p40_put_u16(&mut req, 0x10, u16::from(addr_7bit) << 1);
        Self::p40_put_u16(&mut req, 0x12, 2);
        // RX flags: base 0x0f | index length 1 (<<5) | HW flavor 0x100 |
        // 100 kHz (0x600) | port << 12.
        Self::p40_put_u32(&mut req, 0x14, 0x720 | 0x0f | ((port & 0x1f) << 12));
        req[0x18] = reg;
        let status = transport.execute_with_scratch(io, Queue::Low, &mut req, 4)?;
        if status != NvStatus::OK {
            return Err(status);
        }
        let mut raw = [0u8; 4];
        io.surface_read(SURFACE_I2C_OFFSET, &mut raw)?;
        Ok(u16::from_be_bytes([raw[0], raw[1]]))
    }

    fn query_p40_pmu_i2c(
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        cfg: gp10x_boost3::P40PowerConfig,
        log: bool,
    ) -> Result<u32, NvStatus> {
        let port = cfg.ina3221.port;
        let addr = cfg.ina3221.addr_7bit;
        let mut read = |io: &mut PmuIo<'_, '_>, reg: u8| {
            Self::p40_pmu_i2c_read_reg16(io, transport, port, addr, reg)
        };
        let mfg = read(io, pmgr_i2c::INA3221_REG_MFG_ID)?;
        let die = read(io, pmgr_i2c::INA3221_REG_DIE_ID)?;
        if log {
            io.note(0x4c47_02b3, (u32::from(mfg) << 16) | u32::from(die));
        }
        if mfg != pmgr_i2c::INA3221_MFG_ID_TI || die != pmgr_i2c::INA3221_DIE_ID_3221 {
            return Err(INVALID_STATE);
        }
        let pairs = [
            (pmgr_i2c::INA3221_REG_CH1_SHUNT, pmgr_i2c::INA3221_REG_CH1_BUS),
            (pmgr_i2c::INA3221_REG_CH2_SHUNT, pmgr_i2c::INA3221_REG_CH2_BUS),
            (pmgr_i2c::INA3221_REG_CH3_SHUNT, pmgr_i2c::INA3221_REG_CH3_BUS),
        ];
        let mut total = 0u32;
        let mut active = false;
        for (ch, &(shunt_reg, bus_reg)) in pairs.iter().enumerate() {
            let mohm = cfg.ina3221.shunt_mohm[ch];
            if mohm == 0 {
                continue;
            }
            active = true;
            let shunt = read(io, shunt_reg)?;
            let bus = read(io, bus_reg)?;
            let bus_mv = u64::from(bus >> 3) * 8;
            if !(9_000..=15_000).contains(&bus_mv) {
                return Err(INVALID_STATE);
            }
            total = total.saturating_add(pmgr_i2c::ina3221_channel_mw(shunt, bus, mohm));
        }
        if !active || !(5_000..=500_000).contains(&total) {
            return Err(INVALID_STATE);
        }
        if log {
            io.note(0x4c47_02b1, total);
        }
        Ok(total)
    }

    fn service_p40_power(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
    ) {
        if self.mclk_restore_failed || transport.has_failed() {
            return;
        }
        let current = self.current;
        let p0_ready = self.p40_mclk_held || self.mclk_p0_active;
        let now = io.clock.monotonic_ns();
        let Some(p) = self.p40_power.as_mut() else {
            return;
        };
        if p.phase == 2 {
            return;
        }
        if p.phase == 0 {
            if !p0_ready {
                return;
            }
            let cfg = p.cfg;
            match Self::query_p40_pmu_i2c(io, transport, cfg, true) {
                Ok(mw) => {
                    p.phase = 1;
                    p.last_poll_ns = now;
                    let pci = io.aperture.guard.pci_token();
                    crate::rmapi_node::gp10x_publish_power_volt(
                        pci,
                        current.rail.target_uv,
                        mw,
                        cfg.rated_power_mw,
                        Some(current.clocks.gpc_khz / 2000),
                    );
                }
                Err(err) => {
                    p.phase = 2;
                    io.note(0x4c47_02b0, 0x8000_0000 | err.0);
                }
            }
            return;
        }
        if p.last_poll_ns != 0
            && now.wrapping_sub(p.last_poll_ns) < gp10x_boost3::BOOST3_CURVE_REFRESH_NS
        {
            return;
        }
        p.last_poll_ns = now;
        let cfg = p.cfg;
        let mw = Self::query_p40_pmu_i2c(io, transport, cfg, false).unwrap_or(0);
        if transport.has_failed() {
            p.phase = 2;
            return;
        }
        let pci = io.aperture.guard.pci_token();
        crate::rmapi_node::gp10x_publish_power_volt(
            pci,
            current.rail.target_uv,
            mw,
            cfg.rated_power_mw,
            Some(current.clocks.gpc_khz / 2000),
        );
    }

    #[inline(never)]
    fn service_boost3(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
    ) {
        if self.mclk_restore_failed || self.thermal_guard.is_latched() || transport.has_failed() {
            return;
        }
        let Some((cfg, last_step_ns, last_refresh_ns, faulted, latched, rated, consec_failures)) =
            self.boost3.as_ref().map(|b3| {
                (
                    b3.cfg,
                    b3.last_step_ns,
                    b3.last_refresh_ns,
                    b3.faulted,
                    b3.gov.is_latched(),
                    b3.rated_point,
                    b3.gov.consecutive_failures(),
                )
            })
        else {
            return;
        };
        if faulted {
            return;
        }
        let pci = io.aperture.guard.pci_token();
        let now = io.clock.monotonic_ns();
        if !self.raised {
            // Keep hwmon power1_average live at 1 Hz while idle; publish 0 (-ENODATA) on failure.
            if last_step_ns != 0
                && now.wrapping_sub(last_step_ns) < gp10x_boost3::BOOST3_CURVE_REFRESH_NS
            {
                return;
            }
            if let Some(b3) = self.boost3.as_mut() {
                b3.last_step_ns = now;
                let mw = Session::query_pmgr_power_mw(
                    io,
                    transport,
                    cfg.ina3221,
                    &mut b3.pmgr_status,
                    gp10x_boost3::Boost3InjectFault::Off,
                    None,
                )
                .ok()
                .flatten()
                .unwrap_or(0);
                crate::rmapi_node::gp10x_publish_power_volt(
                    pci,
                    self.baseline.rail.target_uv,
                    mw,
                    cfg.rated_power_mw,
                    None,
                );
            }
            return;
        }
        if latched {
            // Context is latched at rated after repeated failures; ensure clocks are never boosted.
            if self.current.clocks.gpc_khz > rated.clocks.gpc_khz
                || self.current.rail.target_uv > rated.rail.target_uv
            {
                self.fail_closed_step_down(io, transport, rated, None);
            }
            return;
        }
        if last_step_ns != 0
            && now.wrapping_sub(last_step_ns) < gp10x_boost3::BOOST3_TICK_INTERVAL_NS
        {
            return;
        }
        if let Some(b3) = self.boost3.as_mut() {
            b3.last_step_ns = now;
        }

        let inject_target = crate::adapter_start::effective_gp10x_boost3_inject(pci);
        let above_rated = gp10x_boost3::is_above_rated(self.current, rated);
        let inject_mode = if let Some(b3) = self.boost3.as_mut() {
            gp10x_boost3::select_and_consume_inject(
                inject_target,
                above_rated,
                consec_failures,
                &mut b3.consumed_inject_map_gen,
                |expected| unsafe { nv_rs_gp10x_boost3_consume_inject_fault(expected) },
            )
        } else {
            gp10x_boost3::Boost3InjectFault::Off
        };

        if inject_mode == gp10x_boost3::Boost3InjectFault::TransitionNotSupportedOnce {
            io.note(0x4c47_026f, NvStatus::NOT_SUPPORTED.0);
            if let Some(b3) = self.boost3.as_mut() {
                b3.gov.record_transition_failure();
                b3.fast_tick_on = false;
            }
            unsafe { nv_rs_runtime_set_fast_tick(pci, false) };
            self.fail_closed_step_down(io, transport, rated, None);
            return;
        }

        let temp_c = io
            .register(gp10x_mclk_p0::GP100_THERM_SENSOR_REG)
            .ok()
            .and_then(gp10x_mclk_p0::decode_gp100_temp_c);
        let mut fault = if temp_c.is_none() {
            gp10x_boost3::Boost3FaultKind::TempUnavailable
        } else {
            gp10x_boost3::Boost3FaultKind::None
        };
        let power_mw = if let Some(b3) = self.boost3.as_mut() {
            let b3: &mut Boost3State = b3;
            match Session::query_pmgr_power_mw(
                io,
                transport,
                cfg.ina3221,
                &mut b3.pmgr_status,
                inject_mode,
                Some(&mut b3.inject_transition_56),
            ) {
                Ok(Some(mw)) => Some(mw),
                Ok(None) => {
                    fault = gp10x_boost3::Boost3FaultKind::PowerImplausible;
                    None
                }
                Err(_) => {
                    fault = gp10x_boost3::Boost3FaultKind::PowerRpcError;
                    None
                }
            }
        } else {
            None
        };
        if transport.has_failed() {
            if let Some(b3) = self.boost3.as_mut() {
                b3.faulted = true;
                b3.fast_tick_on = false;
            }
            unsafe { nv_rs_runtime_set_fast_tick(pci, false) };
            crate::rmapi_node::gp10x_publish_power_volt(pci, 0, 0, cfg.rated_power_mw, Some(0));
            io.note(0x4c47_026f, INVALID_STATE.0);
            return;
        }

        if fault == gp10x_boost3::Boost3FaultKind::None
            && now.wrapping_sub(last_refresh_ns) >= gp10x_boost3::BOOST3_CURVE_REFRESH_NS
        {
            if self.refresh_boost3_curve(io, transport, now).is_err() {
                fault = gp10x_boost3::Boost3FaultKind::CurveRefreshError;
            }
            if transport.has_failed() {
                if let Some(b3) = self.boost3.as_mut() {
                    b3.faulted = true;
                    b3.fast_tick_on = false;
                }
                unsafe { nv_rs_runtime_set_fast_tick(pci, false) };
                crate::rmapi_node::gp10x_publish_power_volt(pci, 0, 0, cfg.rated_power_mw, Some(0));
                io.note(0x4c47_026f, INVALID_STATE.0);
                return;
            }
        }

        let (outcome, target, live_rated, consec, sess) = {
            let Some(b3) = self.boost3.as_mut() else {
                return;
            };
            let len = b3.ladder().len();
            let cap_idx = b3.ladder().cap_index_for_voltage(b3.vrel_uv);
            let outcome = b3.gov.step_checked(
                temp_c,
                power_mw,
                fault,
                len,
                cap_idx,
                cfg.rated_power_mw,
                cfg.thermal_target_c,
                self.thermal_guard.p0_denied(),
            );
            let target = b3.ladder().get(outcome.target_idx).unwrap_or(b3.rated_point);
            (
                outcome,
                target,
                b3.rated_point,
                b3.gov.consecutive_failures(),
                b3.gov.session_failures(),
            )
        };

        if outcome.fail_closed {
            io.note(0x4c47_026b, ((fault as u32) << 16) | (consec & 0xffff));
            if outcome.newly_latched {
                io.note(0x4c47_026b, (5u32 << 16) | (sess & 0xffff));
                if let Some(b3) = self.boost3.as_mut() {
                    b3.fast_tick_on = false;
                }
                unsafe { nv_rs_runtime_set_fast_tick(pci, false) };
            }
            self.fail_closed_step_down(io, transport, live_rated, power_mw);
            return;
        }

        if outcome.recovered {
            io.note(0x4c47_026b, (7u32 << 16) | (sess & 0xffff));
        }

        crate::rmapi_node::gp10x_publish_power_volt(
            pci,
            self.current.rail.target_uv,
            power_mw.unwrap_or(0),
            cfg.rated_power_mw,
            None,
        );

        if target != self.current {
            if let Err(err) = self.transition_operating_point(io, transport, target) {
                io.note(0x4c47_026f, err.0);
                if let Some(b3) = self.boost3.as_mut() {
                    b3.gov.record_transition_failure();
                    b3.fast_tick_on = false;
                }
                unsafe { nv_rs_runtime_set_fast_tick(pci, false) };
                self.fail_closed_step_down(io, transport, live_rated, None);
                return;
            }
            self.emit_boost3_transition(io, target, power_mw, false);
        }
    }
}

impl ClockHardware {
    /// Teardown with `mclk_restore_failed` latched; see `gp10x_mclk_p0::teardown_last_resort`.
    ///
    /// The P0 -> P8 scripts are replayed only when DRAM was left at P0 by a failure that
    /// predates this teardown: `restore()` has just run them if the latch is new, and a
    /// latch without `mclk_p0_active` means SEQ2 never completed, a state SEQ3 was never
    /// observed from. In every case the rail moves only on a positive P8 readback.
    #[inline(never)]
    fn teardown_last_resort(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        latched_before: bool,
    ) -> gp10x_mclk_p0::TeardownOutcome {
        let transport_failed = transport.has_failed();
        let retry_mclk = latched_before && self.mclk_p0_active;
        let fll = self.fll.bytes();
        let vid = &self.vid;
        let baseline = self.baseline;
        let active_subp0 = self.mclk_active_subp0;
        let Some(seq_buf) = self.seq_buf.as_mut() else { return gp10x_mclk_p0::TeardownOutcome::MclkRestoreFailed(INVALID_STATE); };
        let packet_buf = &mut self.packet;
        let mclk_active_flag = &mut self.mclk_p0_active;
        let mut ctx = (io, transport, seq_buf, packet_buf, mclk_active_flag);
        gp10x_mclk_p0::teardown_last_resort(
            &mut ctx,
            gp10x_mclk_p0::TeardownFlags {
                transport_failed,
                retry_mclk,
                clock_changed: &mut self.clock_changed,
                voltage_changed: &mut self.voltage_changed,
            },
            |(io, transport, seq_buf, _, mclk_active_flag)| {
                Self::restore_mclk_p8_inner(io, transport, seq_buf, active_subp0, mclk_active_flag)
            },
            |(io, _, _, _, _)| {
                let (Ok(mux_f0), Ok(ref_coeff), Ok(ref_sdm)) = (
                    io.register(0x0013_73f0),
                    io.register(0x0013_2024),
                    io.register(0x0013_2034),
                ) else {
                    return false;
                };
                io.note(0x4c47_01f1, mux_f0);
                io.note(0x4c47_01f2, ref_coeff);
                gp10x_mclk_p0::mclk_reads_p8(mux_f0, ref_coeff, ref_sdm)
            },
            |(io, transport, _, packet_buf, _)| {
                let packet: &mut [u8; gp107_clock_transition::REQUEST_BYTES] =
                    packet_buf.bytes_mut().try_into().map_err(|_| INVALID_STATE)?;
                BoardGroups::set_fll_requests(io, transport, fll, baseline, false, packet)?;
                io.note(0x4c47_01ae, 1);
                Ok(())
            },
            |(io, transport, _, packet_buf, _)| {
                let packet: &mut [u8; gp107_clock_transition::REQUEST_BYTES] =
                    packet_buf.bytes_mut().try_into().map_err(|_| INVALID_STATE)?;
                let duty = BoardGroups::set_verified_voltage(io, transport, vid, baseline.rail, packet, true)?;
                io.note(0x4c47_01a8, duty);
                Ok(())
            },
        )
    }

    #[inline(never)]
    fn read_mclk_counter_khz(io: &mut PmuIo<'_, '_>) -> Result<u32, NvStatus> {
        // nvgpu gp106/clk_gp106.c@1ae0167:146-225 (dramdiv4_rec_clk1 * 4)
        const CFG: u32 = 0x0013_2128;
        const CNT: u32 = 0x0013_212c;
        let save = io.register(CFG)?;
        let raw: Result<u32, NvStatus> = (|| {
            io.write_register(CFG, 0x0100_0000)?;
            let _ = io.register(CFG)?;
            for _ in 0..50 {
                unsafe { nv_rs_os_busy_us(20) };
                if io.register(CNT)? == 0 {
                    break;
                }
            }
            io.write_register(CFG, 0x3011_6978)?;
            let _ = io.register(CFG)?;
            unsafe { nv_rs_os_busy_us(1200) };
            io.register(CNT)
        })();
        // The saved configuration goes back on every exit, a failed sample included.
        let _ = io.write_register(CFG, 0x0100_0000);
        let _ = io.register(CFG);
        let _ = io.write_register(CFG, save);
        let _ = io.register(CFG);
        Ok(raw?.saturating_mul(4))
    }

    /// Diagnostic only: a snapshot that cannot be read is noted and never fails, aborts
    /// or latches the MCLK transition it describes. It is not read-only: the frequency
    /// sample arms the `0x132128` counter and puts its configuration back.
    #[inline(never)]
    fn log_mclk_snapshot(io: &mut PmuIo<'_, '_>, tag: u32) {
        io.note(0x4c47_01d0, tag);
        if let Err(err) = Self::read_mclk_snapshot(io) {
            io.note(0x4c47_01ee, err.0);
        }
    }

    #[inline(never)]
    fn read_mclk_snapshot(io: &mut PmuIo<'_, '_>) -> Result<(), NvStatus> {
        let cnt = Self::read_mclk_counter_khz(io)?;
        io.note(0x4c47_01d1, cnt);
        let r24 = io.register(0x0013_2024)?;
        let r00 = io.register(0x0013_2000)?;
        let r04 = io.register(0x0013_2004)?;
        let f0 = io.register(0x0013_73f0)?;
        let f4 = io.register(0x0013_73f4)?;
        let r90 = io.register(0x0013_7390)?;
        let d638 = io.register(0x0000_d638)?;
        io.note(0x4c47_01d2, r24);
        io.note(0x4c47_01d4, r00);
        io.note(0x4c47_01d5, r04);
        io.note(0x4c47_01d6, (f0 & 0xffff) | ((f4 & 0xffff) << 16));
        io.note(0x4c47_01d7, r90);
        io.note(0x4c47_01d8, d638);
        let mut st_pack = 0u32;
        for fbp in 0..gp10x_mclk_p0::FBP_COUNT {
            let st = io.register(0x0090_0974 + (fbp as u32) * gp10x_mclk_p0::FBP_STRIDE)?;
            st_pack |= (st & 0xf) << (fbp * 4);
        }
        io.note(0x4c47_01ea, st_pack);
        Ok(())
    }

    #[inline(never)]
    fn log_mclk_restore_fault(io: &mut PmuIo<'_, '_>) {
        io.note(0x4c47_01e0, 0xdead);
        for &(note, reg) in &MCLK_RESTORE_FAULT_REGISTERS {
            if let Ok(v) = io.register(reg) {
                io.note(note, v);
            }
        }
        let mut st_pack = 0u32;
        for fbp in 0..gp10x_mclk_p0::FBP_COUNT {
            if let Ok(st) = io.register(0x0090_0974 + (fbp as u32) * gp10x_mclk_p0::FBP_STRIDE) {
                st_pack |= (st & 0xf) << (fbp * 4);
            }
        }
        io.note(0x4c47_01ea, st_pack);
    }

    /// Scope guard of the MCLK switch: reads only. The decision itself is
    /// `gp10x_mclk_p0::gp102_strap0_scope`, which host tests cover.
    #[inline(never)]
    /// Board profile and `active_subp0` for this card, or `NOT_SUPPORTED` when no profile admits it.
    fn verify_gp102_strap0(
        io: &mut PmuIo<'_, '_>,
    ) -> Result<(gp10x_mclk_p0::MclkBoard, u8), NvStatus> {
        let probe = gp10x_mclk_p0::ScopeProbe {
            boot0: io.register(0x0000_0000)?,
            pci_id: io.register(gp10x_mclk_p0::PCI_CONFIG_MIRROR)?,
            strap: io.register(0x0010_1000)?,
            fbp_count: io.register(0x0002_2438)?,
            fuse_subp0: io.register(0x0002_1c00)?,
        };
        let Some((profile, active_subp0)) = gp10x_mclk_p0::mclk_admit(&probe) else {
            // The refused identity, so a log shows which term of the guard said no.
            io.note(0x4c47_01eb, probe.pci_id);
            io.note(0x4c47_01ec, (probe.boot0 >> 20) | ((probe.strap & 0x3c) << 14));
            io.note(0x4c47_01ed, probe.fuse_subp0);
            return Err(NvStatus::NOT_SUPPORTED);
        };
        io.note(0x4c47_01d3, u32::from(active_subp0) | ((probe.fuse_subp0 & 0xff) << 8));
        Ok((profile.board, active_subp0))
    }

    #[inline(never)]
    fn write_seq_words_in(
        seq_buf: &mut ImageBuffer,
        build: impl FnOnce(&mut [u32]) -> Option<usize>,
    ) -> Result<usize, NvStatus> {
        let bytes = seq_buf.bytes_mut();
        let words_cap = bytes.len() / 4;
        if !bytes.as_ptr().cast::<u32>().is_aligned() {
            return Err(INVALID_STATE);
        }
        // Safety: the pointer is aligned for u32 (checked above; ImageBuffer is a page-aligned
        // kernel allocation), `words_cap * 4` bytes lie inside the exclusively borrowed buffer,
        // and every bit pattern is a valid u32.
        let words = unsafe {
            core::slice::from_raw_parts_mut(bytes.as_mut_ptr().cast::<u32>(), words_cap)
        };
        build(words).ok_or(INVALID_STATE)
    }

    #[inline(never)]
    fn write_seq_words(
        &mut self,
        build: impl FnOnce(&mut [u32]) -> Option<usize>,
    ) -> Result<usize, NvStatus> {
        Self::write_seq_words_in(self.seq_buf.as_mut().ok_or(INVALID_STATE)?, build)
    }

    #[inline(never)]
    /// W115: replay one phase of the captured stock companion commands (units 0x03/0x0d/0x0e/
    /// 0x14/0x18 - everything in the trace whose request byte 0 is a form our transport runs;
    /// VOLT included). Each row reproduces its stock heap size exactly via len = heap - 0x14.
    /// Per-phase tallies and the PMU halt trace after each phase attribute any refusal.
    /// W126: write CLK tables (groups 3,4,6) + register via 0x0d/0x00.
    /// Called once before the dance. Uses FUNC0_REQ (.bss, zero at load).
    fn prepare_dance_tables(
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
    ) {
        use pmu_fbq::Io;
        if !unsafe { nv_rs_mclk_dance() } { return; }
        // (table bytes, surface offset, unit, group, request length)
        // W131: add the three VOLT (unit 0x0e) groups from our capture (W123e dumps).
        let tables: &[(&[u8], u32, u8, u8, usize)] = &[
            (include_bytes!("../src/gpu/clk39-table.bin"), 0x0007_9500, 0x0d, 0x03, 0x54),
            (include_bytes!("../src/gpu/clk40-table.bin"), 0x0007_ebc0, 0x0d, 0x04, 0x54),
            (include_bytes!("../src/gpu/clk44-table.bin"), 0x0007_cfa0, 0x0d, 0x06, 0xF4),
            (include_bytes!("../src/gpu/volt25-table.bin"), 0x001e_4b50, 0x0e, 0x13, 0x54),
            (include_bytes!("../src/gpu/volt26-table.bin"), 0x001e_5770, 0x0e, 0x12, 0x64),
            (include_bytes!("../src/gpu/volt27-table.bin"), 0x001e_5360, 0x0e, 0x14, 0x34),
        ];
        let req = unsafe { &mut *core::ptr::addr_of_mut!(FUNC0_REQ) };
        // W127f: dump DMEM registry + table metadata
        io.note(0x4c47_1100, transport.heap_free_bytes());
        // DMEM 0x2488: registry base (two u32 words)
        for (slot, addr) in [(0x4c47_1140u32, 0x2488u32), (0x1141, 0x248c), (0x1142, 0x2490), (0x1143, 0x2494), (0x1144, 0x2498)] {
            let _ = io.write_register(0x0010_a1c0, addr);
            let val = io.register(0x0010_a1c4).unwrap_or(0xffff_ffff);
            io.note(slot, val);
        }
        // DMEM 0x1320: table metadata (loaded into $r10 by 0x258b)
        for (slot, addr) in [(0x4c47_1150u32, 0x1320u32), (0x1151, 0x1324)] {
            let _ = io.write_register(0x0010_a1c0, addr);
            let val = io.register(0x0010_a1c4).unwrap_or(0xffff_ffff);
            io.note(slot, val);
        }
        for (idx, &(table, surf_off, unit, group, req_len)) in tables.iter().enumerate() {
            // W193: group 3 (VIN/clock table) is per-card calibration. `load_tables`
            // already uploaded the ROM/fuse-built table via gp107_clock_vin::serialize_group;
            // do not overwrite it with our card's captured clk39-table.bin.
            if unit == 0x0d && group == 0x03 {
                io.note(0x4c47_10f1, table.len() as u32 | (u32::from(group) << 24));
                continue;
            }
            for (chunk_off, chunk) in table.chunks(64).enumerate() {
                let byte_off = surf_off + chunk_off as u32 * 64;
                if io.surface_write(byte_off, chunk).is_err() {
                    io.note(0x4c47_10f0, byte_off | (u32::from(group) << 24));
                    break;
                }
            }
            io.note(0x4c47_10f1, table.len() as u32 | (u32::from(group) << 24));
            // W127g: read back first 16 bytes of written table for coherence check
            let mut rbuf = [0u8; 16];
            if io.surface_read(surf_off, &mut rbuf).is_ok() {
                for wi in 0..4 {
                    let off = wi * 4;
                    let w = u32::from_le_bytes([rbuf[off], rbuf[off+1], rbuf[off+2], rbuf[off+3]]);
                    io.note(0x4c47_1500 + idx as u32 * 4 + wi as u32, w);
                }
            }
            // .bss zeroed at module load: bytes 0-256 are already 0.
            // Only write the non-zero bytes with black_box to prevent memset.
            req[0] = core::hint::black_box(0x01u8); // W130: fire-and-forget, then drain reply
            req[1] = core::hint::black_box(unit);
            req[2] = core::hint::black_box(0x00u8);
            req[3] = core::hint::black_box(0x00u8);
            req[4] = core::hint::black_box(0x1bu8);
            req[0x10] = core::hint::black_box(group);
            // W127d: fire-and-forget with post-submit delay + halt check
            let res = transport.execute_on(io, pmu_fbq::Queue::High, &mut req[..req_len]);
            io.note(0x4c47_10f2 + idx as u32,
                res.as_ref().map_or_else(|e| 0x8000_0000 | e.0, |s| s.0));
            unsafe { nv_rs_os_busy_us(2000) };
            let halt = io.register(0x0010_a14c).unwrap_or(0xffff_ffff);
            io.note(0x4c47_1110 + idx as u32, halt);
            // W128 diagnostics (h4rm0n1c 8050693938): status/state of the PMU after each group load.
            let base = 0x4c47_1400 + idx as u32 * 8;
            let cpuctl = io.register(0x0010_a100).unwrap_or(0xffff_ffff);
            io.note(base, cpuctl);
            let jump_a148 = io.register(0x0010_a148).unwrap_or(0xffff_ffff);
            io.note(base + 1, jump_a148);
            io.note(base + 2, halt);
            // DMEM 0x13e8 / 0x13f4 through the DMEM window
            let _ = io.write_register(0x0010_a1c0, 0x13e8);
            let d13e8 = io.register(0x0010_a1c4).unwrap_or(0xffff_ffff);
            io.note(base + 3, d13e8);
            let _ = io.write_register(0x0010_a1c0, 0x13f4);
            let d13f4 = io.register(0x0010_a1c4).unwrap_or(0xffff_ffff);
            io.note(base + 4, d13f4);
            // Read back request bytes 4-7 from the last command element (PMU writes 0x10 there).
            let mut rb = [0u8; 8];
            let elem = transport.last_element_offset();
            if io.surface_read(elem + 0x14, &mut rb).is_ok() {
                let w0 = u32::from_le_bytes([rb[0], rb[1], rb[2], rb[3]]);
                let w1 = u32::from_le_bytes([rb[4], rb[5], rb[6], rb[7]]);
                io.note(base + 5, w0);
                io.note(base + 6, w1);
            }
            io.note(base + 7, (req_len as u32) | 0x14 << 16);
            let drained = transport.drain_messages(io);
            io.note(0x4c47_1460 + idx as u32, drained);
            if transport.has_failed() {
                io.note(0x4c47_10f9, idx as u32);
                break;
            }
        }
        // W137: stock boot's earlier unit 0x06 setup commands (h4rm0n1c 8058581124,
        // greg 8003197036 rows 11-12). 06/00 sets D[0x2490] from 0x3ff to 0x1f9
        // (words: w4=1, w5=0x10, w8=0x1f9, w9=0x1f4); stock sends it with byte0=0x02, so it is
        // normalized to the waiting form as with the other callback-form rows. 06/19 is an
        // all-zero 6-word payload.
        // W138: stock sends 06/00 with byte0=0x02 (callback form); submit in waiting form (0x00).
        const C0600: [u32; 10] = [0x0000_0600, 0x0000_001b, 0, 0, 0x0000_0001, 0x0000_0010, 0, 0, 0x0000_01f9, 0x0000_01f4];
        const C0619: [u32; 6] = [0x0019_0600, 0x0000_001b, 0, 0, 0, 0];
        if !transport.has_failed() {
            for (words, len, slot) in [
                (&C0600[..], 40usize, 0x4c47_15d0u32),
                (&C0619[..], 24usize, 0x4c47_15d2u32),
            ] {
                for i in 0..len {
                    let v = (words[i >> 2] >> ((i & 3) * 8)) as u8;
                    req[i] = core::hint::black_box(v);
                }
                let res = transport.execute_on(io, pmu_fbq::Queue::High, &mut req[..len]);
                io.note(slot, res.as_ref().map_or_else(|e| 0x8000_0000 | e.0, |s| s.0));
                unsafe { nv_rs_os_busy_us(2000) };
                let halt = io.register(0x0010_a14c).unwrap_or(0xffff_ffff);
                io.note(slot + 1, halt);
                let _ = transport.drain_messages(io);
            }
            for (slot, addr) in [(0x4c47_15d4u32, 0x2490u32), (0x4c47_15d5, 0x248cu32)] {
                let _ = io.write_register(0x0010_a1c0, addr);
                let val = io.register(0x0010_a1c4).unwrap_or(0xffff_ffff);
                io.note(slot, val);
            }
        }
        // W135: stock boot's power-engine registrations (h4rm0n1c 8058581124, text 8058581124).
        // Unit 0x06 function 0x13, 10-word request: word8 = feature mask, word9 = engine index.
        // Engine 0 = graphics (0x0124022c), engine 4 = memory system (0x000a44a3).
        const ENG0: [u32; 10] = [0x0013_0600, 0x0000_001b, 0, 0, 0, 0, 0, 0, 0x0124_022c, 0];
        const ENG4: [u32; 10] = [0x0013_0600, 0x0000_001b, 0, 0, 0, 0, 0, 0, 0x000a_44a3, 4];
        // W146: stock also sends 03/09 after each 06/13, then 06/01 and 06/20 (h4rm0n1c
        // 8064949251). 03/06 is not sent (its buffer address is allocated by stock's driver).
        // W149 (h4rm0n1c 8066386187): 03/06 sets the power-gating wait times; send each row
        // after the 06/13 of the same index and before its 03/09 (before 06/13 stops the PMU).
        const C0306A: [u32; 9] = [0x0006_0300, 0x0000_001b, 0, 0, 0x0000_0000, 0x0000_d2f0, 0x202f_bf00, 0, 0];
        const C0306B: [u32; 9] = [0x0006_0300, 0x0000_001b, 0, 0, 0x0000_0004, 0x0000_d2f0, 0x202f_bf00, 0, 0];
        const C0309A: [u32; 6] = [0x0009_0300, 0x0000_001b, 0, 0, 0x0124_022c, 0];
        const C0309B: [u32; 6] = [0x0009_0300, 0x0000_001b, 0, 0, 0x000a_04a3, 4];
        const C0601: [u32; 14] = [0x0001_0600, 0x0000_001b, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        const C0620: [u32; 7] = [0x0020_0600, 0x0000_001b, 0, 0, 0, 0, 0];
        if !transport.has_failed() {
            let steps: [(&[u32], usize, u32, u32); 8] = [
                (&ENG0[..], 40, 0x4c47_15c0, 0x4c47_15c2),
                (&C0306A[..], 36, 0x4c47_15b8, 0x4c47_15b9),
                (&C0309A[..], 24, 0x4c47_15b0, 0x4c47_15b1),
                (&ENG4[..], 40, 0x4c47_15c1, 0x4c47_15c3),
                (&C0306B[..], 36, 0x4c47_15ba, 0x4c47_15bb),
                (&C0309B[..], 24, 0x4c47_15b2, 0x4c47_15b3),
                (&C0601[..], 56, 0x4c47_15b4, 0x4c47_15b5),
                (&C0620[..], 28, 0x4c47_15b6, 0x4c47_15b7),
            ];
            for (words, len, slot, halt_slot) in steps {
                for i in 0..len {
                    let v = (words[i >> 2] >> ((i & 3) * 8)) as u8;
                    req[i] = core::hint::black_box(v);
                }
                let res = transport.execute_on(io, pmu_fbq::Queue::High, &mut req[..len]);
                io.note(slot, res.as_ref().map_or_else(|e| 0x8000_0000 | e.0, |s| s.0));
                unsafe { nv_rs_os_busy_us(2000) };
                let halt = io.register(0x0010_a14c).unwrap_or(0xffff_ffff);
                io.note(halt_slot, halt);
                let _ = transport.drain_messages(io);
            }
            for (slot, addr) in [(0x4c47_15c8u32, 0x248cu32), (0x4c47_15c9, 0x2490u32), (0x4c47_15ca, 0x2494u32)] {
                let _ = io.write_register(0x0010_a1c0, addr);
                let val = io.register(0x0010_a1c4).unwrap_or(0xffff_ffff);
                io.note(slot, val);
            }
        }
    }

    fn submit_dance_phase(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        lo: u8,
        hi: u8,
        tag: u32,
    ) {
        use pmu_fbq::Io;
        if !unsafe { nv_rs_mclk_dance() } {
            return;
        }
        if transport.has_failed() {
            // W115b: the replay is diagnostic - it must never cost us the SEQ trio.
            io.note(0x4c47_08f1, tag);
            return;
        }
        let mut tried = 0u32;
        let mut ok = 0u32;
        for row in gp10x_mclk_p0::P40_DANCE
            .iter()
            .filter(|r| r.stock_seq >= lo && r.stock_seq <= hi)
        {
            let len = usize::from(row.heap) - 0x14;
            if len > gp10x_mclk_p0::DANCE_MAX_REQ_BYTES {
                continue;
            }
            // The request travels through a .bss scratch (zero at load - no memset codegen).
            // Every row overwrites the first 32 bytes; the captured rows are all zero beyond
            // them, and the scratch is never written beyond 32, so the tail stays as loaded.
            // black_box keeps the byte loop out of LLVM's memcpy idiom.
            let scratch = unsafe { &mut *core::ptr::addr_of_mut!(P40_DANCE_SCRATCH) };
            let words = row.req;
            for i in 0..len {
                let v = if i < words.len() * 4 {
                    (words[i >> 2] >> ((i & 3) * 8)) as u8
                } else {
                    0u8
                };
                scratch[i] = core::hint::black_box(v);
            }
            // W134: stock callback-form rows (request byte 0 bits 0-1 = 2/3: units 0x13/0x11)
            // are refused by the transport; submit them in the waiting form (0x00) so the
            // same command reaches the PMU and its reply is consumed on the MSGQ.
            if scratch[0] & 3 >= 2 {
                io.note(0x4c47_1580 + u32::from(row.stock_seq), u32::from(scratch[0]));
                scratch[0] = core::hint::black_box(scratch[0] & !3u8);
            }
            let request = &mut scratch[..len];
            tried += 1;
            match transport.execute_on(io, pmu_fbq::Queue::High, &mut request[..len]) {
                Ok(status) if status == NvStatus::OK => ok += 1,
                other => {
                    io.note(
                        0x4c47_08c0 + u32::from(row.stock_seq),
                        other.map_or_else(|s| s.0, |s| s.0) | (u32::from(row.stock_seq) << 16),
                    );
                }
            }
        }
        io.note(tag, (ok << 8) | tried);
        let halt = io.register(0x0010_a14c).unwrap_or(0xffff_ffff);
        io.note(tag + 8, halt);
    }

    /// W146: submit one captured row again by stock sequence number (outside the phase
    /// filter); callback-form byte0 is normalized to the waiting form as in submit_dance_phase.
    #[inline(never)]
    fn submit_extra_row(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        seq: u8,
        slot: u32,
    ) {
        use pmu_fbq::Io;
        if !unsafe { nv_rs_mclk_dance() } {
            return;
        }
        if transport.has_failed() {
            return;
        }
        let Some(words) = gp10x_mclk_p0::p40_dance_row_words(seq) else {
            io.note(slot, 0xffff_fffe);
            return;
        };
        let len = (words.len() * 4).min(gp10x_mclk_p0::DANCE_MAX_REQ_BYTES);
        let scratch = unsafe { &mut *core::ptr::addr_of_mut!(P40_DANCE_SCRATCH) };
        for i in 0..len {
            let v = (words[i >> 2] >> ((i & 3) * 8)) as u8;
            scratch[i] = core::hint::black_box(v);
        }
        if scratch[0] & 3 >= 2 {
            scratch[0] = core::hint::black_box(scratch[0] & !3u8);
        }
        let request = &mut scratch[..len];
        let res = transport.execute_on(io, pmu_fbq::Queue::High, &mut request[..len]);
        io.note(slot, res.as_ref().map_or_else(|e| 0x8000_0000 | e.0, |s| s.0));
        let halt = io.register(0x0010_a14c).unwrap_or(0xffff_ffff);
        io.note(slot + 8, halt);
    }

    fn run_seq_words_in(
        seq_buf: &ImageBuffer,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        word_count: usize,
        sequence: u32,
        shape: gp10x_mclk_p0::SeqRpcShape,
    ) -> Result<NvStatus, NvStatus> {
        use pmu_fbq::Io;
        if transport.has_failed() {
            return Err(INVALID_STATE);
        }
        let byte_len = word_count * 4;
        if byte_len == 0 || byte_len > gp10x_mclk_p0::SEQ_MAX_BYTES {
            return Err(INVALID_STATE);
        }
        let bytes = &seq_buf.bytes()[..byte_len];
        io.surface_write(gp10x_mclk_p0::SEQ_SURFACE_OFFSET, bytes)?;
        // Read the staging back so a later refusal can be attributed to what the surface actually
        // holds (W24b): first two script words at the staging offset, and the first word of the
        // OUT region the PMU writes its reply into (`script + 0x700`, read back at `+0x728`).
        let mut head = [0u8; 8];
        if io.surface_read(gp10x_mclk_p0::SEQ_SURFACE_OFFSET, &mut head).is_ok() {
            io.note(0x4c47_0215, u32::from_le_bytes([head[0], head[1], head[2], head[3]]));
            io.note(0x4c47_0216, u32::from_le_bytes([head[4], head[5], head[6], head[7]]));
        }
        let out_off = gp10x_mclk_p0::SEQ_SURFACE_OFFSET + 0x700;
        let mut out_word = [0u8; 4];
        if io.surface_read(out_off, &mut out_word).is_ok() {
            io.note(
                0x4c47_0217,
                u32::from_le_bytes([out_word[0], out_word[1], out_word[2], out_word[3]]),
            );
        }
        // The P40 path: the script travels inside the command element (REA, JOURNAL W26), so the
        // surface staging above is only what the other shapes need.
        let plain_rpc = shape == gp10x_mclk_p0::SeqRpcShape::P40_STOCK
            && unsafe { nv_rs_p40_plain_rpc() };
        if plain_rpc {
            // W79: upstream #476/#1580 submit SEQ through execute_on + build_seq_rpc (LEGACY shape).
            // The 0x40 that originally pushed us onto the element shape was our own halted() stub
            // (A92), so the plain path was never fairly retried. Note the choice so the window shows it.
            io.note(0x4c47_02f6, 1);
        }
        if shape == gp10x_mclk_p0::SeqRpcShape::P40_STOCK && !plain_rpc {
            let mut reply = [0u8; 0x20];
            io.note(0x4c47_0205, (sequence << 16) | byte_len as u32);
            let res = transport.execute_run_script(
                io,
                pmu_fbq::Queue::High,
                bytes,
                match unsafe { nv_rs_mclk_heap_handle() } {
                    0 => pmu_fbq::RUN_SCRIPT_ELEMENT as u32,
                    other => other,
                },
                &mut reply,
            );
            io.note(0x4c47_0206, (sequence << 16) | res.unwrap_or_else(|status| status).0);
            let status = res?;
            if status != NvStatus::OK {
                return Err(status);
            }
            return Ok(status);
        }
        let effective = if plain_rpc && unsafe { nv_rs_p40_stock_plain() } {
            // W109: plain path with the full stock shape (byte0 0x01, OUT 0x30) - command_header
            // then emits [0x10] = heap_offset + 0x14 automatically, and STATUS_PRESET already
            // stamps request+0x04 = 0x1b; all 52 bytes match the captured stock element [T].
            shape
        } else if plain_rpc {
            gp10x_mclk_p0::SeqRpcShape::LEGACY
        } else {
            shape
        };
        let mut rpc = gp10x_mclk_p0::build_seq_rpc_with(byte_len as u32, effective);
        // The request the firmware actually receives, so a refusal is attributable without
        // guessing (JOURNAL W21a): request bytes 0..4, then the shape that produced them.
        io.note(
            0x4c47_0210,
            u32::from(rpc[0])
                | (u32::from(rpc[1]) << 8)
                | (u32::from(rpc[2]) << 16)
                | (u32::from(rpc[3]) << 24),
        );
        io.note(
            0x4c47_0211,
            u32::from(shape.request_byte0) | (u32::from(shape.out_bytes) << 8),
        );
        io.note(0x4c47_0205, (sequence << 16) | byte_len as u32);
        // W111: the fire-and-forget form answers into the script surface progress pair; clear it
        // BEFORE publishing so any non-zero read after is THIS submit's, not a stale one (W110
        // attribution lesson). Proof note per submit: read-back right after zeroing.
        if plain_rpc && unsafe { nv_rs_p40_stock_plain() } {
            let reply = gp10x_mclk_p0::seq_reply_offset(gp10x_mclk_p0::SEQ_SURFACE_OFFSET);
            let _ = io.surface_write(reply, &[0u8; 8]);
            let mut chk = [0xffu8; 8];
            let zeroed = io.surface_read(reply, &mut chk).is_ok()
                && chk[..4] == [0u8; 4];
            io.note(0x4c47_083c, u32::from(zeroed) | (sequence << 16));
        }
        let res = transport.execute_on(io, pmu_fbq::Queue::High, &mut rpc);
        io.note(0x4c47_0206, (sequence << 16) | res.unwrap_or_else(|status| status).0);
        if res? == NvStatus(0) && plain_rpc && unsafe { nv_rs_p40_stock_plain() } {
            // Fire-and-forget published: the vendor's completion instrument is the progress pair
            // the firmware writes into the script surface at SEQ_SURFACE_OFFSET + 0x728 (W00d
            // decode [T]; h4rm0n1c's model [E] expects status 0 there). Poll 8x100 ms.
            // W110: sequence 1 (INIT) keeps the W109 codes; DOWN=2; the W111 UP/DOWN cycle maps
            // one reply-triplet per sequence: 3->0830, 4->0833, 5->0836, 6->0839.
            let base = match sequence {
                1 => 0x4c47_02fbu32,
                2 => 0x4c47_0820,
                3 => 0x4c47_0830,
                4 => 0x4c47_0833,
                5 => 0x4c47_0836,
                _ => 0x4c47_0839,
            };
            let (code_a, code_b, code_when) = (base, base + 1, base + 2);
            let reply = gp10x_mclk_p0::seq_reply_offset(gp10x_mclk_p0::SEQ_SURFACE_OFFSET);
            let mut words = [0u8; 8];
            let mut seen = 0u32;
            for attempt in 0..8u32 {
                if io.surface_read(reply, &mut words).is_ok() {
                    let w0 = u32::from_le_bytes([words[0], words[1], words[2], words[3]]);
                    let w1 = u32::from_le_bytes([words[4], words[5], words[6], words[7]]);
                    if w0 != 0 || w1 != 0 {
                        io.note(code_a, w0);
                        io.note(code_b, w1);
                        seen = attempt + 1;
                        break;
                    }
                }
                unsafe { nv_rs_os_busy_us(100_000) };
            }
            io.note(code_when, seen);
            // W146 (h4rm0n1c 8064949251): the script result word is written over request byte
            // 0x14 (must be 0; UP failure bits 0x3000 PLL/clock, 0x0fff training; DOWN 0x40/0x3f).
            let elem = transport.last_element_offset();
            let mut sig = [0u8; 12];
            let (sig_c, sig_10, sig_word) = if io.surface_read(elem + 0x14 + 0x0c, &mut sig).is_ok() {
                (
                    u32::from_le_bytes([sig[0], sig[1], sig[2], sig[3]]),
                    u32::from_le_bytes([sig[4], sig[5], sig[6], sig[7]]),
                    u32::from_le_bytes([sig[8], sig[9], sig[10], sig[11]]),
                )
            } else {
                (0xffff_ffff, 0xffff_ffff, 0xffff_ffff)
            };
            io.note(0x4c47_0f00 + sequence, sig_word);
            io.note(0x4c47_0f40 + sequence * 2, sig_c);
            io.note(0x4c47_0f41 + sequence * 2, sig_10);
            // Stock also reads the per-FBP training status after the script.
            for fbp in 0..6u32 {
                let st = io.register(0x0090_0974 + fbp * 0x4000).unwrap_or(0xffff_ffff);
                io.note(0x4c47_0f10 + sequence * 8 + fbp, st);
            }
        }
        let packed = u32::from(rpc[5]) | (u32::from(rpc[4]) << 8) | ((byte_len as u32) << 16);
        io.note(0x4c47_01dc, packed);
        let status = res?;
        if status != NvStatus::OK {
            return Err(status);
        }
        Ok(status)
    }

    #[inline(never)]
    /// Wire shape of the run-script request for the admitted board: the P40 needs stock's
    /// (byte 0 = 0x01, OUT 0x30), the 1080 Ti path keeps the shape it has always sent.
    fn rpc_shape(&self) -> gp10x_mclk_p0::SeqRpcShape {
        if self.mclk_p40 {
            gp10x_mclk_p0::SeqRpcShape::P40_STOCK
        } else {
            gp10x_mclk_p0::SeqRpcShape::LEGACY
        }
    }

    fn run_seq_words(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        word_count: usize,
        sequence: u32,
    ) -> Result<NvStatus, NvStatus> {
        if self.mclk_restore_failed || transport.has_failed() {
            return Err(INVALID_STATE);
        }
        let shape = self.rpc_shape();
        Self::run_seq_words_in(
            self.seq_buf.as_ref().ok_or(INVALID_STATE)?,
            io,
            transport,
            word_count,
            sequence,
            shape,
        )
    }

    #[inline(never)]
    fn write_fbpa_050_all(io: &mut PmuIo<'_, '_>, high_speed: bool) -> Result<(), NvStatus> {
        for fbp in 0..gp10x_mclk_p0::FBP_COUNT {
            let reg = gp10x_mclk_p0::FBPA_050_BASE + (fbp as u32) * gp10x_mclk_p0::FBP_STRIDE;
            let cur = io.register(reg)?;
            io.write_register(reg, gp10x_mclk_p0::fbpa_050_rmw(cur, high_speed))?;
        }
        Ok(())
    }

    /// W149 (h4rm0n1c 8066386187): 0x8b900 is a PCIe link setting; stock keeps bits 0-25 and
    /// sets bits 26-31 from the VBIOS table (0xabff0000 at P0, 0x53ff0000 at P8).
    fn write_pcie_8b900(io: &mut PmuIo<'_, '_>, p0: bool) -> Result<(), NvStatus> {
        let cur = io.register(0x0008_b900)?;
        let target: u32 = if p0 { 0xabff_0000 } else { 0x53ff_0000 };
        io.write_register(0x0008_b900, (cur & 0x03ff_ffff) | (target & 0xfc00_0000))
    }

    /// Stock 580.178.04 P40 PCIe link-speed flip around the MCLK change (trace 175591.7486
    /// Gen1->Gen3 on UP; 175633.0746 Gen3->Gen1 on DOWN): set bit 2 of 0x8b8c0, program target
    /// speed in 0x8c040 (bit 19 clear = Gen3, set = Gen1), trigger with bit 0, poll clear, and
    /// restore 0x8b8c0. Without this the card stays at Gen1 x16 after the P0 dance.
    #[inline(never)]
    fn set_pcie_link_gen(io: &mut PmuIo<'_, '_>, gen3: bool) -> Result<(), NvStatus> {
        const LINK_STATUS: u32 = 0x0008_8088;
        const LINK_CTRL: u32 = 0x0008_b8c0;
        const LINK_CFG: u32 = 0x0008_c040;
        let before = io.register(LINK_STATUS)?;
        let want = if gen3 { 3 } else { 1 };
        if ((before >> 16) & 0xf) == want {
            io.note(0x4c47_0e30, ((before >> 16) & 0xf) | (want << 8));
            return Ok(());
        }
        let saved = io.register(LINK_CTRL)?;
        io.write_register(LINK_CTRL, saved | 4)?;
        let cur = io.register(LINK_CFG)?;
        let target = if gen3 { cur & !0x0008_0000 } else { cur | 0x0008_0000 };
        io.write_register(LINK_CFG, target)?;
        let _ = io.register(LINK_CFG)?;
        io.write_register(LINK_CFG, target | 1)?;
        let mut trained = false;
        for _ in 0..200 {
            let value = io.register(LINK_CFG)?;
            if (value & 1) == 0 {
                trained = true;
                break;
            }
            unsafe { nv_rs_os_busy_us(500) };
        }
        let after = io.register(LINK_STATUS)?;
        io.write_register(LINK_CTRL, saved)?;
        let got = (after >> 16) & 0xf;
        io.note(0x4c47_0e30, ((before >> 16) & 0xf) | (got << 8) | ((want as u32) << 16));
        io.note(0x4c47_0e31, if trained { 1 } else { 0 });
        if !trained && got != want {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        if got != want {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        Ok(())
    }

    #[inline(never)]
    fn write_pairs(io: &mut PmuIo<'_, '_>, pairs: &[(u32, u32)]) -> Result<(), NvStatus> {
        for &(reg, val) in pairs {
            io.write_register(reg, val)?;
        }
        Ok(())
    }

    /// Scope of the MCLK switch, cached after the first conclusive answer. `Ok(false)` is a
    /// board outside the observed scope; nothing has been written and nothing is latched.
    #[inline(never)]
    fn mclk_in_scope(&mut self, io: &mut PmuIo<'_, '_>) -> Result<bool, NvStatus> {
        if !self.mclk_scope_checked {
            let scope = match Self::verify_gp102_strap0(io) {
                Ok(admitted) => Some(admitted),
                Err(status) if status == NvStatus::NOT_SUPPORTED => None,
                Err(status) => return Err(status),
            };
            if let Some((board, active_subp0)) = scope {
                // Pre-write thermal gate. `ThermalGuard` samples once per second *after* the fact,
                // so a mode that writes must not rely on a guard that has not sampled yet: an
                // unreadable sensor is treated as unsafe, never as "cool". A refusal is not
                // cached, so a later attempt re-checks once the card has cooled.
                let temp_c = io
                    .register(gp10x_mclk_p0::GP100_THERM_SENSOR_REG)
                    .ok()
                    .and_then(gp10x_mclk_p0::decode_gp100_temp_c);
                let verdict = gp10x_mclk_p0::mclk_thermal_precheck(
                    temp_c,
                    board,
                    unsafe { nv_rs_gp10x_thermal_trip_c() },
                );
                if verdict != gp10x_mclk_p0::ThermalPrecheck::Ok {
                    io.note(0x4c47_0246, temp_c.unwrap_or(0xffff));
                    io.note(
                        0x4c47_0247,
                        match verdict {
                            gp10x_mclk_p0::ThermalPrecheck::SensorUnreadable => 1,
                            gp10x_mclk_p0::ThermalPrecheck::TooHot => 2,
                            gp10x_mclk_p0::ThermalPrecheck::Ok => 0,
                        },
                    );
                    return Err(INVALID_STATE);
                }
                self.mclk_active_subp0 = active_subp0;
                self.mclk_supported = true;
                self.mclk_p40 = board == gp10x_mclk_p0::MclkBoard::TeslaP40;
            } else {
                self.mclk_supported = false;
            }
            self.mclk_scope_checked = true;
        }
        Ok(self.mclk_supported)
    }

    #[inline(never)]
    fn init_mclk_once(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
    ) -> Result<(), NvStatus> {
        if self.mclk_restore_failed || transport.has_failed() {
            return Err(INVALID_STATE);
        }
        if self.mclk_init_done {
            return Ok(());
        }
        if !self.mclk_in_scope(io)? {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        let active_subp0 = self.mclk_active_subp0;
        self.mclk_touched = true;
        // Phase A: cold-boot THERM/FBPA CG/LTC init (L445543, L445584, L445593, L445626-445627)
        // and FBIO delay/shadow bank preload (L445633-445842).
        // Evidence class: original-driver mmiotrace observation
        // (reports/original-mmiotrace-gp102-mclk-p0/mmiotrace.txt).
        Self::write_pairs(io, &gp10x_mclk_p0::FBPA_CG_INIT)?;
        Self::write_pairs(io, &gp10x_mclk_p0::FBIO_SHADOW_BANK_INIT)?;
        // Phase B: training pattern RAM + initial P8 calibration (0x137300=0x20000103 at L866647).
        // Evidence class: original-driver mmiotrace observation
        // (reports/original-mmiotrace-gp102-mclk-p0/mmiotrace.txt:865556-868371).
        Self::write_fbpa_050_all(io, false)?;
        Self::write_pairs(io, &gp10x_mclk_p0::FBPA_04XX_SAFE)?;
        for idx in 0..gp10x_mclk_p0::PATTERN_ENTRIES {
            let writes = gp10x_mclk_p0::pattern_ram_writes(idx).ok_or(INVALID_STATE)?;
            Self::write_pairs(io, &writes)?;
        }
        if self.mclk_p40 {
            // The P40's own INIT: 1518 host writes captured from stock 580.178.04 on this board,
            // then its 640-byte SEQ script. Replaying the 1080 Ti programme here leaves the
            // per-FBP training status at 0xA and no context can be created afterwards.
            for &(reg, value) in gp10x_mclk_p0::p40_seq::P40_INIT_WRITES.iter() {
                io.write_register(reg, value)?;
            }
            // W84/W85: the vendor writes the DRAMPLL GO (`0x132000 = 0x98010000`, the P8 value with
            // bit 1 cleared) once, immediately before the up-phase SEQ command. Our P40_INIT_WRITES
            // carries the PLL trigger (0x137300) but omits this GO, so add it here and note it (02f7).
            io.write_register(0x0013_2000, 0x9801_0000)?;
            let drampll = io.register(0x0013_2000).unwrap_or(0xffff_ffff);
            io.note(0x4c47_02f7, drampll);
            // W96 shim (A160): the firmware's dispatch gate reads w0 of the DMEM table entry at
            // 0x206c + idx*20; every w0 is zero at the halt. Set w0=1 for all 16 entries through
            // the falcon DMEM window (DATA_INDEX 0x10a1c0 with WRITE_AUTOINCR bit 24, DATA
            // 0x10a1c4) and note one read-back, to test whether w0 is the missing registration.
            // W108d: re-emit the seed observations at submit time (bring-up notes can fall
            // between the window script's boot-log save and its dmesg clear).
            for (slot, cell) in HEAP_SEED_OBS.iter().enumerate() {
                io.note(0x4c47_0584 + slot as u32, cell.load(core::sync::atomic::Ordering::Relaxed));
            }
            if unsafe { nv_rs_mclk_dmem_shim() } {
                for entry in 0..16u32 {
                    let addr = 0x206c + entry * 20;
                    let _ = io.write_register(0x0010_a1c0, addr | (1 << 24));
                    let _ = io.write_register(0x0010_a1c4, 1);
                }
                let _ = io.write_register(0x0010_a1c0, 0x206c);
                let back = io.register(0x0010_a1c4).unwrap_or(0xffff_ffff);
                io.note(0x4c47_0580, back);
            }
            // W105: seed the heap-block headers the file-0x5ee5 validation demands (D[P+8] == P+0xc,
            // P = element bytes 4-7 = 0x720; stock-shape P = 0x34 for completeness). Plain window
            // addressing (the read path is proven since W92; W96's failure used WRITE_AUTOINCR).
            if unsafe { nv_rs_mclk_heap_node() } {
                for (node, value) in [(0x0728u32, 0x072cu32), (0x003c, 0x0040)] {
                    let _ = io.write_register(0x0010_a1c0, node);
                    let _ = io.write_register(0x0010_a1c4, value);
                    let _ = io.write_register(0x0010_a1c0, node);
                    let back = io.register(0x0010_a1c4).unwrap_or(0xffff_ffff);
                    io.note(0x4c47_0581 + if node == 0x0728 { 0 } else { 1 }, back);
                }
            }
            let n1 = self.write_seq_words(|w| {
                if w.len() < gp10x_mclk_p0::p40_seq::P40_SEQ_INIT.len() {
                    return None;
                }
                for (dst, &src) in w.iter_mut().zip(gp10x_mclk_p0::p40_seq::P40_SEQ_INIT.iter()) {
                    *dst = core::hint::black_box(src);
                }
                Some(gp10x_mclk_p0::p40_seq::P40_SEQ_INIT.len())
            })?;
            self.run_seq_words(io, transport, n1, 1)?;
            self.mclk_init_done = true;
            // W110: state bundle after the EXECUTING INIT (A.3: verify, do not assume) — the
            // §1.3 bundle registers plus per-FBP training status, and falcon liveness (IRQSTAT
            // bit 4 clear = NOT halted). Values compared against the [T] P8 column post-window.
            for (slot, reg) in [
                (0x0810u32, 0x0013_73f0u32),
                (0x0811, 0x0013_2024),
                (0x0812, 0x0013_2034),
                (0x0813, 0x0013_2000),
                (0x0814, 0x0013_2030),
                (0x0815, 0x0013_73f4),
                (0x0816, 0x0013_7390),
                (0x0817, 0x0000_d638),
                (0x0818, 0x0010_a008),
                (0x0819, 0x0010_a100),
            ] {
                let value = io.register(reg).unwrap_or(0xffff_ffff);
                io.note(slot, value);
            }
            for fbp in 0..6u32 {
                let value = io.register(0x0090_0974 + fbp * 0x4000).unwrap_or(0xffff_ffff);
                io.note(0x081a + fbp, value);
            }
            // DOWN availability (A.3 rung 2): the vendor's park script through the SAME plain
            // stock shape, sequence 2. Best-effort: a refusal is noted (0823), the window and
            // the INIT result stand unchanged. No P0 in this window.
            let n2 = self.write_seq_words(|w| {
                if w.len() < gp10x_mclk_p0::p40_seq::P40_SEQ_DOWN.len() {
                    return None;
                }
                for (dst, &src) in w.iter_mut().zip(gp10x_mclk_p0::p40_seq::P40_SEQ_DOWN.iter()) {
                    *dst = core::hint::black_box(src);
                }
                Some(gp10x_mclk_p0::p40_seq::P40_SEQ_DOWN.len())
            })?;
            if let Err(status) = self.run_seq_words(io, transport, n2, 2) {
                io.note(0x4c47_0823, status.0);
            }
            unsafe { nv_rs_os_busy_us(200_000) };
            let irq = io.register(0x0010_a008).unwrap_or(0xffff_ffff);
            io.note(0x4c47_0824, irq);
            let cpuctl = io.register(0x0010_a100).unwrap_or(0xffff_ffff);
            io.note(0x4c47_0825, cpuctl);
            let ref_after = io.register(0x0013_2024).unwrap_or(0xffff_ffff);
            io.note(0x4c47_0826, ref_after);
            // W111: the A.3 UP/DOWN cycle on the executing transport. Each submit: fresh reply
            // (run_seq_words_in zeroes the progress pair first), then a per-submit state quad at
            // 0x0840+(seq-3)*4: mux, REF, DRAM coeff, IRQSTAT. Temperature per submit at
            // 0x0860+(seq-3) through the branch's own sensor+decoder (this arm exports no hwmon
            // yet - the A.12 gap; Q12 source of record is GP100_THERM_SENSOR_REG, A124 decode).
            if unsafe { nv_rs_mclk_w112() } {
                // W115: stock order = INIT(0f) .. companions 14-1a .. UP(1b) .. 1c-1e .. hold
                // .. 23-24 .. DOWN(25) .. 26-27. Phases replay only with mclk_dance=1.
                // W112: UP -> HOLD P0 while the external probe measures (counter snapshot +
                // quad), released by mclk_release=1 or the 70 s backstop -> DOWN -> verify.
                Self::prepare_dance_tables(io, transport);
                // W148 (greg 8065923499): stock writes low-speed 900050 + 0x8b900=0xabff0000
                // right before the phase A 0d/0b row (seq 0x19); split phase A there.
                self.submit_dance_phase(io, transport, 0x12, 0x18, 0x4c47_08a0); // W121/W148
                Self::write_fbpa_050_all(io, false)?;
                Self::write_pcie_8b900(io, true)?;
                self.submit_dance_phase(io, transport, 0x19, 0x1a, 0x4c47_08a1); // W148
                // W193 (greg 8098948782): stock changes the PCIe link speed right after
                // the 0e/02 row (0x1a), before the SAFE pairs and the UP script. Link
                // training is independent of DRAM: note a failure but still run the UP.
                if let Err(err) = Self::set_pcie_link_gen(io, true) {
                    io.note(0x4c47_0e32, err.0);
                }
                // W118/W193: stock applies the SAFE pairs before the UP script (the
                // low-speed 900050 was already written before 0x19). Re-apply here so
                // any inter-INIT disturbance is corrected.
                for (reg, safe_val) in gp10x_mclk_p0::FBPA_04XX_SAFE.iter() {
                    io.write_register(*reg, *safe_val)?;
                }
                // W146/W193: stock host writes before the UP script, GO (0x132000) first.
                io.write_register(0x0013_2000, 0x9801_0000)?;
                io.write_register(0x0013_7300, 0x2000_0103)?;
                let n = self.write_seq_words(|w| {
                    let script = &gp10x_mclk_p0::p40_seq::P40_SEQ_UP;
                    if w.len() < script.len() {
                        return None;
                    }
                    for (dst, &src) in w.iter_mut().zip(script.iter()) {
                        *dst = core::hint::black_box(src);
                    }
                    Some(script.len())
                })?;
                self.run_seq_words(io, transport, n, 3)?;
                // W133: UP script (fire-and-forget) leaves a reply in MSGQ; drain before phase B
                let d_up = transport.drain_messages(io);
                io.note(0x4c47_1468, d_up);
                // W146 (h4rm0n1c 8064949251): stock writes the P0 FBPA pairs before the first
                // 03/09 of phase B, then 900050 high-speed right after that first 03/09.
                for (reg, p0_val) in gp10x_mclk_p0::FBPA_04XX_P0.iter() {
                    let before = io.register(*reg).unwrap_or(0xffff_ffff);
                    io.write_register(*reg, *p0_val)?;
                    let after = io.register(*reg).unwrap_or(0xffff_ffff);
                    io.note(0x4c47_08b0 + (*reg & 0xf), before);
                    io.note(0x4c47_08c0 + (*reg & 0xf), after);
                }
                self.submit_dance_phase(io, transport, 0x1c, 0x1c, 0x4c47_08a2);
                Self::write_fbpa_050_all(io, true)?;
                self.submit_dance_phase(io, transport, 0x1d, 0x1f, 0x4c47_08a3);
                // W146: stock ends the UP change with a second 11/02, 0d/0a 3 2 0 4 and 13/0a
                // (turns the frequency controllers back on).
                // W148: 0x20 (second 11/02) and 0x22 (13/0a at P0) use stock's own words
                // (greg 8065923499), not copies of 0x1f / 0x13.
                self.submit_extra_row(io, transport, 0x20, 0x4c47_0e00);
                self.submit_extra_row(io, transport, 0x12, 0x4c47_0e01);
                self.submit_extra_row(io, transport, 0x22, 0x4c47_0e02);
                // W119: read back GDDR5 timing registers that P40_SEQ_UP programs.
                // Expected P0 values are from the captured P40 stock UP script.
                // 08d0-08df = actual values read after UP.
                for (slot, reg) in [
                    (0x4c47_08d0u32, 0x009a_0248u32),
                    (0x4c47_08d1, 0x009a_0290),
                    (0x4c47_08d2, 0x009a_0294),
                    (0x4c47_08d3, 0x009a_0298),
                    (0x4c47_08d4, 0x009a_029c),
                    (0x4c47_08d5, 0x009a_02a0),
                    (0x4c47_08d6, 0x009a_02a8),
                    (0x4c47_08d7, 0x009a_02cc),
                    (0x4c47_08d8, 0x009a_0250),
                    (0x4c47_08d9, 0x009a_024c),
                ] {
                    let v = io.register(reg).unwrap_or(0xffff_ffff);
                    io.note(slot, v);
                }
                Self::log_mclk_snapshot(io, 102);
                for (slot, reg) in [
                    (0x4c47_0891u32, 0x0013_73f0u32),
                    (0x4c47_0892, 0x0013_2024),
                    (0x4c47_0893, 0x0013_2004),
                    (0x4c47_0894, 0x0010_a008),
                ] {
                    let value = io.register(reg).unwrap_or(0xffff_ffff);
                    io.note(slot, value);
                }
                // W145 keep-P0: return after phase B so the runtime-clock worker stays free for
                // CUDA teardown requests; the P40-correct DOWN runs later via mclk_down / stop.
                if unsafe { nv_rs_mclk_keep() } {
                    self.p40_mclk_held = true;
                    io.note(0x4c47_15e0, 1);
                    return Ok(());
                }
                let mut waited = 0u32;
                while waited < 1500 {
                    if waited > 10 && unsafe { nv_rs_mclk_release() } {
                        break;
                    }
                    unsafe { nv_rs_os_busy_us(100_000) };
                    waited += 1;
                    // W113: attribution samples DURING the hold - counter + mux every 10 s
                    // (tag 105..119), so a copy that disagrees with the quads can be placed
                    // on the state timeline instead of argued about afterwards.
                    if waited % 100 == 99 {
                        Self::log_mclk_snapshot(io, 105 + (waited / 100) - 1);
                    }
                }
                io.note(0x4c47_0890, waited | (u32::from(unsafe { nv_rs_mclk_release() }) << 16));
                Self::log_mclk_snapshot(io, 103);
                // W146: stock starts the DOWN change with 0d/0a 3 0 0 4 then 0e/05, and writes
                // the low-speed FBPA_050 + SAFE pairs + 137300=20000103 before the DOWN script.
                self.submit_extra_row(io, transport, 0x17, 0x4c47_0e10);
                self.submit_extra_row(io, transport, 0x18, 0x4c47_0e11);
                // W148/W193: low-speed 900050 + 0x8b900=0x53ff0000 go right before the
                // phase C 0d/0b row (seq 0x23), then stock changes the PCIe link after
                // the 0e/02 row (0x24) and before the SAFE pairs.
                Self::write_fbpa_050_all(io, false)?;
                Self::write_pcie_8b900(io, false)?;
                self.submit_dance_phase(io, transport, 0x23, 0x24, 0x4c47_08a4);
                if let Err(err) = Self::set_pcie_link_gen(io, false) {
                    io.note(0x4c47_0e32, err.0);
                }
                for (reg, safe_val) in gp10x_mclk_p0::FBPA_04XX_SAFE.iter() {
                    io.write_register(*reg, *safe_val)?;
                }
                io.write_register(0x0013_7300, 0x2000_0103)?;
                let n = self.write_seq_words(|w| {
                    let script = &gp10x_mclk_p0::p40_seq::P40_SEQ_DOWN;
                    if w.len() < script.len() {
                        return None;
                    }
                    for (dst, &src) in w.iter_mut().zip(script.iter()) {
                        *dst = core::hint::black_box(src);
                    }
                    Some(script.len())
                })?;
                self.run_seq_words(io, transport, n, 4)?;
                // W133: DOWN script reply drain before phase D
                let d_down = transport.drain_messages(io);
                io.note(0x4c47_1469, d_down);
                // W193 (greg 8098948782): stock writes the SAFE pairs twice and then the
                // low-speed 900050 after the DOWN script, before phase D; nothing at the
                // end of phase D.
                for _ in 0..2 {
                    for (reg, safe_val) in gp10x_mclk_p0::FBPA_04XX_SAFE.iter() {
                        io.write_register(*reg, *safe_val)?;
                    }
                }
                Self::write_fbpa_050_all(io, false)?;
                self.submit_dance_phase(io, transport, 0x26, 0x29, 0x4c47_08a6);
                // W146: stock ends the DOWN change with 0d/0a 3 2 0 4 then 13/0a.
                self.submit_extra_row(io, transport, 0x12, 0x4c47_0e20);
                self.submit_extra_row(io, transport, 0x13, 0x4c47_0e21);
                unsafe { nv_rs_os_busy_us(200_000) };
                Self::log_mclk_snapshot(io, 104);
                for (slot, reg) in [
                    (0x4c47_0895u32, 0x0013_73f0u32),
                    (0x4c47_0896, 0x0013_2024),
                    (0x4c47_0897, 0x0013_2000),
                    (0x4c47_0898, 0x0010_a008),
                ] {
                    let value = io.register(reg).unwrap_or(0xffff_ffff);
                    io.note(slot, value);
                }
                return Ok(());
            }
            if unsafe { nv_rs_p40_stock_plain() } {
                let cycle: [(u32, &[u32]); 4] = [
                    (3, &gp10x_mclk_p0::p40_seq::P40_SEQ_UP),
                    (4, &gp10x_mclk_p0::p40_seq::P40_SEQ_DOWN),
                    (5, &gp10x_mclk_p0::p40_seq::P40_SEQ_UP),
                    (6, &gp10x_mclk_p0::p40_seq::P40_SEQ_DOWN),
                ];
                for (seq, script) in cycle {
                    if transport.has_failed() {
                        break;
                    }
                    let n = match self.write_seq_words(|w| {
                        if w.len() < script.len() {
                            return None;
                        }
                        for (dst, &src) in w.iter_mut().zip(script.iter()) {
                            *dst = core::hint::black_box(src);
                        }
                        Some(script.len())
                    }) {
                        Ok(n) => n,
                        Err(status) => {
                            io.note(0x4c47_083e, status.0 | (seq << 16));
                            break;
                        }
                    };
                    if let Err(status) = self.run_seq_words(io, transport, n, seq) {
                        io.note(0x4c47_083e, status.0 | (seq << 16));
                        break;
                    }
                    let b = 0x4c47_0840 + (seq - 3) * 4;
                    let mux = io.register(0x0013_73f0).unwrap_or(0xffff_ffff);
                    io.note(b, mux);
                    let refp = io.register(0x0013_2024).unwrap_or(0xffff_ffff);
                    io.note(b + 1, refp);
                    let dram = io.register(0x0013_2004).unwrap_or(0xffff_ffff);
                    io.note(b + 2, dram);
                    let irq = io.register(0x0010_a008).unwrap_or(0xffff_ffff);
                    io.note(b + 3, irq);
                    let temp_c = io
                        .register(gp10x_mclk_p0::GP100_THERM_SENSOR_REG)
                        .ok()
                        .and_then(gp10x_mclk_p0::decode_gp100_temp_c);
                    io.note(0x4c47_0860 + (seq - 3), temp_c.unwrap_or(0xffff));
                }
                // post-cycle bundle (12 words, 0x0870 base) + training status x6 (0x087c..0x0881)
                for (slot, reg) in [
                    (0x4c47_0870u32, 0x0013_73f0u32),
                    (0x4c47_0871, 0x0013_2024),
                    (0x4c47_0872, 0x0013_2034),
                    (0x4c47_0873, 0x0013_2000),
                    (0x4c47_0874, 0x0013_2030),
                    (0x4c47_0875, 0x0013_73f4),
                    (0x4c47_0876, 0x0013_7390),
                    (0x4c47_0877, 0x0000_d638),
                    (0x4c47_0878, 0x0010_a008),
                    (0x4c47_0879, 0x0010_a100),
                    (0x4c47_087a, gp10x_mclk_p0::GP100_THERM_SENSOR_REG),
                    (0x4c47_087b, 0x0013_2004),
                ] {
                    let value = io.register(reg).unwrap_or(0xffff_ffff);
                    io.note(slot, value);
                }
                for fbp in 0..6u32 {
                    let value = io.register(0x0090_0974 + fbp * 0x4000).unwrap_or(0xffff_ffff);
                    io.note(0x4c47_087c + fbp, value);
                }
            }
            return Ok(());
        }
        io.write_register(0x0013_7300, 0x2000_0103)?;
        let n1 = self.write_seq_words(|w| gp10x_mclk_p0::build_seq1_init_p8(active_subp0, w))?;
        self.run_seq_words(io, transport, n1, 1)?;
        Self::write_pairs(io, &gp10x_mclk_p0::FBPA_04XX_SAFE)?;
        Self::write_fbpa_050_all(io, false)?;
        self.mclk_init_done = true;
        Ok(())
    }

    /// W145: P40-correct DOWN for keep-P0 mode: phase C companions, DOWN script, phase D
    /// companions, FBPA safe registers; clears the held state and the mclk_down param.
    #[inline(never)]
    fn p40_down_held(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
    ) -> Result<(), NvStatus> {
        if !self.p40_mclk_held {
            return Ok(());
        }
        io.note(0x4c47_15e1, 1);
        // W146: stock starts the DOWN change with 0d/0a 3 0 0 4 then 0e/05, and writes the
        // low-speed FBPA_050 + SAFE pairs + 137300=20000103 before the DOWN script.
        self.submit_extra_row(io, transport, 0x17, 0x4c47_0e10);
        self.submit_extra_row(io, transport, 0x18, 0x4c47_0e11);
        // W193 (greg 8098948782): low-speed 900050 + 0x8b900=0x53ff0000 before the
        // phase C 0d/0b row; PCIe link return after the 0e/02 row (0x24).
        Self::write_fbpa_050_all(io, false)?;
        Self::write_pcie_8b900(io, false)?;
        self.submit_dance_phase(io, transport, 0x23, 0x24, 0x4c47_08a4);
        if let Err(err) = Self::set_pcie_link_gen(io, false) {
            io.note(0x4c47_0e32, err.0);
        }
        for (reg, safe_val) in gp10x_mclk_p0::FBPA_04XX_SAFE.iter() {
            io.write_register(*reg, *safe_val)?;
        }
        io.write_register(0x0013_7300, 0x2000_0103)?;
        let n = self.write_seq_words(|w| {
            let script = &gp10x_mclk_p0::p40_seq::P40_SEQ_DOWN;
            if w.len() < script.len() {
                return None;
            }
            for (dst, &src) in w.iter_mut().zip(script.iter()) {
                *dst = core::hint::black_box(src);
            }
            Some(script.len())
        })?;
        self.run_seq_words(io, transport, n, 4)?;
        let d_down = transport.drain_messages(io);
        io.note(0x4c47_1469, d_down);
        // W193 (greg 8098948782): SAFE pairs twice and low-speed 900050 after the DOWN
        // script, before phase D; nothing at the end of phase D.
        for _ in 0..2 {
            for (reg, safe_val) in gp10x_mclk_p0::FBPA_04XX_SAFE.iter() {
                io.write_register(*reg, *safe_val)?;
            }
        }
        Self::write_fbpa_050_all(io, false)?;
        self.submit_dance_phase(io, transport, 0x26, 0x29, 0x4c47_08a6);
        // W146: stock ends the DOWN change with 0d/0a 3 2 0 4 then 13/0a.
        self.submit_extra_row(io, transport, 0x12, 0x4c47_0e20);
        self.submit_extra_row(io, transport, 0x13, 0x4c47_0e21);
        unsafe { nv_rs_os_busy_us(200_000) };
        Self::log_mclk_snapshot(io, 104);
        for (slot, reg) in [
            (0x4c47_0895u32, 0x0013_73f0u32),
            (0x4c47_0896, 0x0013_2024),
            (0x4c47_0897, 0x0013_2000),
            (0x4c47_0898, 0x0010_a008),
        ] {
            let value = io.register(reg).unwrap_or(0xffff_ffff);
            io.note(slot, value);
        }
        self.p40_mclk_held = false;
        unsafe { nv_rs_mclk_down_clear() };
        io.note(0x4c47_15e2, 1);
        Ok(())
    }

    #[inline(never)]
    fn raise_mclk_p0(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
    ) -> Result<(), NvStatus> {
        if self.mclk_restore_failed || transport.has_failed() {
            return Err(INVALID_STATE);
        }
        if self.mclk_p0_active {
            return Ok(());
        }
        // W193/W194 (greg 8100551452): mode 3 would run the P40 init and then the 1080 Ti
        // P8->P0 SEQ2/restore; refuse it on P40 before touching memory. The caller rolls
        // back the core boost as well; P40 runs through mode 2 + mclk_w112 + mclk_dance
        // + mclk_keep and the P40 scripts.
        if self.mclk_p40 {
            io.note(0x4c47_01df, NvStatus::NOT_SUPPORTED.0);
            return Err(NvStatus::NOT_SUPPORTED);
        }
        self.mclk_touched = false;
        let res: Result<(), NvStatus> = (|| {
            self.init_mclk_once(io, transport)?;
            let active_subp0 = self.mclk_active_subp0;
            self.mclk_touched = true;
            // Phase C: P8 (405 MHz) -> P0 (5508 MHz) (0x132000=0x98010000 at L874408, 0x137300 at L874465).
            // Evidence class: original-driver mmiotrace observation
            // (reports/original-mmiotrace-gp102-mclk-p0/mmiotrace.txt:873062-875620).
            Self::write_fbpa_050_all(io, false)?;
            Self::write_pairs(io, &gp10x_mclk_p0::FBPA_04XX_SAFE)?;
            io.write_register(0x0013_2000, 0x9801_0000)?;
            io.write_register(0x0013_7300, 0x2000_0103)?;
            let dram_coeff = io.register(0x0013_2004)?;
            let pad_b00 = io.register(0x009a_0b00)?;
            let pad_b08 = io.register(0x009a_0b08)?;
            let pad_b18 = io.register(0x009a_0b18)?;
            let mrs14 = io.register(0x009a_035c)?;
            io.note(0x4c47_01d5, dram_coeff);
            io.note(0x4c47_01d9, pad_b08);
            io.note(0x4c47_01da, pad_b18);
            let n2 = self.write_seq_words(|w| {
                gp10x_mclk_p0::build_seq2_p8_to_p0(
                    active_subp0,
                    pad_b00,
                    pad_b08,
                    pad_b18,
                    dram_coeff,
                    mrs14,
                    w,
                )
            })?;
            self.run_seq_words(io, transport, n2, 2)?;
            self.mclk_p0_active = true;
            // Verify per-FBP GDDR5X training status straight after SEQ2, before any further
            // write (0x900974 + fbp*0x4000 == 0 on active subpartitions; Evidence class:
            // original-driver mmiotrace observation L875199, ahead of the host post-writes
            // at L875609-875610).
            for fbp in 0..gp10x_mclk_p0::FBP_COUNT {
                let mask = gp10x_mclk_p0::training_status_mask(active_subp0, fbp);
                let st = io.register(0x0090_0974 + (fbp as u32) * gp10x_mclk_p0::FBP_STRIDE)?;
                if st & mask != 0 {
                    io.note(0x4c47_01df, 0x4000_0000 | ((fbp as u32) << 8) | (st & 0xff));
                    Self::log_mclk_snapshot(io, 0x0302);
                    return Err(INVALID_STATE);
                }
            }
            Self::write_pairs(io, &gp10x_mclk_p0::FBPA_04XX_P0)?;
            Self::write_fbpa_050_all(io, true)?;
            Self::log_mclk_snapshot(io, 0x0302);
            Ok(())
        })();
        if let Err(err) = res {
            io.note(0x4c47_01df, err.0);
        }
        // Fail closed only when DRAM state may have changed: a refusal or read error before
        // the first FBPA/FBIO/SEQ write leaves memory at P8 and the boost restorable.
        gp10x_mclk_p0::settle_mclk_operation(self.mclk_touched, &mut self.mclk_restore_failed, res)
    }

    #[inline(never)]
    fn restore_mclk_p8_inner(
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        seq_buf: &mut ImageBuffer,
        active_subp0: u8,
        mclk_p0_active: &mut bool,
    ) -> Result<(), NvStatus> {
        if transport.has_failed() {
            return Err(INVALID_STATE);
        }
        if !*mclk_p0_active {
            return Ok(());
        }
        let res: Result<(), NvStatus> = (|| {
            // Phase D1: P0 (5508 MHz) -> P5 (810 MHz) (0x137300 at L1044177).
            // Evidence class: original-driver mmiotrace observation
            // (reports/original-mmiotrace-gp102-mclk-p0/mmiotrace.txt:1044065-1050081).
            Self::write_fbpa_050_all(io, false)?;
            Self::write_pairs(io, &gp10x_mclk_p0::FBPA_04XX_SAFE)?;
            io.write_register(0x0013_7300, 0x2000_0103)?;
            let pad_b08 = io.register(0x009a_0b08)?;
            let pad_b18 = io.register(0x009a_0b18)?;
            let n3 = Self::write_seq_words_in(seq_buf, |w| {
                gp10x_mclk_p0::build_seq3_p0_to_p5(active_subp0, pad_b08, pad_b18, w)
            })?;
            Self::run_seq_words_in(
                seq_buf,
                io,
                transport,
                n3,
                3,
                gp10x_mclk_p0::SeqRpcShape::LEGACY,
            )?;
            Self::write_pairs(io, &gp10x_mclk_p0::FBPA_04XX_P5)?;
            Self::write_fbpa_050_all(io, true)?;
            Self::log_mclk_snapshot(io, 0x0303);

            // Phase D2: P5 (810 MHz) -> P8 (405 MHz) (0x137300 at L1083593).
            // Evidence class: original-driver mmiotrace observation
            // (reports/original-mmiotrace-gp102-mclk-p0/mmiotrace.txt:1083449-1087563).
            Self::write_fbpa_050_all(io, false)?;
            Self::write_pairs(io, &gp10x_mclk_p0::FBPA_04XX_SAFE)?;
            io.write_register(0x0013_7300, 0x2000_0103)?;
            let n4 = Self::write_seq_words_in(seq_buf, |w| {
                gp10x_mclk_p0::build_seq4_p5_to_p8(active_subp0, w)
            })?;
            Self::run_seq_words_in(
                seq_buf,
                io,
                transport,
                n4,
                4,
                gp10x_mclk_p0::SeqRpcShape::LEGACY,
            )?;
            Self::write_pairs(io, &gp10x_mclk_p0::FBPA_04XX_SAFE)?;
            Self::write_fbpa_050_all(io, false)?;
            *mclk_p0_active = false;
            Self::log_mclk_snapshot(io, 0x0304);
            Ok(())
        })();
        if let Err(err) = res {
            io.note(0x4c47_01df, err.0 | 0x8000_0000);
            Self::log_mclk_restore_fault(io);
        }
        res
    }

    #[inline(never)]
    fn restore_mclk_p8(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
    ) -> Result<(), NvStatus> {
        if self.mclk_restore_failed || transport.has_failed() {
            return Err(INVALID_STATE);
        }
        let res = Self::restore_mclk_p8_inner(
            io,
            transport,
            self.seq_buf.as_mut().ok_or(INVALID_STATE)?,
            self.mclk_active_subp0,
            &mut self.mclk_p0_active,
        );
        if res.is_err() {
            self.mclk_restore_failed = true;
        }
        res
    }

    #[inline(never)]
    fn service_thermal_guard(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        has_active_owner: bool,
    ) {
        let pci = io.aperture.guard.pci_token();
        let active = crate::adapter_start::effective_gp10x_mclk_p0(pci) != 0
            || crate::adapter_start::effective_gp10x_boost3(pci) != 0
            || self.mclk_p0_active
            || self.p40_static_boost_active
            || self.boost3.is_some()
            || self.thermal_guard.p0_denied();
        if !active
            || self.thermal_guard.is_latched()
            || self.mclk_restore_failed
            || transport.has_failed()
        {
            return;
        }
        let now = io.clock.monotonic_ns();
        if self.thermal_last_sample_ns != 0
            && now.wrapping_sub(self.thermal_last_sample_ns)
                < gp10x_mclk_p0::THERMAL_SAMPLE_INTERVAL_NS
        {
            return;
        }
        self.thermal_last_sample_ns = now;
        let temp_c = io
            .register(gp10x_mclk_p0::GP100_THERM_SENSOR_REG)
            .ok()
            .and_then(gp10x_mclk_p0::decode_gp100_temp_c);
        let trip_override_c = unsafe { nv_rs_gp10x_thermal_trip_c() };
        if self.p40_static_boost_active {
            let trip_c = if trip_override_c != 0
                && trip_override_c < gp10x_mclk_p0::THERMAL_P40_STATIC_TRIP_C
            {
                trip_override_c
            } else {
                gp10x_mclk_p0::THERMAL_P40_STATIC_TRIP_C
            };
            if temp_c.is_none_or(|c| c >= trip_c) {
                io.note(0x4c47_0248, temp_c.unwrap_or(0xffff));
                self.thermal_guard.force_latch();
                let mut down_res = 0u32;
                if self.p40_mclk_held {
                    if let Err(err) = self.p40_down_held(io, transport) {
                        down_res = 0x8000_0000 | err.0;
                    }
                }
                io.note(0x4c47_0249, down_res);
                if let Err(err) = self.restore_initial(io, transport) {
                    io.note(0x4c47_024a, err.0);
                }
                self.p40_static_boost_active = false;
                return;
            }
        }
        match self.thermal_guard.step_context(
            temp_c,
            self.mclk_p0_active,
            self.boost3_above_rated(),
            trip_override_c,
        ) {
            gp10x_mclk_p0::ThermalAction::None => {}
            gp10x_mclk_p0::ThermalAction::StepDownMclkP8 => {
                io.note(0x4c47_0240, temp_c.unwrap_or(0));
                self.step_down_boost3_to_rated(io, transport);
                if let Err(err) = self.restore_mclk_p8(io, transport) {
                    io.note(0x4c47_0243, err.0);
                }
            }
            gp10x_mclk_p0::ThermalAction::HardLatch => {
                io.note(0x4c47_0242, temp_c.unwrap_or(0xffff));
                if let Err(err) = self.restore(io, transport) {
                    io.note(0x4c47_0244, err.0);
                }
            }
            gp10x_mclk_p0::ThermalAction::CooldownCleared => {
                io.note(0x4c47_0241, temp_c.unwrap_or(0));
                let reraise_check = gp10x_mclk_p0::MclkReraiseCheck {
                    context_active: has_active_owner
                        && self.raised
                        && self.voltage_changed
                        && self.clock_changed,
                    mclk_p0_enabled: self.gp102
                        && crate::adapter_start::effective_gp10x_mclk_p0(pci) == 3
                        && self.mclk_scope_checked
                        && self.mclk_supported,
                    mclk_p0_active: self.mclk_p0_active,
                    hardware_failed: self.mclk_restore_failed || transport.has_failed(),
                };
                if self.thermal_guard.should_reraise_mclk_p0(reraise_check) {
                    // Re-raise GDDR5X MCLK back to P0 in place via the same path context start uses.
                    io.note(0x4c47_0245, temp_c.unwrap_or(0));
                    if self.raise_mclk_p0(io, transport).is_err() && self.mclk_restore_failed {
                        if let Some(b3) = self.boost3.as_mut() {
                            b3.fast_tick_on = false;
                        }
                        unsafe { nv_rs_runtime_set_fast_tick(pci, false) };
                    }
                }
            }
        }
    }

    fn service_mclk_p0(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
        mode: u32,
    ) -> Result<(), NvStatus> {
        if self.mclk_restore_failed || self.thermal_guard.is_latched() || transport.has_failed() {
            return Err(INVALID_STATE);
        }
        self.mclk_touched = false;
        // W75a: the firmware's own state routine polls host register 0x10a240 (iord I[0x240], bit 0 gates a
        // branch - A136). Read the gate and its neighbours before the submit, so one window shows whether
        // our start-up leaves it in the wrong condition.
        for (code, offset) in [
            (0x4c47_02f3u32, 0x0010_a240u32),
            (0x4c47_02f4, 0x0010_a23c),
            (0x4c47_02f5, 0x0010_a244),
        ] {
            let value = io.register(offset).unwrap_or(0xffff_ffff);
            io.note(code, value);
        }
        if unsafe { nv_rs_p40_surface_dump() } {
            use pmu_fbq::Io;
            // W120g: full dump of VOLT (0x0e) and CLK (0x0d) table ranges.
            // Ranges 10-12 = VOLT (1-2.5KB), ranges 16,18-21 = small CLK (2-13KB),
            // range 17 = large CLK (45KB, first 512 bytes only).
            // Tags: 1000+i*3 = start, 1001+i*3 = byte count, 1002+i*3+word_idx = data words.
            // For ranges > 128 words, dump only first 128 words to keep dmesg compact.
            for (i, &(start, end, _name)) in gp10x_mclk_p0::PMU_SURFACE_TABLE_RANGES.iter().enumerate() {
                let full_len = (end - start) as usize;
                if full_len == 0 || start >= 0x100_0000 { continue; }
                // Full dump for small ranges, capped dump for large ones
                let max_words = (full_len / 4).min(128);
                let tag = 0x4c47_1000 + (i as u32) * 3;
                io.note(tag, start);
                io.note(tag + 1, full_len as u32);
                // Read in 64-byte chunks to avoid memset on large buffers
                for chunk_start in (0..max_words).step_by(16) {
                    let words_this_chunk = 16.min(max_words - chunk_start);
                    let byte_off = start + chunk_start as u32 * 4;
                    let mut buf = [0u8; 64];
                    if io.surface_read(byte_off, &mut buf).is_ok() {
                        for wi in 0..words_this_chunk {
                            let off = wi * 4;
                            let w = u32::from_le_bytes([buf[off], buf[off+1], buf[off+2], buf[off+3]]);
                            io.note(tag + 2 + chunk_start as u32 + wi as u32, w);
                        }
                    }
                }
            }
            io.note(0x4c47_10fd, 1);
        }
        let res = match mode {
            0 => self.restore_mclk_p8(io, transport),
            1 => self.probe_mclk_seq(io, transport),
            // Gate 2 (Probe 2): FBIO shadow bank init + pattern RAM + SEQ1_init at 405 MHz.
            2 => self.init_mclk_once(io, transport)
                .map(|()| Self::log_mclk_snapshot(io, 0x0201)),
            // Mode 3 activates P0 automatically during CUDA boost (ClockHardware::raise).
            3 => self.mclk_in_scope(io).and_then(|supported| {
                if supported {
                    Self::log_mclk_snapshot(io, 0x0300);
                    Ok(())
                } else {
                    Err(NvStatus::NOT_SUPPORTED)
                }
            }),
            _ => Err(NvStatus::INVALID_ARGUMENT),
        };
        if let Err(err) = res {
            io.note(0x4c47_01df, err.0 | (mode << 24));
        }
        // Modes 1 and 2 write FBPA/FBIO state and run SEQ scripts: once they have, a failure
        // leaves DRAM in an unknown state and must refuse every later transition too.
        gp10x_mclk_p0::settle_mclk_operation(self.mclk_touched, &mut self.mclk_restore_failed, res)
    }

    /// Gate 1 (Probe 1): state dump + no-op/FB_STOP PMU SEQ probe. It changes no memory
    /// clock, but it is not read-only: the dump arms and restores the `0x132128` frequency
    /// counter, and the second script pauses and resumes the framebuffer.
    #[inline(never)]
    fn probe_mclk_seq(
        &mut self,
        io: &mut PmuIo<'_, '_>,
        transport: &mut pmu_fbq::Transport,
    ) -> Result<(), NvStatus> {
        if !self.mclk_in_scope(io)? {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        Self::log_mclk_snapshot(io, 0x0100);
        let b08 = io.register(0x009a_0b08)?;
        let b18 = io.register(0x009a_0b18)?;
        let r050 = io.register(0x0090_0050)?;
        let r9a00 = io.register(0x009a_0000)?;
        let r9a280 = io.register(0x009a_0280)?;
        io.note(0x4c47_01d9, b08);
        io.note(0x4c47_01da, b18);
        io.note(0x4c47_01db, r050);
        io.note(0x4c47_01dd, r9a00);
        io.note(0x4c47_01de, r9a280);
        let n_exit = self.write_seq_words(gp10x_mclk_p0::build_probe_exit)?;
        self.mclk_touched = true;
        self.run_seq_words(io, transport, n_exit, 16)?;
        let n_fb = self.write_seq_words(gp10x_mclk_p0::build_probe_fb_stop)?;
        self.run_seq_words(io, transport, n_fb, 17)?;
        Self::log_mclk_snapshot(io, 0x0101);
        Ok(())
    }
}

struct RuntimeClockPolicy<'a, 'io, 'regs> {
    io: &'a mut PmuIo<'io, 'regs>,
    transport: &'a mut pmu_fbq::Transport,
    hardware: &'a mut ClockHardware,
}

impl gp107_boost::Policy for RuntimeClockPolicy<'_, '_, '_> {
    fn admit_cuda(&mut self) -> Result<gp107_boost::Admission, NvStatus> {
        // The supported GP107 policy exposes one board-derived boost point.
        Ok(gp107_boost::Admission {
            cuda_selector: 0x13,
            highest_target: self.hardware.highest_target,
        })
    }

    fn acquire_cuda(&mut self, _target: u32) -> Result<(), NvStatus> {
        self.hardware.raise(self.io, self.transport)
    }

    fn update_demand(&mut self, demand: gp107_boost::Demand) -> Result<(), NvStatus> {
        if demand.highest_target.is_some() {
            self.hardware.raise(self.io, self.transport)
        } else {
            self.hardware.restore(self.io, self.transport)
        }
    }
}

struct PmuIo<'a, 'b> {
    aperture: &'a mut Aperture<'b>,
    framebuffer: Framebuffer,
    tables: &'a [u8],
    saved_gating: [u32; GATING_REGISTERS.len()],
    clock: LinuxClock,
}

impl PmuIo<'_, '_> {
    fn note(&self, stage: u32, value: u32) {
        unsafe { nv_rs_bringup_note(self.aperture.guard.pci_token(), stage, value) }
    }

    fn log_fan_dry_run(
        &self, pci_id: u32, pwm_cfg0: u32, therm_ref: u32, class_id: u8, surface_offset: u32,
        bytes: &[u8],
    ) {
        unsafe {
            nv_rs_fan_dry_run_log(
                self.aperture.guard.pci_token(),
                pci_id,
                pwm_cfg0,
                therm_ref,
                class_id,
                surface_offset,
                bytes.as_ptr(),
                bytes.len(),
            );
        }
    }

    fn register(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.aperture.guard.read(offset).map_err(|_| IO_ERROR)
    }

    fn write_register(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.aperture
            .guard
            .write(offset, value)
            .map_err(|_| IO_ERROR)
    }

    fn now(&mut self) -> Result<u64, NvStatus> {
        Ok(self.clock.monotonic_ns())
    }

    fn timeout(&mut self, started: u64) -> Result<NvStatus, NvStatus> {
        if self.clock.monotonic_ns().wrapping_sub(started) >= DEADLINE_NS {
            Ok(pmu_ls_start::TIMEOUT)
        } else {
            Ok(NvStatus::OK)
        }
    }

    fn stop(&mut self, transport: &mut pmu_fbq::Transport, reset: bool) -> Result<(), NvStatus> {
        if transport.is_ready() && !reset {
            self.detach(transport)?;
        } else {
            self.stop_partial_start()?;
        }
        for (register, value) in GATING_REGISTERS.into_iter().zip(self.saved_gating) {
            self.write_register(register, value)?;
            if self.register(register)? != value {
                return Err(IO_ERROR);
            }
        }
        Ok(())
    }

    #[inline(never)]
    fn register_acr_region(&mut self, transport: &mut pmu_fbq::Transport) -> Result<(), NvStatus> {
        // _nv016743rm registers the WPR header at region 1, offset 0
        // before its first Falcon bootstrap request.
        let status = transport.register_region(self, (1, 0))?;
        self.note(0x4c47_0185, status.0);
        if status == NvStatus::OK {
            Ok(())
        } else {
            Err(status)
        }
    }

    #[inline(never)]
    fn bootstrap_sec2(&mut self, transport: &mut pmu_fbq::Transport) -> Result<(), NvStatus> {
        // _nv016743rm uses function 2 with reset set after registering the
        // signed WPR. The ACR owner resets SEC2 during rollback.
        let mut request = pmu_fbq::bootstrap_request(pmu_fbq::FALCON_SEC2, true);
        let status = transport.execute(self, &mut request)?;
        self.note(0x4c47_0186, status.0);
        if status != NvStatus::OK {
            return Err(status);
        }
        let cpuctl = self.register(SEC2 + 0x100)?;
        let sctl = self.register(SEC2 + 0x240)?;
        self.note(0x4c47_0187, cpuctl);
        self.note(0x4c47_0188, sctl);
        if sctl & 3 != 1 {
            return Err(INVALID_STATE);
        }
        Ok(())
    }

    #[inline(never)]
    fn wait_for_ltc_slices(&mut self) -> Result<(), NvStatus> {
        use nv_rs_core::gpu::pmu_level::{
            LTC_BASE, LTC_BROADCAST, LTC_COMMAND, LTC_COUNT, LTC_OBJECTS, LTC_SLICES,
            LTC_SLICE_STATUS, LTC_SLICE_STRIDE, LTC_STRIDE,
        };
        use super::{read_pri_status, wait_register};

        let guard = &mut *self.aperture.guard;
        let count = read_pri_status(guard, LTC_COUNT).map_err(|_| IO_ERROR)? & 0x1f;
        if count == 0 || count > LTC_OBJECTS {
            return Err(INVALID_STATE);
        }
        const CLEAN: u32 = 1;
        guard.write(LTC_BROADCAST + LTC_COMMAND, CLEAN).map_err(|_| IO_ERROR)?;
        for ltc in 0..count {
            let base = LTC_BASE + ltc * LTC_STRIDE;
            let slices = read_pri_status(guard, base + LTC_SLICES).map_err(|_| IO_ERROR)? >> 28;
            for slice in 0..slices {
                wait_register(guard, base + LTC_SLICE_STATUS + slice * LTC_SLICE_STRIDE,
                    |value| value & CLEAN == 0)
                    .map_err(|error| if error == -110 { pmu_ls_start::TIMEOUT } else { IO_ERROR })?;
            }
        }
        Ok(())
    }

    #[inline(never)]
    fn detach(&mut self, transport: &mut pmu_fbq::Transport) -> Result<(), NvStatus> {
        // The session owns the framebuffer range. Leave
        // the firmware transport available until it acknowledges detach.
        self.flush_instance()?;
        // GP107 selects gp102_ltc, which uses gf100_ltc_flush in Nouveau.
        self.write_register(LTC_FLUSH, 1)?;
        super::wait_register(self.aperture.guard, LTC_FLUSH, |value| value & 3 == 0).map_err(
            |error| {
                if error == -110 {
                    pmu_ls_start::TIMEOUT
                } else {
                    IO_ERROR
                }
            },
        )?;
        self.wait_for_ltc_slices()?;
        if !pmu_unload::detach(self, transport)? {
            return Err(INVALID_STATE);
        }
        self.note(0x4c47_0182, 1);
        self.write_register(pmu_ls_start::IRQMCLR, pmu_unload::MESSAGE_INTERRUPT)?;
        // The firmware can still be retiring its last access after sending
        // the detach event. Keep its mapping until both checks settle.
        for (register, mask) in [
            (pmu_irq_service::IRQMASK, pmu_unload::MESSAGE_INTERRUPT),
            (pmu_ls_start::IDLESTATE, 0xffff),
        ] {
            super::wait_register(self.aperture.guard, register, |value| value & mask == 0)
                .map_err(|error| {
                    if error == -110 {
                        pmu_ls_start::TIMEOUT
                    } else {
                        IO_ERROR
                    }
                })?;
        }
        let status = pmu_ls_start::unbind(
            self,
            &pmu_ls_start::UnbindInputs {
                gpu_917: false,
                gpu_918: 0,
                gpu_926: false,
                falcon_3af: false,
                mode: 1,
            },
        )?;
        if status != NvStatus::OK {
            return Err(status);
        }
        if self.register(pmu_ls_start::REG_10A050)? != 0 {
            return Err(INVALID_STATE);
        }
        self.note(0x4c47_0183, 1);
        Ok(())
    }

    fn stop_partial_start(&mut self) -> Result<(), NvStatus> {
        // The session owns the Falcon. Mask host delivery and reset while
        // every address the Falcon could reach remains reserved.
        let masked = self.write_register(pmu_ls_start::IRQMCLR, pmu_ls_start::IRQMCLR_ALL);
        let reset = reset_falcon(self.aperture.guard, PMU).map_err(|error| {
            if error == -110 {
                pmu_ls_start::TIMEOUT
            } else {
                IO_ERROR
            }
        });
        masked.and(reset)?;
        self.write_register(pmu_ls_start::IRQMCLR, pmu_ls_start::IRQMCLR_ALL)?;
        let irq_mask = super::read_pri_status(self.aperture.guard, pmu_irq_service::IRQMASK)
            .map_err(|_| IO_ERROR)?;
        let idle = super::read_pri_status(self.aperture.guard, pmu_ls_start::IDLESTATE)
            .map_err(|_| IO_ERROR)?;
        if irq_mask & pmu_ls_start::IRQMCLR_ALL != 0 || idle & 0xffff != 0 {
            return Err(INVALID_STATE);
        }
        Ok(())
    }

    fn flush_instance(&mut self) -> Result<(), NvStatus> {
        // Drain CPU writes through PRAMIN before asking the GPU to flush its
        // bus. NVIDIA's _nv052304rm also flushes the GPU bus before binding the
        // PMU instance, so the Falcon sees the published framebuffer words.
        fence(Ordering::SeqCst);
        self.aperture
            .read(self.framebuffer.instance + 0x200)
            .map_err(|_| IO_ERROR)?;
        self.write_register(BUS_FLUSH, 1)?;
        super::wait_register(self.aperture.guard, BUS_FLUSH, |value| value & 3 == 0).map_err(
            |error| {
                if error == -110 {
                    pmu_ls_start::TIMEOUT
                } else {
                    IO_ERROR
                }
            },
        )?;
        Ok(())
    }
}

impl nv_rs_core::gpu::registers::RegisterIo for PmuIo<'_, '_> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.register(offset)
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.write_register(offset, value)
    }
}

impl gr_level::FuseDiagnostics for PmuIo<'_, '_> {
    fn jtag_asserted(&mut self) -> Result<(), NvStatus> {
        self.note(0x4c47_00d9, 1);
        Ok(())
    }
}

impl pmu_ls_start::Io for PmuIo<'_, '_> {
    type Timeout = u64;

    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.register(offset)
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.write_register(offset, value)
    }

    fn timeout_start(&mut self) -> Result<Self::Timeout, NvStatus> {
        self.now()
    }

    fn timeout_check(&mut self, started: &mut u64, _line: u32) -> Result<NvStatus, NvStatus> {
        self.timeout(*started)
    }

    fn gpu_section(&mut self, _begin: bool) -> Result<(), NvStatus> {
        // The caller holds the register lease throughout the operation.
        Ok(())
    }

    fn feature_state(&mut self, feature: u32, engine: u32) -> Result<u32, NvStatus> {
        if engine != pmu_ls_start::PMU_ENGINE {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        // NVIDIA's GP107 driver reapplies the enabled profiles on each reset and after
        // start. The session has no persistent RM policy object.
        if matches!(
            feature,
            pmu_ls_start::FEATURE_FIRST | pmu_ls_start::FEATURE_SECOND
        ) {
            Ok(0)
        } else {
            Err(NvStatus::NOT_SUPPORTED)
        }
    }

    fn record_feature(&mut self, feature: u32, engine: u32, enabled: bool) -> Result<(), NvStatus> {
        if engine == pmu_ls_start::PMU_ENGINE
            && matches!(
                feature,
                pmu_ls_start::FEATURE_FIRST | pmu_ls_start::FEATURE_SECOND
            )
            && enabled
        {
            Ok(())
        } else {
            Err(NvStatus::NOT_SUPPORTED)
        }
    }

    fn vbios_slot_238(&mut self, _argument: u32) -> Result<u32, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }

    fn gcx_slot_30(&mut self) -> Result<NvStatus, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }

    fn page_size(&mut self, memory: pmu_ls_start::Memory) -> Result<NvStatus, NvStatus> {
        Ok(if memory == pmu_ls_start::Memory::Surface {
            NvStatus::OK
        } else {
            NvStatus::NOT_SUPPORTED
        })
    }

    fn address_space_map(
        &mut self,
        memory: pmu_ls_start::Memory,
    ) -> Result<Result<u64, NvStatus>, NvStatus> {
        if memory != pmu_ls_start::Memory::Surface {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        write_image(
            self.aperture,
            self.framebuffer.instance + PAGE,
            self.tables
                .get(PAGE as usize..(2 * PAGE) as usize)
                .ok_or(INVALID_STATE)?,
        )
        .map_err(|_| IO_ERROR)?;
        Ok(Ok(gp107_pmu_init::SURFACE_VA))
    }

    fn instance_block_init(&mut self) -> Result<NvStatus, NvStatus> {
        write_image(
            self.aperture,
            self.framebuffer.instance,
            self.tables.get(..PAGE as usize).ok_or(INVALID_STATE)?,
        )
        .map_err(|_| IO_ERROR)?;
        Ok(NvStatus::OK)
    }

    fn bus_flush(&mut self) -> Result<(), NvStatus> {
        self.flush_instance()
    }

    fn surface_store_address(&mut self, address: u64) -> Result<bool, NvStatus> {
        if address != self.framebuffer.surface {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        write_image(
            self.aperture,
            self.framebuffer.instance + 2 * PAGE,
            self.tables
                .get((2 * PAGE) as usize..)
                .filter(|bytes| !bytes.is_empty())
                .ok_or(INVALID_STATE)?,
        )
        .map_err(|_| IO_ERROR)?;
        // The Falcon was bound before these directories and PTEs were
        // installed. Flush the CPU writes and invalidate this GP100 PDB
        // before the PMU can fetch or DMA through the new mapping.
        self.flush_instance()?;
        super::invalidate_context_table(
            self.aperture.guard,
            self.framebuffer.instance + PAGE,
            false,
        )
        .map_err(|error| {
            if error == -110 {
                pmu_ls_start::TIMEOUT
            } else {
                IO_ERROR
            }
        })?;
        write_image(
            self.aperture,
            address + pmu_ls_start::SURFACE_ADDRESS_OFFSET,
            &address.to_le_bytes(),
        )
        .map_err(|_| IO_ERROR)?;
        self.flush_instance()?;
        Ok(true)
    }

    fn clock_frequency_khz(&mut self) -> Result<Result<u32, NvStatus>, NvStatus> {
        pmu_level::clock_domain_13_khz(self, false, false)
    }

    fn fuse_slot_150(&mut self) -> Result<(NvStatus, bool), NvStatus> {
        pmu_level::fuse_slot_150(self, false, false, true)
    }

    fn state_dump(&mut self) -> Result<(), NvStatus> {
        self.note(0x4c47_00da, 1);
        Ok(())
    }
}

impl pmu_fbq::Io for PmuIo<'_, '_> {
    type Timeout = u64;

    fn note(&mut self, code: u32, value: u32) {
        PmuIo::note(self, code, value)
    }

    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.register(offset)
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.write_register(offset, value)
    }

    fn surface_read(&mut self, offset: u32, out: &mut [u8]) -> Result<(), NvStatus> {
        if offset % 4 != 0
            || out.len() % 4 != 0
            || u64::from(offset) + out.len() as u64 > u64::from(gp107_pmu_init::SURFACE_BYTES)
        {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        super::read_snapshot(
            self.aperture,
            self.framebuffer.surface + u64::from(offset),
            out,
        )
        .map_err(|_| IO_ERROR)
    }

    fn surface_write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), NvStatus> {
        if offset % 4 != 0
            || bytes.len() % 4 != 0
            || u64::from(offset) + bytes.len() as u64 > u64::from(gp107_pmu_init::SURFACE_BYTES)
        {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        write_image(
            self.aperture,
            self.framebuffer.surface + u64::from(offset),
            bytes,
        )
        .map_err(|_| IO_ERROR)
    }

    fn surface_write_command(
        &mut self,
        offset: u32,
        header: &[u8; pmu_fbq::REQUEST_OFFSET as usize],
        request: &[u8],
    ) -> Result<(), NvStatus> {
        let length = header.len() + request.len();
        if length > pmu_fbq::COMMAND_ELEMENT as usize
            || request.len() % 4 != 0
            || u64::from(offset) + u64::from(pmu_fbq::COMMAND_ELEMENT)
                > u64::from(gp107_pmu_init::SURFACE_BYTES)
        {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let surface_base = self.framebuffer.surface;
        self.aperture
            .with_pramin(|ap| {
                write_image(ap, surface_base + u64::from(offset), header)?;
                write_image(
                    ap,
                    surface_base + u64::from(offset) + header.len() as u64,
                    request,
                )?;
                for remaining in (length as u32..pmu_fbq::COMMAND_ELEMENT).step_by(4) {
                    let address = surface_base + u64::from(offset + remaining);
                    ap.write(address, 0)?;
                }
                Ok(())
            })
            .map_err(|_| IO_ERROR)?;
        Ok(())
    }

    fn bus_flush(&mut self) -> Result<(), NvStatus> {
        self.flush_instance()
    }

    fn timeout_start(&mut self) -> Result<Self::Timeout, NvStatus> {
        self.now()
    }

    fn timeout_check(&mut self, started: &mut u64, _line: u32) -> Result<NvStatus, NvStatus> {
        self.timeout(*started)
    }

    fn interrupt_pass(&mut self) -> Result<bool, NvStatus> {
        // Poll the real Falcon interrupt under the exclusive register lease.
        // pmu_irq_service tests the local destination and mask before consuming it.
        // BIT_MESSAGE_PASCAL is included so that a Pascal PMU setting the vendor's bit (0x8) still
        // causes a pass; the pass itself decides what that bit means (A107).
        Ok(self.register(pmu_irq_service::IRQSTAT)?
            & (pmu_irq_service::BIT_MESSAGE
                | pmu_irq_service::BIT_MESSAGE_PASCAL
                | pmu_irq_service::BIT_HALT
                | pmu_irq_service::BIT_EXTERNAL_ERROR)
            != 0)
    }

    fn init_done(&mut self) -> Result<(), NvStatus> {
        let magic = self
            .aperture
            .read(self.framebuffer.surface + BUILD_MAGIC_OFFSET)
            .map_err(|_| IO_ERROR)?;
        self.note(0x4c47_00db, magic);
        Ok(())
    }

    fn gpu_section(&mut self, _begin: bool) -> Result<(), NvStatus> {
        Ok(())
    }

    fn falcon_lookup(&mut self, _falcon: u32) -> Result<Option<bool>, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }

    fn event_time(&mut self) -> Result<u32, NvStatus> {
        Ok(self.clock.monotonic_ns() as u32)
    }

    fn event(
        &mut self,
        _handler: Option<&'static pmu_events::Handler>,
        message: &[u8; pmu_fbq::MESSAGE_ELEMENT as usize],
    ) -> Result<NvStatus, NvStatus> {
        // The transport handles the detach completion. The probe owns no
        // other PMU clients and records their events without acting on them.
        self.note(
            0x4c47_0184,
            u32::from(message[5]) << 8 | u32::from(message[6]),
        );
        Ok(NvStatus::OK)
    }

    fn state_dump(&mut self, _kind: u32) -> Result<(), NvStatus> {
        Err(IO_ERROR)
    }

    fn halted(&mut self) -> Result<(), NvStatus> {
        // The PMU stopped. Semantics are unchanged - a halted PMU is not a recoverable reply, so the
        // caller still sees INVALID_STATE - but the evidence is recorded. Two things this deliberately
        // does *not* claim: CPUCTL has no documented "reason" field (two independent reviews; the stall
        // reason lives in the firmware's own crash record or in MAILBOX/OS), and BOOTVEC is the boot
        // vector, not the current program counter.
        let cpuctl = self.register(pmu_ls_start::CPUCTL).unwrap_or(0xffff_ffff);
        let bootvec = self.register(pmu_ls_start::BOOTVEC).unwrap_or(0xffff_ffff);
        let os = self.register(pmu_ls_start::OS).unwrap_or(0xffff_ffff);
        let mail0 = self.register(pmu_ls_start::MAILBOX0).unwrap_or(0xffff_ffff);
        let mail1 = self.register(pmu_ls_start::MAILBOX0 + 4).unwrap_or(0xffff_ffff);
        let irq = self.register(0x0010_a008).unwrap_or(0xffff_ffff);
        // 02da engine reset status: nonzero means a watchdog/reset fired - fatal, not a refusal.
        // 02db/02dc HPQ head and tail: did the PMU consume the element at all? Consumed without
        // output means it died executing the command; unconsumed means it died on the doorbell or
        // queue path - the discriminator the review asked for.
        let engine = self.register(0x0010_a3c4).unwrap_or(0xffff_ffff);
        // W56: the consumption question must be asked of the registers the vendor actually uses. The
        // stock trace writes 0x10a4a0 26 times as a 4-bit counter wrapping at 16 and never writes
        // 0x10a800, so these three notes previously sampled a dead register (0xbadf5040).
        let hpq_head = self.register(pmu_fbq::PASCAL_HPQ_HEAD).unwrap_or(0xffff_ffff);
        let lpq_head = self.register(pmu_fbq::PASCAL_LPQ_HEAD).unwrap_or(0xffff_ffff);
        let msgq_head = self.register(pmu_fbq::MSGQ_HEAD).unwrap_or(0xffff_ffff);
        self.note(0x4c47_02d4, cpuctl);
        self.note(0x4c47_02d5, bootvec);
        self.note(0x4c47_02d6, os);
        self.note(0x4c47_02d7, mail0);
        self.note(0x4c47_02d8, mail1);
        self.note(0x4c47_02d9, irq);
        self.note(0x4c47_02da, engine);
        self.note(0x4c47_02db, hpq_head);
        self.note(0x4c47_02dc, lpq_head);
        self.note(0x4c47_02dd, msgq_head);
        let msgq_tail = self.register(pmu_fbq::MSGQ_TAIL).unwrap_or(0xffff_ffff);
        self.note(0x4c47_02e6, msgq_tail);
        // W77: full sweep of the falcon host block 0x10a000..0x10a1fc at the halt (128 registers,
        // codes 0x4c47_0400..0x4c47_047f). The falcon is stopped, so the state is stable, and the
        // firmware reading predicts 0x10a138 is the interrupt handler's IO target (A143). Read-only.
        for index in 0..128u32 {
            let value = self.register(0x0010_a000 + index * 4).unwrap_or(0xffff_ffff);
            self.note(0x4c47_0400 + index, value);
        }
        // W88/W89: the firmware's command-dispatch table lives in DMEM at 0x206c (20-byte entries);
        // an empty entry for our command type makes 0x2704 return 0 and the main loop exit (A153).
        // Dump the table region at the halt through the falcon DMEM window (DATA_INDEX 0x10a1c0,
        // DATA 0x10a1c4) - read-only, and the falcon is stopped so the state is stable.
        // W91a: the full 16 x 20-byte table spans 0x206c..0x21ac; the first dump covered only
        // 0x2060..0x2100 (entries 0..7) and the one known writer (0xed88) lands at 0x2134..0x2138
        // (entry 10). Dump 0x2000..0x2200 (128 words, codes 0x4c47_0480..0x4c47_04ff).
        for index in 0..128u32 {
            let addr = 0x2000 + index * 4;
            let _ = self.write_register(0x0010_a1c0, addr);
            let value = self.register(0x0010_a1c4).unwrap_or(0xffff_ffff);
            self.note(0x4c47_0480 + index, value);
        }
        // W94: the second 16-entry table at 0x24a6 (6-byte records) plus the 0x2488 structure beside
        // it have never been observed; dump 0x2400..0x2600 (128 words) into a second code block.
        for index in 0..128u32 {
            let addr = 0x2400 + index * 4;
            let _ = self.write_register(0x0010_a1c0, addr);
            let value = self.register(0x0010_a1c4).unwrap_or(0xffff_ffff);
            self.note(0x4c47_0500 + index, value);
        }
        // W104 (read-only): W103a located the new refusal inside firmware function file-0x5ee5.
        // Its first check dereferences the element's u32 at bytes 4-7 as a heap handle P and
        // requires D[P+8] == P + 0xc - a self-describing node the boot dance (or queue setup)
        // must have built: stock's three commands (P = 0x34) validate D[0x3c] == 0x40, while our
        // 0x720 demands D[0x728] == 0x72c. The rest of the function dispatches element byte 1
        // through a runtime table at DMEM 0xdf1 -> vtable 0x1318 (global 0x1178 nearby); nothing
        // in the image writes them. Dump the fixed regions and walk one pointer chain (g =
        // D[0x1178], o = D[g+4]) so the data names the structures for us. DMEM is 64 KiB; bogus
        // pointers are refused. No writes, no behaviour change - pure observation.
        for (base, first, count) in [
            (0x0d80u32, 0x4c47_0600u32, 64u32),
            (0x1100, 0x4c47_0640, 64),
            (0x1300, 0x4c47_0680, 64),
            (0x0600, 0x4c47_06c0, 64),
            (0x0000, 0x4c47_0750, 16),
            (0x0700, 0x4c47_0760, 64),
            (0x2e00, 0x4c47_07a0, 64),
            (0x0480, 0x4c47_07e0, 48),
        ] {
            for index in 0..count {
                let _ = self.write_register(0x0010_a1c0, base + index * 4);
                let value = self.register(0x0010_a1c4).unwrap_or(0xffff_ffff);
                self.note(first + index, value);
            }
        }
        let _ = self.write_register(0x0010_a1c0, 0x1178);
        let g = self.register(0x0010_a1c4).unwrap_or(0xffff_ffff);
        self.note(0x4c47_0700, g);
        if g < 0x0001_0000 {
            for index in 0..32u32 {
                let _ = self.write_register(0x0010_a1c0, g + index * 4);
                let value = self.register(0x0010_a1c4).unwrap_or(0xffff_ffff);
                self.note(0x4c47_0710 + index, value);
            }
            let _ = self.write_register(0x0010_a1c0, g + 4);
            let o = self.register(0x0010_a1c4).unwrap_or(0xffff_ffff);
            self.note(0x4c47_0701, o);
            if o < 0x0001_0000 {
                for index in 0..32u32 {
                    let _ = self.write_register(0x0010_a1c0, o + index * 4);
                    let value = self.register(0x0010_a1c4).unwrap_or(0xffff_ffff);
                    self.note(0x4c47_0730 + index, value);
                }
            }
        }
        Err(INVALID_STATE)
    }
}
