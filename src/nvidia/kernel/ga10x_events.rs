//! RM events from the engines' non-stall interrupts, for GA10x GPUs and for nvdriver's GV100.
//!
//! libcuda waits for GPU work on RM events: an OS-event file it registered for a subdevice notifier (GR0, a copy
//! engine) gets a dataless event when the engine's non-stall interrupt fires (NVIDIA: `kgraphicsServiceNotification
//! Interrupt`, `kceNonstallIntrService` -> `engineNonStallIntrNotify` -> `nv_post_event`). Without it, blocking-sync
//! waits end only at libcuda's 100 ms fallback.
//!
//! GA10x: NVIDIA's kernel side clears the engine's LEAF bit (`intrClearLeafVector`:
//! `NV_VIRTUAL_FUNCTION_PRIV_CPU_INTR_LEAF(v / 32)` = bit v % 32, write 1 to clear), re-arms the top level
//! (`intrRetriggerTopLevel`: the subtree's TOP_EN cleared and set again, so whatever is still pending re-asserts),
//! and on Turing–Ada single-MSI writes `NV_PCFG + NV_XVE_CYA_2` (`0x0008_8704 = 0`, `kbifRearmMSI_GM107` /
//! `unix_intr.c:586-596`) to release the XVE MSI latch. The handler uses up to eight MSI-X vectors, falling back
//! to MSI and then INTx. The GR0 / CE non-stall vectors come from GSP-RM's kernel interrupt table.
//!
//! GV100: the engines' non-stall interrupts are the PMC non-stall tree (`NV_PMC_INTR(1)` 0x104, enables set 0x164 /
//! clear 0x184), one bit per engine as `NV_PTOP_DEVICE_INFO` gives it (nouveau `gk104_top_parse`). Sources: GR
//! 0x400120 bit 1, each copy engine's `CE_INTR_STATUS` 0x104410 + 0x80 i bit 1 (write 1 to clear), and PFIFO 0x2100
//! bit 31, a channel's own interrupt method (stock 580.178.04's GV100 code `_nv028247rm`, run offline). The MSI re-arms by
//! `NV_XVE` 0x88704 = 0 (nouveau `gp100_pci_msi_rearm`). The callbacks wrap nvdriver's own (`LIVE_IRQ_OPS`) on the
//! GPU's one MSI when `live_pci_irq` is on, or run alone on its cold IRQ owner when it is off.
//!
//! The top halves only read and clear interrupt registers; the posting runs in the IRQ thread, where it tries the
//! RM API node's lock (rmapi_node.c `nv_rs_rmapi_engine_events`) and never waits for it. When the node stays busy
//! past the thread's tries, a deferred work item (rmapi_node.c `nv_rs_rmapi_engine_events_later`) posts what is
//! still pending once the lock is free ([`retry`]), so delivery never waits for another interrupt.
#[cfg_attr(any(test, feature = "host"), allow(unused_imports))]
use core::ffi::{c_ulong, c_void};
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};

use crate::ga10x::Ga10xGpu;
use crate::ga10x_gsp::{self, EINVAL, ENODEV};
use crate::irq::{IrqCallbacks, HANDLED, INTX, MSI, MSIX, NONE, WAKE_THREAD};
use nv_rs_core::fifo::load::INTERRUPT as PFIFO_INTR_0;
use nv_rs_core::gpu::bar0_poll::is_pri_fault_word;
use nv_rs_core::gpu::intr_routing::{rate_tick, Routing};
use nv_rs_core::gpu::gv100_irq_service::{PFIFO_INTR_0_CHANNEL_INTR, PMC_BIT_PFIFO};
use nv_rs_core::gpu::chip_arch::{
    execute_ga10x_top, BootId, Ga10xTopBus, Ga10xTopConfig, GspSingleMsiPolicy, Leaf0Masks,
    PDISP_FE_INTR_RETRIGGER_LOW,
};
use nv_rs_core::gpu::display::display_channels::DispIrqEventKind;
use nv_rs_core::gpu::{ga10x_gsp as fw, gp104_nonstall, gv100::nonstall};

unsafe extern "C" {
    fn nv_rs_irq_prepare(
        pci: *mut c_void,
        allowed: u32,
        max_vectors: u32,
        ops: *const IrqCallbacks,
        ctx: *mut c_void,
        out: *mut *mut c_void,
    ) -> i32;
    fn nv_rs_irq_bind(irq: *mut c_void, ops: *const IrqCallbacks, ctx: *mut c_void) -> i32;
    fn nv_rs_irq_arm(irq: *mut c_void) -> i32;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_irq_arm_with(
        irq: *mut c_void,
        bound: unsafe extern "C" fn(*mut c_void) -> i32,
        unmask: unsafe extern "C" fn(*mut c_void) -> i32,
    ) -> i32;
    fn nv_rs_irq_quiesce(irq: *mut c_void) -> i32;
    fn nv_rs_irq_close(irq: *mut c_void) -> i32;
    fn nv_rs_irq_close_lost(irq: *mut c_void) -> i32;
    fn nv_rs_irq_mode(irq: *const c_void) -> u32;
    fn nv_rs_pci_read32_irq(pci: *mut c_void, offset: u64, value: *mut u32) -> i32;
    fn nv_rs_pci_write32_irq(pci: *mut c_void, offset: u64, value: u32) -> i32;
    fn nv_rs_pci_disp_irq_lock(pci: *mut c_void) -> usize;
    fn nv_rs_pci_disp_irq_unlock(pci: *mut c_void, flags: usize);
    fn nv_rs_pci_fifo_irq_lock(pci: *mut c_void) -> usize;
    fn nv_rs_pci_fifo_irq_unlock(pci: *mut c_void, flags: usize);
    fn nv_rs_rmapi_engine_events(gpu: u32, mask: u32) -> i32;
    fn nv_rs_rmapi_engine_events_later();
    fn nv_rs_ga10x_events_enabled() -> bool;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_rmapi_fast_post_nonstall(gpu: u32, mask: u32) -> u32;
    #[cfg(not(any(test, feature = "host")))]
    fn nv_rs_kcb_lock_acquire() -> c_ulong;
    #[cfg(not(any(test, feature = "host")))]
    fn nv_rs_kcb_lock_release(flags: c_ulong);
    fn nv_rs_current_thread_token() -> u64;
}

#[inline(always)]
fn current_thread_token() -> u64 {
    // SAFETY: `nv_rs_current_thread_token` is provided by `thread_adapter.c` (and the
    // kernel-unit C shim) and only reads the calling thread's identity pointer (`current`).
    unsafe { nv_rs_current_thread_token() }
}

struct DispIrqGuard {
    pci: *mut c_void,
    flags: usize,
}

impl DispIrqGuard {
    #[inline]
    fn acquire(pci: *mut c_void) -> Self {
        if pci.is_null() {
            return Self { pci, flags: 0 };
        }
        // SAFETY: `pci` is a live `nv_rs_pci` lease retained by the owning `Events`
        // until IRQs are closed and readers drained; `disp_irq` is an innermost raw
        // spinlock (`raw_spin_lock_irqsave`) safe in hard-IRQ and process contexts.
        let flags = unsafe { nv_rs_pci_disp_irq_lock(pci) };
        Self { pci, flags }
    }
}

impl Drop for DispIrqGuard {
    #[inline]
    fn drop(&mut self) {
        if !self.pci.is_null() {
            // SAFETY: `self.flags` was returned by the matching `nv_rs_pci_disp_irq_lock`
            // on this still-live `pci` lease, and `DispIrqGuard` drops before release.
            unsafe { nv_rs_pci_disp_irq_unlock(self.pci, self.flags) };
        }
    }
}

#[inline]
pub(crate) fn spin_then_sleep_pause(spins: &mut u32) {
    if *spins < 64 {
        *spins += 1;
        core::hint::spin_loop();
    } else {
        #[cfg(not(any(test, feature = "host", nv_rs_edu_guest)))]
        crate::ga10x_gsp::sleep_us(20);
        #[cfg(any(test, feature = "host", nv_rs_edu_guest))]
        core::hint::spin_loop();
    }
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn fast_post_nonstall(gpu: u32, mask: u32) -> u32 {
    // SAFETY: `nv_rs_rmapi_fast_post_nonstall` is provided by the C shim and safe to call from IRQ context.
    let remaining = unsafe { nv_rs_rmapi_fast_post_nonstall(gpu, mask) };
    // Pair with the registering thread's fence before its second semaphore load.
    core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
    if crate::gsp_route::fast_semsurf_has_waiters() {
        mask
    } else {
        remaining
    }
}

#[cfg(nv_rs_edu_guest)]
pub(crate) fn fast_post_nonstall(_gpu: u32, mask: u32) -> u32 {
    mask
}

/// Event slots (fit in `u32` pending bitmask; REA-verified against 580.196.07 `nv-kernel.o_binary`
/// `gkflcnServiceNotificationInterrupt_IMPL` `0x1be430`, `ksec2ServiceNotificationInterrupt_IMPL` `0x2bd2d0`,
/// and `eventGetEngineTypeFromSubNotifyIndex` `0x329820`):
/// - `0` = GR0 (`MC_ENGINE_IDX_GR0` `0x54` / `NV2080_NOTIFIERS_GR0` `0x0c`)
/// - `1..=10` = CE0..9 (`MC_ENGINE_IDX_CE0..9` `0x0f..=0x18` / `NV2080_NOTIFIERS_CE0..9` `0x17..=0x20`)
/// - `11` = GSP stall (`MC_ENGINE_IDX_GSP` `0x32`, MSGQ async events)
/// - `12` = Display stall (`MC_ENGINE_IDX_DISP` `0x02` / `DISP_LOW` `0xb1` on R580, `0xb5` on GMCAPI/R620, head VBLANK timing)
/// - `13..=20` = NVDEC0..7 (`MC_ENGINE_IDX_NVDEC0..7` `0x41..=0x48` / `NV2080_NOTIFIERS_NVDEC0..7` `0x0e..=0x15`)
/// - `21..=24` = NVENC0..3 (`MC_ENGINE_IDX_MSENC0..3` `0x26..=0x29` / `NV2080_NOTIFIERS_MSENC0..2` `0x26..=0x28`, `MSENC3` `0xb7`)
/// - `25` = NVJPG0 (`MC_ENGINE_IDX_NVJPG0` `0x33` / `NV2080_NOTIFIERS_NVJPG0` `0x7e`)
/// - `26` = OFA0 (`MC_ENGINE_IDX_OFA0` `0x51` / `NV2080_NOTIFIERS_OFA0` `0x99`)
/// - `27` = SEC2 (`MC_ENGINE_IDX_SEC2` `0x2f` / `NV2080_NOTIFIERS_SEC2` `0x73`)
/// - `28` = FIFO/HOST (`MC_ENGINE_IDX_FIFO` `0x04` / `NV2080_NOTIFIERS_FIFO_EVENT_MTHD` `0x23`)
pub(crate) const SLOTS: usize = 29;
pub(crate) const SLOT_GSP: usize = 11;
pub(crate) const SLOT_DISP: usize = 12;
const SLOT_NVDEC0: usize = 13;
const SLOT_NVENC0: usize = 21;
const SLOT_NVJPG0: usize = 25;
const SLOT_OFA0: usize = 26;
const SLOT_SEC2: usize = 27;
const SLOT_FIFO: usize = 28;

/// Snapshot of deferred modeset IRQ work (vblank heads + hotplug masks) for one GPU,
/// collected under `nv_rs_rmapi_lock` and dispatched outside it.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct PendingModeset {
    pub gpu_id: u32,
    pub vblank_heads: u32,
    pub plug_mask: u32,
    pub unplug_mask: u32,
    /// Per head in `vblank_heads`, the edge count taken with its bit (`Events::vblank_pending_edges`; 0: none).
    pub vblank_edges: [u64; MAX_DISP_HEADS as usize],
}
// `struct nv_rs_pending_modeset` in rmapi_node.c
const _: () = assert!(core::mem::size_of::<PendingModeset>() == 48);

/// Deferred `NV01_EVENT_KERNEL_CALLBACK` (`0x78`) / `EX` (`0x7e`) invocation decoded from
/// GSP `EVENT_POST_EVENT` (`0x1003`) or GA10x display `AWAKEN`/`WIN_SEM`/`RG_SEM` interrupts
/// under `nv_rs_rmapi_lock` and invoked after lock release.
#[derive(Clone, Copy, Default, PartialEq)]
pub(crate) struct PendingKernelCb {
    pub gpu: u32,
    pub client: u32,
    pub class: u32,
    pub h_event: u32,
    pub data: u32,
    pub status: u32,
    pub callback_fn: u64,
    pub callback_arg: u64,
    pub ev_data: [u32; 2],
    pub ev_data_words: u8,
}

const KERNEL_CB_RING: usize = 512;
const SEMSURF_CB_RING: usize = 1024;

/// RAII guard for a single reserved slot in a [`KcbQueue`].
///
/// Dropping the guard without calling [`Self::commit`] releases the reservation via
/// [`KcbQueue::release_reserve`]. Calling [`Self::commit`] atomically consumes the
/// reservation and enqueues the callback via [`KcbQueue::queue_reserved`].
#[allow(dead_code)]
pub(crate) struct KernelCbReservation<'a, const N: usize = KERNEL_CB_RING>(&'a KcbQueue<N>);

impl<const N: usize> KernelCbReservation<'_, N> {
    /// Consumes this reservation and queues `cb` atomically via [`KcbQueue::queue_reserved`].
    /// Returns `true` if `cb` was queued, or `false` if the queue was stopped.
    #[allow(dead_code)]
    pub(crate) fn commit(self, cb: PendingKernelCb) -> bool {
        let queue = self.0;
        core::mem::forget(self);
        queue.queue_reserved(cb)
    }
}

impl<const N: usize> Drop for KernelCbReservation<'_, N> {
    fn drop(&mut self) {
        self.0.release_reserve();
    }
}

fn rd(pci: *mut c_void, a: u32) -> u32 {
    let mut v = u32::MAX;
    unsafe { nv_rs_pci_read32_irq(pci, u64::from(a), &mut v) };
    v
}

fn wr_rc(pci: *mut c_void, a: u32, v: u32) -> i32 {
    // SAFETY: `pci` is the live adapter pointer supplied by the caller under its IRQ/events lifetime.
    unsafe { nv_rs_pci_write32_irq(pci, u64::from(a), v) }
}

fn wr(pci: *mut c_void, a: u32, v: u32) {
    let _ = wr_rc(pci, a, v);
}

// Separate from `fifo_ids::Lock` which borrows a `GpuLease`; hardirq/IRQ-owner callbacks hold only `*mut c_void`.
struct FifoIrqGuard {
    pci: *mut c_void,
    flags: usize,
}

impl FifoIrqGuard {
    fn acquire(pci: *mut c_void) -> Self {
        // SAFETY: `pci` is the live adapter token of this bound IRQ owner.
        let flags = unsafe { nv_rs_pci_fifo_irq_lock(pci) };
        Self { pci, flags }
    }
}

impl Drop for FifoIrqGuard {
    fn drop(&mut self) {
        // SAFETY: matches `nv_rs_pci_fifo_irq_lock` in `acquire` on the same token.
        unsafe { nv_rs_pci_fifo_irq_unlock(self.pci, self.flags) };
    }
}

/// Posts the event slots in `pending` of nvdriver's GPU `gpu` from the IRQ thread: the RM API node's lock is only
/// tried, about every 50-100 us while `on`, for up to about 200 ms (the thread also runs nvdriver's own stall service
/// on a V100); slots not posted stay pending, and the deferred retry ([`retry`]) is scheduled for them.
fn post(gpu: u32, pending: &AtomicU32, on: &AtomicBool, posts: &AtomicU64, busy: &AtomicU64) {
    post_with_hook(gpu, pending, on, posts, busy, || {});
}

fn post_with_hook(
    gpu: u32,
    pending: &AtomicU32,
    on: &AtomicBool,
    posts: &AtomicU64,
    busy: &AtomicU64,
    mut on_before_sleep: impl FnMut(),
) {
    let mut tries = 0u32;
    loop {
        let p = pending.swap(0, Ordering::AcqRel);
        if p == 0 {
            return;
        }
        // Pump lock-decoupled `0x00da` SemaphoreSurface waiters immediately BEFORE trying
        // `nv_rs_rmapi_lock` so GPU-signaled fences fire in <20 us even during RM lock storms.
        crate::gsp_route::pump_fast_semsurf_waiters(gpu);
        let n = unsafe { nv_rs_rmapi_engine_events(gpu, p) };
        if n >= 0 {
            posts.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        pending.fetch_or(p, Ordering::AcqRel);
        busy.fetch_add(1, Ordering::Relaxed);
        tries += 1;
        if !on.load(Ordering::Acquire) {
            return;
        }
        // Service lock-free VBLANK/modeset events before sleeping so display flip completions
        // are never starved behind `-EBUSY` RM-lock retries.
        on_before_sleep();
        if tries > 2000 {
            unsafe { nv_rs_rmapi_engine_events_later() };
            return;
        }
        ga10x_gsp::sleep_us(75);
    }
}

/// Runs the GA10x IRQ thread body in strict VBLANK-first order: lock-free modeset VBLANK/hotplug
/// dispatch runs BEFORE RM-lock-acquiring `post()` work (and again on `-EBUSY` retries and after
/// `post()` returns so GSP-decoded hotplug/KCB events are delivered immediately).
#[inline]
fn run_ga10x_thread_dispatch(
    mut dispatch_modeset: impl FnMut(),
    mut post_events: impl FnMut(&mut dyn FnMut()),
) {
    dispatch_modeset();
    post_events(&mut dispatch_modeset);
    dispatch_modeset();
}

// ---- GA10x ----

/// A GA10x GPU's events. Valid all-zero.
pub(crate) struct Events {
    pci: *mut c_void,
    irq: AtomicPtr<c_void>,
    /// Interrupt vector of each slot (non-stall for 0..11, stall for GSP/DISP), `u32::MAX` = none.
    vec: [u32; SLOTS],
    leaf: [u32; SLOTS],
    nleaf: usize,
    /// TOP_EN bits of the subtrees holding our leaves.
    top: u32,
    /// Precomputed leaf-0 (`INTR_LEAF(0)`) masks for the hardirq fast path.
    leaf0: Leaf0Masks,
    /// Architecture-gated single-MSI XVE rearm (`0x0008_8704 = 0`) and GA100+ GSP retrigger policy.
    msi_policy: GspSingleMsiPolicy,
    gpu: AtomicU32,
    on: AtomicBool,
    armed: AtomicBool,
    pending: AtomicU32,
    /// Bit `head` (0..4) set in hard IRQ when `NV_PDISP_FE_RM_INTR_STAT_HEAD_TIMING(head)` VBLANK fires.
    vblank_pending: AtomicU32,
    /// Per head, the vblank edge count (`VblankEdgeTable::count`) of the newest edge whose bit is set in
    /// `vblank_pending`, stored before the bit; 0 when that edge was not counted. Taken with the bit, so each taken
    /// batch carries the count its own edges reached (615 runs the callbacks in the ISR pass that raised the head's
    /// counter, `kdispHandleVblank` -> `kheadProcessVblankCallbacks`, kern_disp.c:1755-1803).
    vblank_pending_edges: [AtomicU64; MAX_DISP_HEADS as usize],
    /// Bit `i` (0..32) set in hard IRQ from `NV_PDISP_FE_EVT_STAT_AWAKEN_WIN` (`0x611858`).
    awaken_win_pending: AtomicU32,
    /// Bit 0 set in hard IRQ from `NV_PDISP_FE_EVT_STAT_AWAKEN_OTHER` (`0x61185c`, Core channel).
    awaken_core_pending: AtomicU32,
    /// Bitmask set in hard IRQ from `NV_PDISP_FE_EVT_STAT_WIN_SEM` (`0x611868`).
    win_sem_pending: AtomicU32,
    /// Per-head RG_SEM[0..5] bitmask set in hard IRQ from `0x611c00 + 4*head` bits 16..21.
    rg_sem_pending: [AtomicU32; 4],
    /// Hotplug/unplug displayId masks queued from GSP `EVENT_POST_EVENT` (`0x1003`) under `nv_rs_rmapi_lock`.
    hotplug_plug_pending: AtomicU32,
    hotplug_unplug_pending: AtomicU32,
    /// Serialized ring of deferred `0x78`/`0x7e` kernel event callbacks (producer: `nv_rs_gpu_events`
    /// under `nv_rs_rmapi_lock`; consumer: `ga10x_thread` / deferred retry outside all RM locks).
    kcb: KcbQueue<KERNEL_CB_RING>,
    irqs: AtomicU64,
    seen: [AtomicU64; SLOTS],
    posts: AtomicU64,
    busy: AtomicU64,
    /// Consecutive level-triggered stall fires without hardware source ack; masks slot at 8 to prevent IRQ storms.
    unhandled_gsp: AtomicU32,
    unhandled_disp: AtomicU32,
    /// Times the hard IRQ masked `SLOT_DISP` after unacknowledged fires (diagnostic, read by `set_vblank_intr`).
    disp_masked: AtomicU32,
    /// Latched when `ack_disp` storm-masks `SLOT_DISP`; cleared on unmask in `set_vblank_intr` or `rearm_vblank_intr_with`.
    disp_storm_masked: AtomicBool,
    /// Latched after `rearm_vblank_intr_with` recovers a storm-masked or leaf-disabled display vector;
    /// cleared on `setup`, `arm`, `ack_disp` (`handled_disp`), `ga10x_unmask`, and fresh RM `set_vblank_intr`.
    disp_storm_rearm_used: AtomicBool,
    /// Set while system-sleep IRQ quiesce is active or after a failed/unpowered sleep restore;
    /// blocks lockless BAR0 VBLANK re-arm until resume re-arms IRQs.
    sleep_quiesced: AtomicBool,
}

const INTR: u32 = 0xb8_0000;
/// `DEVICE_BASE(NV_PCFG) + NV_XVE_CYA_2` (`0x88000 + 0x704 = 0x0008_8704`).
/// Single-MSI EOI/rearm register on Maxwell–Ada (`ogkm-580.178.04` `kernel_bif_gm107.c:136-151`,
/// `g_kernel_bif_nvoc.c:261-271, 597-599`, `unix_intr.c:586-596`).
const MSI_REARM: u32 = 0x0008_8704;
/// `NV_PGSP_FALCON_IRQSCLR` (`0x110004`), `IRQSTAT` (`0x110008`), `INTR_RETRIGGER` (`0x1103e8`).
/// `INTR_RETRIGGER` is GA100+ only (`ogkm-580.178.04` `g_kernel_falcon_nvoc.c:645-649`,
/// `kernel_falcon_ga100.c:37-45`; no-op stub `kflcnIntrRetrigger_b3696a` on `TU102..TU117`).
const GSP_IRQSCLR: u32 = 0x11_0004;
const GSP_IRQSTAT: u32 = 0x11_0008;
const GSP_INTR_RETRIGGER: u32 = 0x11_03e8;
/// The `NV_PFALCON_FALCON_IRQSTAT` bits of the GSP that the host services: SWGEN0 (0x40) | HALT (0x10).
const GSP_IRQ_HOST_BITS: u32 = 0x50;
/// NVDisplay v04_01..v05_04 low-latency interrupt registers (verified in `ogkm-620.85.02`
/// `v03_00`/`v04_01`/`v05_01`/`v05_02` `dev_disp.h` and `kern_disp*.c`/`kernel_head*.c`):
/// - `0x611800 + 4*head`: `NV_PDISP_FE_EVT_STAT_HEAD_TIMING(head)` (W1C clear; `kheadResetPendingLastData_v03_00`,
///   `kheadResetRgLineIntrMask_v03_00`, `kheadHandleRgSemIntr_v04_01`).
/// - `0x611858`: `NV_PDISP_FE_EVT_STAT_AWAKEN_WIN` (read + W1C; `kdispReadAwakenChannelNumMask_v03_00`).
/// - `0x61185c`: `NV_PDISP_FE_EVT_STAT_AWAKEN_OTHER` bit 0 = Core (read + W1C; `_kdispHandleAwakenChnMask`).
/// - `0x611868`: `NV_PDISP_FE_EVT_STAT_SEM_WIN` (read + W1C; `kdispHandleWinSemEvt_v04_01`).
/// - `0x611a00`: `NV_PDISP_FE_EVT_DISPATCH` bit 26 (`0x0400_0000`) = `SEM_WIN` pending.
/// - `0x611c00 + 4*head`: `NV_PDISP_FE_RM_INTR_STAT_HEAD_TIMING(head)` (read-only masked status;
///   bit 1 = `LAST_DATA` VBLANK, bit 2 = `RG_VBLANK`, bits 5..6 = `RG_LINE_A/B`, bits 16..21 = `RG_SEM[0..5]`).
/// - `0x611c30`: `NV_PDISP_FE_RM_INTR_STAT_CTRL_DISP` (bit 8 = `AWAKEN`, bit 9 = `WIN_SEM`).
/// - `0x611d80 + 4*head`: `NV_PDISP_FE_RM_INTR_EN_HEAD_TIMING(head)` (`v04_00..v05_01`,
///   `kheadWriteVblankIntrEnable_KERNEL_v04_00`).
/// - `0x611ef0 + 4*head`: `NV_PDISP_FE_RM_INTR_EN1_HEAD_TIMING(head)` (`v05_02+` Blackwell,
///   `kheadWriteVblankIntrEnable_KERNEL_v05_02`).
/// - `0x611f34`: `NV_PDISP_FE_INTR_RETRIGGER(1)` (`v05_01+` Blackwell `DISP_INTERRUPT_VECTOR_LOW_LATENCY`,
///   `kdispIntrRetrigger_v05_01`, `kern_disp.c:1309, 1882`).
const PDISP_HEAD_TIMING_EVT_STAT_BASE: u32 = 0x61_1800;
const PDISP_EVT_STAT_AWAKEN_WIN: u32 = 0x61_1858;
const PDISP_EVT_STAT_AWAKEN_OTHER: u32 = 0x61_185c;
const PDISP_EVT_STAT_WIN_SEM: u32 = 0x61_1868;
const PDISP_EVT_EN_OTHER: u32 = 0x61_1a00;
const PDISP_EVT_EN_OTHER_WIN_SEM_BIT: u32 = 0x0400_0000;
const PDISP_HEAD_TIMING_STAT_BASE: u32 = 0x61_1c00;
const PDISP_EVT_DISPATCH: u32 = 0x61_1c30;
const PDISP_EVT_DISPATCH_AWAKEN_BIT: u32 = 1 << 8;
const PDISP_EVT_DISPATCH_WIN_SEM_BIT: u32 = 1 << 9;
const PDISP_HEAD_TIMING_VBLANK_BIT: u32 = 0x2;
const PDISP_HEAD_TIMING_RG_VBLANK_BIT: u32 = 0x4;
const PDISP_HEAD_TIMING_RG_LINE_MASK: u32 = 0x60;
const PDISP_HEAD_TIMING_RG_SEM_MASK: u32 = 0x003f_0000;
pub(crate) const MAX_DISP_HEADS: u32 = 4;

/// Vblank edges of one GPU's heads, counted in hard IRQ before the head's bit is set in `Events::vblank_pending`.
struct VblankEdges {
    /// The GPU id plus one; 0 while the entry is free.
    key: AtomicU32,
    /// The GPU's vblank registrations (changed under the RM API node lock): the entry is the GPU's while one exists.
    holders: AtomicU32,
    /// Hard-IRQ counts in flight on the entry ([`VblankEdgeTable::count`]): a registration arms only once none is,
    /// so a count that found the entry under its previous GPU has written its number before the new GPU's
    /// registration takes its mark.
    counting: AtomicU32,
    edges: [AtomicU64; MAX_DISP_HEADS as usize],
}

/// Vblank edge counts by GPU, read by a dispatch outside the RM locks without the GPU object. A GPU holds an entry
/// exactly while it has a vblank registration: the first registration claims it, the last one to go gives it back
/// ([`Self::unhold`]); claims and releases both run under the RM API node lock, so one GPU never holds two entries.
/// Closing the GPU's interrupt (`stop`) does not give it back: a registration that outlives the interrupt keeps its
/// counts, so edges counted once the interrupt is armed again still reach it (615 keeps a `VBLANKCALLBACK` on its
/// head's list until `vblcbDestruct_IMPL`). Entries outnumber the GA10x slots plus the registrations, so a GPU always
/// finds one, whatever came and went before. The counts are not per entry: every counted edge takes the next number
/// of one sequence of the whole table (`seq`), and a head's count is the number of its latest edge. A registration
/// arms at the sequence's current number, so an edge counted before it was installed, on its GPU or under an earlier
/// lifetime of the entry it claims (a batch a worker still holds), never reaches it, and counts of different entry
/// lifetimes are never compared as if they were one GPU's. A count still in flight when its GPU gives the entry back
/// would write its number into the entry after another GPU claimed it; [`Self::arm`] therefore waits for the entry's
/// counts in flight (`VblankEdges::counting`) before it takes the sequence's number, so that number is at or above
/// every number such a count writes.
///
/// A vblank registration claims its GPU's entry and notes its head's count when it is installed, then the count each
/// of its notifications read; it is notified only once the count has moved past that
/// (`nv_rs_core::gpu::display::vblank_edge_reaches`). An edge counted before it was installed (queued or not) is
/// therefore never its own, and edges one notification covered are not notified again by a later dispatch. A GPU
/// without an entry has no registration: its dispatches notify nobody.
struct VblankEdgeTable<const N: usize> {
    entries: [VblankEdges; N],
    /// The number of the latest edge counted in any entry; 64 bits, never wraps.
    seq: AtomicU64,
}

impl<const N: usize> VblankEdgeTable<N> {
    const fn new() -> Self {
        Self {
            entries: [const {
                VblankEdges {
                    key: AtomicU32::new(0),
                    holders: AtomicU32::new(0),
                    counting: AtomicU32::new(0),
                    edges: [const { AtomicU64::new(0) }; MAX_DISP_HEADS as usize],
                }
            }; N],
            seq: AtomicU64::new(0),
        }
    }

    /// The entry of `gpu_id`; with `claim` (under the RM API node lock), a free entry is claimed for it when it has
    /// none. `None` when it has none (and, with `claim`, none is free).
    fn entry(&self, gpu_id: u32, claim: bool) -> Option<&VblankEdges> {
        let key = gpu_id.wrapping_add(1);
        if key == 0 {
            return None;
        }
        if let Some(entry) = self.entries.iter().find(|entry| entry.key.load(Ordering::Acquire) == key) {
            return Some(entry);
        }
        if !claim {
            return None;
        }
        self.entries.iter().find(|entry| {
            match entry.key.compare_exchange(0, key, Ordering::SeqCst, Ordering::Acquire) {
                Ok(_) => true,
                Err(current) => current == key,
            }
        })
    }

    /// Counts a vblank edge of `head` of `gpu_id` and returns its number, now the head's count. Without an entry for the
    /// GPU the edge is not counted (`None`): no registration of the GPU exists then, and one claiming the entry later
    /// arms at a number that excludes this edge, which came before it.
    fn count(&self, gpu_id: u32, head: u32) -> Option<u64> {
        let entry = self.begin_count(gpu_id)?;
        let n = Self::finish_count(&self.seq, entry, head);
        Some(n).filter(|&n| n != 0)
    }

    /// The first half of [`Self::count`]: the GPU's entry with the count marked in flight (`counting`), `None` (nothing
    /// marked) when the GPU has none. The entry's key is read again once the mark is visible: a GPU giving the entry
    /// back after that is seen by [`Self::arm`]'s wait (all `SeqCst`: the mark, this read, the release of the key in
    /// [`Self::unhold`], the claim and the wait's read are in one order).
    fn begin_count(&self, gpu_id: u32) -> Option<&VblankEdges> {
        let entry = self.entry(gpu_id, false)?;
        entry.counting.fetch_add(1, Ordering::SeqCst);
        if entry.key.load(Ordering::SeqCst) != gpu_id.wrapping_add(1) {
            entry.counting.fetch_sub(1, Ordering::Release);
            return None;
        }
        Some(entry)
    }

    /// The second half of [`Self::count`]: the edge's number, now the head's count (0, nothing counted, for a head out
    /// of range); the count is no longer in flight once the number is written.
    fn finish_count(seq: &AtomicU64, entry: &VblankEdges, head: u32) -> u64 {
        let n = match entry.edges.get(head as usize) {
            Some(edges) => {
                let n = seq.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
                edges.fetch_max(n, Ordering::AcqRel);
                n
            }
            None => 0,
        };
        entry.counting.fetch_sub(1, Ordering::Release);
        n
    }

    /// For a registration being installed (under the RM API node lock): claims the GPU's entry, counts the
    /// registration as one of its holders and returns the sequence's current number, which every edge counted from
    /// the claim on exceeds. `None` (the registration is refused, nothing held) when no entry can be had or `head` is
    /// out of range. Each `Some` is matched by one [`Self::unhold`].
    ///
    /// The number is taken once the entry has no count in flight: a count of the entry's previous GPU that found it
    /// before that GPU gave it back has then written its number, which is not above the one returned. The wait is
    /// for interrupt code a few atomic operations long. Without PREEMPT_RT the count runs in hard-IRQ context, so a
    /// count on this CPU cannot be in flight here: it finished before this code resumed.
    ///
    /// PREEMPT_RT: the top half (`nv_rs_irq_top`, requested without `IRQF_NO_THREAD`) runs as a forced IRQ thread,
    /// and its `spin_lock_irqsave` does not disable preemption there. A registration caller that preempts that
    /// thread on the same CPU between `begin_count` and `finish_count` spins here until the thread runs again. What
    /// decides is the caller's effective priority: its own policy, or a priority inherited while it holds the RM API
    /// node lock (`nv_rs_rmapi_lock`, a `struct mutex`, which inherits priority on PREEMPT_RT) and a higher-priority
    /// task waits for that lock. With the default policies and no real-time task using the RM API, the caller is
    /// `SCHED_OTHER` and the IRQ thread `SCHED_FIFO`, so the thread is scheduled ahead of it and the wait ends. A
    /// caller whose effective priority is above the IRQ thread's, by its own policy or inherited from a real-time
    /// waiter on the node lock, keeps the thread off this CPU and spins. A setup that runs RM API clients at a
    /// real-time priority above the IRQ thread's needs this wait in a form that lets the counting thread finish
    /// (e.g. sleeping until the count drops) without giving up the stale-edge exclusion above.
    fn arm(&self, gpu_id: u32, head: u32) -> Option<u64> {
        if head >= MAX_DISP_HEADS {
            return None;
        }
        let entry = self.entry(gpu_id, true)?;
        entry.holders.fetch_add(1, Ordering::AcqRel);
        while entry.counting.load(Ordering::SeqCst) != 0 {
            core::hint::spin_loop();
        }
        Some(self.seq.load(Ordering::Acquire))
    }

    /// A registration of `gpu_id` is gone (under the RM API node lock): the last one gives the GPU's entry back. A
    /// dispatch for the GPU then finds no entry and notifies nobody.
    fn unhold(&self, gpu_id: u32) {
        let Some(entry) = self.entry(gpu_id, false) else {
            return;
        };
        let prev = entry
            .holders
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
            .unwrap_or(0);
        if prev == 1 {
            let _ = entry.key.compare_exchange(gpu_id.wrapping_add(1), 0, Ordering::SeqCst, Ordering::Acquire);
        }
    }

    /// For a dispatch: the head's count, `None` when the GPU has no entry (then it has no registration).
    fn edges(&self, gpu_id: u32, head: u32) -> Option<u64> {
        let edges = self.entry(gpu_id, false)?.edges.get(head as usize)?;
        Some(edges.load(Ordering::Acquire))
    }

}

const VBLANK_EDGE_ENTRIES: usize = 32;
// a GPU torn down with a registration left keeps its entry until the registration goes
const _: () =
    assert!(VBLANK_EDGE_ENTRIES >= crate::ga10x::MAX_GPUS + crate::modeset_ffi::MAX_NVOS61_VBLANK_CBS);
static VBLANK_EDGES: VblankEdgeTable<VBLANK_EDGE_ENTRIES> = VblankEdgeTable::new();

/// Counts a vblank edge of `head` of `gpu_id` (hard IRQ, before the head's bit is set in `vblank_pending`); the new
/// count, `None` when the GPU has no registration.
fn count_vblank_edge(gpu_id: u32, head: u32) -> Option<u64> {
    VBLANK_EDGES.count(gpu_id, head)
}

/// See [`VblankEdgeTable::arm`].
pub(crate) fn vblank_edges_arm(gpu_id: u32, head: u32) -> Option<u64> {
    VBLANK_EDGES.arm(gpu_id, head)
}

/// See [`VblankEdgeTable::edges`].
pub(crate) fn vblank_edges(gpu_id: u32, head: u32) -> Option<u64> {
    VBLANK_EDGES.edges(gpu_id, head)
}

/// See [`VblankEdgeTable::unhold`].
pub(crate) fn vblank_edges_unhold(gpu_id: u32) {
    VBLANK_EDGES.unhold(gpu_id);
}

#[cfg(test)]
mod vblank_edge_tests {
    use super::*;
    use nv_rs_core::gpu::display::vblank_dispatch_reaches;

    /// Every entry held by other GPUs: a registration of another GPU is refused, its edges are not counted, and its
    /// dispatches notify nobody (no bypass of the filter).
    #[test]
    fn a_full_table_refuses_the_registration_and_notifies_nobody() {
        let table = VblankEdgeTable::<2>::new();
        assert_eq!(table.arm(0x100, 0), Some(0));
        assert_eq!(table.count(0x100, 0), Some(1));
        // a registration arms at the table's sequence, whichever GPU counted the edges
        assert_eq!(table.arm(0x200, 0), Some(1));
        assert_eq!(table.arm(0x300, 0), None);
        assert_eq!(table.count(0x300, 0), None);
        assert_eq!(table.edges(0x300, 0), None);
        assert!(!vblank_dispatch_reaches(table.edges(0x300, 0), 0));
        // the GPUs with an entry are unaffected
        assert_eq!(table.edges(0x100, 0), Some(1));
        assert_eq!(table.edges(0x200, 0), Some(0));
    }

    /// The GPU's first edge and its first registration in either order: an edge before the registration (no entry yet,
    /// so not counted) is not delivered to it, one counted after (the registration claimed the entry) is, once.
    #[test]
    fn the_first_edge_reaches_only_a_registration_installed_before_it() {
        let table = VblankEdgeTable::<4>::new();
        // IRQ first: the GPU has no entry, so the edge is not counted; the registration then claims it at 0.
        table.count(0x100, 1);
        assert_eq!(table.edges(0x100, 1), None);
        let seen = table.arm(0x100, 1).unwrap();
        assert_eq!(seen, 0);
        assert!(!vblank_dispatch_reaches(table.edges(0x100, 1), seen));

        // Registration first: it claims the entry at 0, then the IRQ counts edge 1 in the same entry.
        let mut seen = table.arm(0x200, 1).unwrap();
        assert_eq!(seen, 0);
        table.count(0x200, 1);
        let edges = table.edges(0x200, 1);
        assert!(vblank_dispatch_reaches(edges, seen));
        seen = edges.unwrap();
        // the same edge read again by a later dispatch does not notify it again
        assert!(!vblank_dispatch_reaches(table.edges(0x200, 1), seen));
    }

    /// The IRQ counting while the registration claims the GPU's entry: one entry is taken, edges before the claim are
    /// not counted, and the registration is notified exactly when an edge was counted after its arm.
    #[test]
    fn the_irq_racing_the_claim_counts_only_into_the_claimed_entry() {
        for _ in 0..200 {
            let table = std::boxed::Box::leak(std::boxed::Box::new(VblankEdgeTable::<4>::new()));
            let table: &'static VblankEdgeTable<4> = table;
            let irq = std::thread::spawn(move || {
                for _ in 0..16 {
                    table.count(0x100, 0);
                }
            });
            let seen = table.arm(0x100, 0).unwrap();
            irq.join().unwrap();
            let claimed = table.entries.iter().filter(|entry| entry.key.load(Ordering::Acquire) != 0).count();
            assert_eq!(claimed, 1);
            let edges = table.edges(0x100, 0).unwrap();
            assert!(seen <= edges && edges <= 16);
            assert_eq!(vblank_dispatch_reaches(Some(edges), seen), seen < edges);
        }
    }

    /// More GPUs over time than entries: a GPU whose last registration went gives its entry back, so the next GPU can
    /// register, while the gone one is neither counted nor notified. A GPU that only had edges (no registration) holds
    /// no entry.
    #[test]
    fn the_last_registration_gives_the_entry_back() {
        let table = VblankEdgeTable::<2>::new();
        for gpu in 0..64u32 {
            table.count(0x1000 + gpu, 0);
        }
        assert!(table.entries.iter().all(|entry| entry.key.load(Ordering::Acquire) == 0));
        let mut live = [0x100u32, 0x200];
        for gpu in live {
            assert!(table.arm(gpu, 0).is_some());
        }
        for next in 0x300..0x340u32 {
            assert_eq!(table.arm(next, 0), None);
            let gone = live[0];
            table.unhold(gone);
            table.count(gone, 0);
            assert_eq!(table.edges(gone, 0), None);
            assert!(!vblank_dispatch_reaches(table.edges(gone, 0), 0));
            let seen = table.arm(next, 0).unwrap();
            assert!(!vblank_dispatch_reaches(table.edges(next, 0), seen));
            table.count(next, 0);
            assert!(vblank_dispatch_reaches(table.edges(next, 0), seen));
            live = [live[1], next];
        }
    }

    /// A worker holds a batch of GPU A while A's and B's last registrations go and A registers again, claiming B's
    /// earlier entry: the held batch's edge came before the new registration, so it does not reach it, and it does
    /// not hold back the edges counted after it.
    #[test]
    fn a_batch_of_an_earlier_entry_lifetime_never_reaches_a_new_registration() {
        let table = VblankEdgeTable::<2>::new();
        let b = 0x200u32;
        let a = 0x100u32;
        assert!(table.arm(b, 0).is_some());
        assert!(table.arm(a, 0).is_some());
        let mut held = 0;
        for _ in 0..100 {
            held = table.count(a, 0).unwrap();
        }
        // the batch the worker took, still undelivered
        assert_eq!(held, 100);
        table.unhold(b);
        table.unhold(a);
        // A's new registration claims the first free entry, B's old one
        let seen = table.arm(a, 0).unwrap();
        assert_eq!(table.entries[0].key.load(Ordering::Acquire), a + 1);
        assert!(!vblank_dispatch_reaches(Some(held), seen));
        assert!(!vblank_dispatch_reaches(table.edges(a, 0), seen));
        // the first edge counted afterwards is its own
        let next = table.count(a, 0).unwrap();
        assert!(vblank_dispatch_reaches(Some(next), seen));
    }

    /// A count of GPU A found its entry, then A's last registration went and B's registration claimed the entry before
    /// the count wrote its number: B's arm waits for the count, so its mark is at or above that number, the number
    /// never reaches B, and B's own next edge does.
    #[test]
    fn a_count_in_flight_across_a_claim_never_reaches_the_new_gpu() {
        let table: &'static VblankEdgeTable<1> = std::boxed::Box::leak(std::boxed::Box::new(VblankEdgeTable::new()));
        let (a, b) = (0x100u32, 0x200u32);
        assert!(table.arm(a, 0).is_some());
        let entry = table.begin_count(a).unwrap();
        table.unhold(a);
        let arm_b = std::thread::spawn(move || table.arm(b, 0));
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(!arm_b.is_finished(), "B arms only once A's count is written");
        let stale = VblankEdgeTable::<1>::finish_count(&table.seq, entry, 0);
        let seen = arm_b.join().unwrap().unwrap();
        assert!(stale <= seen);
        assert_eq!(table.entries[0].key.load(Ordering::Acquire), b + 1);
        assert!(!vblank_dispatch_reaches(table.edges(b, 0), seen));
        let next = table.count(b, 0).unwrap();
        assert!(vblank_dispatch_reaches(Some(next), seen));
        // a count that finds the entry gone marks nothing
        assert!(table.begin_count(a).is_none());
        assert_eq!(table.entries[0].counting.load(Ordering::Acquire), 0);
    }

    /// Two registrations of one GPU: the entry stays while either is left, and its counts go on, so the one left is
    /// still notified (#1481: a registration that outlives the GPU's interrupt keeps its entry).
    #[test]
    fn the_entry_stays_while_a_registration_is_left() {
        let table = VblankEdgeTable::<2>::new();
        let first = table.arm(0x100, 0).unwrap();
        let second = table.arm(0x100, 2).unwrap();
        assert_eq!(table.count(0x100, 0), Some(1));
        table.unhold(0x100);
        assert!(vblank_dispatch_reaches(table.edges(0x100, 0), first));
        assert_eq!(table.count(0x100, 2), Some(2));
        assert!(vblank_dispatch_reaches(table.edges(0x100, 2), second));
        table.unhold(0x100);
        assert_eq!(table.edges(0x100, 0), None);
        // an unmatched unhold changes nothing
        table.unhold(0x100);
        assert!(table.entries.iter().all(|entry| entry.key.load(Ordering::Acquire) == 0));
        assert_eq!(table.arm(0x100, MAX_DISP_HEADS), None);
        assert!(table.entries.iter().all(|entry| entry.holders.load(Ordering::Acquire) == 0));
    }
}

#[cfg(test)]
mod vblank_batch_tests {
    use super::*;

    /// Two batches taken one after the other each carry the count their own edge reached, so a registration that was
    /// already installed is notified once per batch (615: one `kheadProcessVblankCallbacks` per ISR pass); edges
    /// counted before one take are coalesced into it.
    #[test]
    fn each_taken_batch_carries_its_own_edge_count() {
        let cell = GSP_EVENT_EMPTY;
        // SAFETY: the cell is a local of this test, never shared
        let e = unsafe { &*cell.get() };
        let publish = |edges: u64| {
            e.vblank_pending_edges[1].fetch_max(edges, Ordering::AcqRel);
            e.vblank_pending.fetch_or(1 << 1, Ordering::AcqRel);
        };
        publish(7);
        let first = e.take_pending_modeset();
        publish(8);
        let second = e.take_pending_modeset();
        assert_eq!((first.vblank_heads, first.vblank_edges[1]), (1 << 1, 7));
        assert_eq!((second.vblank_heads, second.vblank_edges[1]), (1 << 1, 8));
        let mut seen = 6u64;
        let mut notified = 0;
        for batch in [first, second] {
            let edges = Some(batch.vblank_edges[1]);
            if nv_rs_core::gpu::display::vblank_dispatch_reaches(edges, seen) {
                seen = batch.vblank_edges[1];
                notified += 1;
            }
        }
        assert_eq!(notified, 2);
        // two edges before one take: one batch with the newer count
        publish(9);
        publish(10);
        let both = e.take_pending_modeset();
        assert_eq!(both.vblank_edges[1], 10);
        assert_eq!(e.take_pending_modeset().vblank_heads, 0);
    }
}

impl Events {
    fn leaf_bits(&self, leaf: u32) -> u32 {
        let mut en = 0u32;
        for &v in self.vec.iter() {
            if v != u32::MAX && v / 32 == leaf {
                en |= 1 << (v % 32);
            }
        }
        en
    }

    fn mask_slot(&self, slot: usize) {
        let v = self.vec[slot];
        if v != u32::MAX {
            wr(self.pci, INTR + 0x1400 + 4 * (v / 32), 1 << (v % 32));
        }
    }

    /// Recomputes unique `leaf[..nleaf]`, `top` subtree mask, and `leaf0` fast-path masks from `vec`.
    fn recompute_leaves(&mut self) {
        self.nleaf = 0;
        for &v in self.vec.iter() {
            if v == u32::MAX {
                continue;
            }
            if !self.leaf[..self.nleaf].contains(&(v / 32)) {
                self.leaf[self.nleaf] = v / 32;
                self.nleaf += 1;
            }
        }
        self.top = 0;
        for &leaf in self.leaf[..self.nleaf].iter() {
            self.top |= 1 << (leaf / 2);
        }
        self.leaf0 = Leaf0Masks::from_vecs(&self.vec, SLOT_GSP, SLOT_DISP);
    }

    /// Queues display hotplug/unplug masks decoded from GSP `EVENT_POST_EVENT` (`0x1003`)
    /// so they are dispatched outside `nv_rs_rmapi_lock`.
    pub(crate) fn queue_hotplug(&self, plug_mask: u32, unplug_mask: u32) {
        if plug_mask != 0 {
            self.hotplug_plug_pending
                .fetch_or(plug_mask, Ordering::AcqRel);
        }
        if unplug_mask != 0 {
            self.hotplug_unplug_pending
                .fetch_or(unplug_mask, Ordering::AcqRel);
        }
    }

    /// Atomically steals pending modeset IRQ state for this GPU.
    pub(crate) fn take_pending_modeset(&self) -> PendingModeset {
        let vblank_heads = self.vblank_pending.swap(0, Ordering::AcqRel);
        let mut vblank_edges = [0u64; MAX_DISP_HEADS as usize];
        for (head, edges) in vblank_edges.iter_mut().enumerate() {
            if vblank_heads & (1 << head) != 0 {
                // An edge counted after its bit was taken stores a count above this one and sets the bit again: the
                // next batch takes it. One counted before the take but stored after it is covered by this count. One
                // whose count lands between the two swaps goes with this batch, and the next batch (its bit) then
                // carries 0 and notifies nobody: this batch's callback covers both edges, as the head's pending bit
                // coalesces edges anyway, and the registration's count includes the later one.
                *edges = self.vblank_pending_edges[head].swap(0, Ordering::AcqRel);
            }
        }
        PendingModeset {
            gpu_id: self.gpu.load(Ordering::Relaxed),
            vblank_heads,
            plug_mask: self.hotplug_plug_pending.swap(0, Ordering::AcqRel),
            unplug_mask: self.hotplug_unplug_pending.swap(0, Ordering::AcqRel),
            vblank_edges,
        }
    }

    pub(crate) fn take_awaken_win(&self) -> u32 {
        self.awaken_win_pending.swap(0, Ordering::AcqRel)
    }

    pub(crate) fn requeue_awaken_win(&self, bits: u32) {
        if bits != 0 {
            self.awaken_win_pending.fetch_or(bits, Ordering::AcqRel);
        }
    }

    pub(crate) fn take_awaken_core(&self) -> u32 {
        self.awaken_core_pending.swap(0, Ordering::AcqRel)
    }

    pub(crate) fn requeue_awaken_core(&self, bits: u32) {
        if bits != 0 {
            self.awaken_core_pending.fetch_or(bits, Ordering::AcqRel);
        }
    }

    pub(crate) fn take_win_sem(&self) -> u32 {
        self.win_sem_pending.swap(0, Ordering::AcqRel)
    }

    pub(crate) fn take_rg_sem(&self, head: usize) -> u32 {
        if head < self.rg_sem_pending.len() {
            self.rg_sem_pending[head].swap(0, Ordering::AcqRel)
        } else {
            0
        }
    }

    pub(crate) fn requeue_pending(&self, mask: u32) {
        if mask != 0 {
            self.pending.fetch_or(mask, Ordering::AcqRel);
        }
    }
}

/// Serialized ring of deferred `0x78`/`0x7e` kernel callbacks.
///
/// Reused both per-GPU inside [`Events`] (for GSP hardware event callbacks) and in the
/// GPU-independent [`SEMSURF_KCB`] queue (for host-side `0x00da` semaphore surface waiters across
/// all GPU generations, including GV100, and immune to per-GPU teardown drops).
pub(crate) struct KcbQueue<const N: usize> {
    ring: [core::cell::UnsafeCell<PendingKernelCb>; N],
    head: AtomicU32,
    tail: AtomicU32,
    reserved: AtomicU32,
    #[cfg(any(test, feature = "host"))]
    lock: AtomicBool,
    draining: AtomicBool,
    stopped: AtomicBool,
    exec_active: AtomicBool,
    exec_gpu: AtomicU32,
    exec_client: AtomicU32,
    exec_handle: AtomicU32,
    /// Non-zero token identifying the thread currently executing the active `0x78`/`0x7e`
    /// callback (`0` when idle), so a callback freeing its own event skips self-joining.
    exec_thread: AtomicU64,
    /// Monotonically incremented whenever a `0x78`/`0x7e` callback finishes executing so
    /// deferred cancel-join waiters outside `nv_rs_rmapi_node_lock` can join that specific
    /// callback execution without deadlocking if the callback re-enters RMAPI.
    exec_seq: AtomicU32,
}

unsafe impl<const N: usize> Sync for KcbQueue<N> {}

pub(crate) static SEMSURF_KCB: KcbQueue<SEMSURF_CB_RING> = KcbQueue::new();

struct KcbLockGuard<'a> {
    #[cfg(not(any(test, feature = "host")))]
    flags: c_ulong,
    #[cfg(any(test, feature = "host"))]
    lock: &'a AtomicBool,
    _marker: core::marker::PhantomData<&'a ()>,
}

impl Drop for KcbLockGuard<'_> {
    #[inline(always)]
    fn drop(&mut self) {
        #[cfg(not(any(test, feature = "host")))]
        unsafe {
            nv_rs_kcb_lock_release(self.flags);
        }
        #[cfg(any(test, feature = "host"))]
        self.lock.store(false, Ordering::Release);
    }
}

impl<const N: usize> KcbQueue<N> {
    pub(crate) const fn new() -> Self {
        Self {
            ring: [const {
                core::cell::UnsafeCell::new(PendingKernelCb {
                    gpu: 0,
                    client: 0,
                    class: 0,
                    h_event: 0,
                    data: 0,
                    status: 0,
                    callback_fn: 0,
                    callback_arg: 0,
                    ev_data: [0; 2],
                    ev_data_words: 0,
                })
            }; N],
            head: AtomicU32::new(0),
            tail: AtomicU32::new(0),
            reserved: AtomicU32::new(0),
            #[cfg(any(test, feature = "host"))]
            lock: AtomicBool::new(false),
            draining: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            exec_active: AtomicBool::new(false),
            exec_gpu: AtomicU32::new(0),
            exec_client: AtomicU32::new(0),
            exec_handle: AtomicU32::new(0),
            exec_thread: AtomicU64::new(0),
            exec_seq: AtomicU32::new(0),
        }
    }

    #[inline(always)]
    fn lock_kcb(&self) -> KcbLockGuard<'_> {
        #[cfg(not(any(test, feature = "host")))]
        {
            let flags = unsafe { nv_rs_kcb_lock_acquire() };
            KcbLockGuard {
                flags,
                _marker: core::marker::PhantomData,
            }
        }
        #[cfg(any(test, feature = "host"))]
        {
            while self
                .lock
                .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_err()
            {
                core::hint::spin_loop();
            }
            KcbLockGuard {
                lock: &self.lock,
                _marker: core::marker::PhantomData,
            }
        }
    }

    /// Remaining unreserved free slots in the deferred `0x78`/`0x7e` kernel callback ring.
    pub(crate) fn free_slots(&self) -> usize {
        if self.stopped.load(Ordering::Acquire) {
            return 0;
        }
        let guard = self.lock_kcb();
        let tail = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Relaxed);
        let used = tail.wrapping_sub(head) as usize;
        let reserved = self.reserved.load(Ordering::Relaxed) as usize;
        drop(guard);
        N.saturating_sub(used.saturating_add(reserved))
    }

    /// True once kernel-callback delivery has been stopped for GPU teardown.
    pub(crate) fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    /// Reserves one slot for an armed callback waiter while leaving at least `headroom`
    /// unreserved slots for RM-serialized producers. Guarantees that [`Self::queue_reserved`]
    /// can never fail on normal completion or GPU teardown, even across repeated slot reuses.
    pub(crate) fn try_reserve(&self, headroom: usize) -> bool {
        let _guard = self.lock_kcb();
        if self.stopped.load(Ordering::Acquire) {
            return false;
        }
        let tail = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Relaxed);
        let used = tail.wrapping_sub(head) as usize;
        let reserved = self.reserved.load(Ordering::Relaxed) as usize;
        if used
            .saturating_add(reserved)
            .saturating_add(1)
            .saturating_add(headroom)
            > N
        {
            return false;
        }
        self.reserved.store((reserved + 1) as u32, Ordering::Relaxed);
        true
    }

    /// Releases a previously reserved slot when a waiter retires without queueing to this ring.
    pub(crate) fn release_reserve(&self) {
        let _guard = self.lock_kcb();
        let reserved = self.reserved.load(Ordering::Relaxed);
        if reserved > 0 {
            self.reserved.store(reserved - 1, Ordering::Relaxed);
        }
    }

    /// Reserves one slot without holding the ring lock across RM waiter updates.
    /// The caller holds the RM node lock through commit or drop, which serializes GPU teardown.
    #[allow(dead_code)]
    pub(crate) fn reserve_slot(&self) -> Option<KernelCbReservation<'_, N>> {
        self.try_reserve(0).then(|| KernelCbReservation(self))
    }

    /// Consumes a previously reserved slot and queues `cb` atomically (`reserved -= 1`, `used += 1`),
    /// preserving `used + reserved <= N` so delivery cannot fail on a full ring.
    pub(crate) fn queue_reserved(&self, cb: PendingKernelCb) -> bool {
        let _guard = self.lock_kcb();
        let reserved = self.reserved.load(Ordering::Relaxed);
        if reserved > 0 {
            self.reserved.store(reserved - 1, Ordering::Relaxed);
        }
        if self.stopped.load(Ordering::Acquire) {
            return false;
        }
        let tail = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Relaxed);
        if tail.wrapping_sub(head) as usize >= N {
            return false;
        }
        unsafe {
            *self.ring[(tail as usize) % N].get() = cb;
        }
        self.tail.store(tail.wrapping_add(1), Ordering::Release);
        true
    }

    /// Queues a `0x78`/`0x7e` kernel callback for post-lock delivery into unreserved capacity.
    pub(crate) fn queue(&self, cb: PendingKernelCb) -> bool {
        self.queue_with_reserve(cb, 0)
    }

    /// Like [`Self::queue`], but an identical callback that still waits in the ring is enough:
    /// it runs after this call, so its listener sees the new event too. A caller that userspace
    /// can repeat without limit thus holds one slot per listener.
    pub(crate) fn queue_once(&self, cb: PendingKernelCb) -> bool {
        // One lock hold for the search and the push: two callers cannot both miss.
        let guard = self.lock_kcb();
        let tail = self.tail.load(Ordering::Relaxed);
        let mut idx = self.head.load(Ordering::Relaxed);
        while idx != tail {
            // SAFETY: every access to a slot between `head` and `tail` holds `lock_kcb`.
            if unsafe { *self.ring[(idx as usize) % N].get() } == cb {
                return true;
            }
            idx = idx.wrapping_add(1);
        }
        self.push_unreserved(&guard, cb, 0)
    }

    /// Queues `cb` into unreserved capacity while leaving at least `reserve` unreserved slots.
    pub(crate) fn queue_with_reserve(&self, cb: PendingKernelCb, reserve: usize) -> bool {
        let guard = self.lock_kcb();
        self.push_unreserved(&guard, cb, reserve)
    }

    /// [`Self::queue_with_reserve`] for a caller that holds `lock_kcb` (`_guard`).
    fn push_unreserved(&self, _guard: &KcbLockGuard<'_>, cb: PendingKernelCb, reserve: usize) -> bool {
        if self.stopped.load(Ordering::Acquire) {
            return false;
        }
        let tail = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Relaxed);
        let used = tail.wrapping_sub(head) as usize;
        let reserved = self.reserved.load(Ordering::Relaxed) as usize;
        if used.saturating_add(reserved).saturating_add(reserve) >= N {
            return false;
        }
        unsafe {
            *self.ring[(tail as usize) % N].get() = cb;
        }
        self.tail.store(tail.wrapping_add(1), Ordering::Release);
        true
    }

    /// Cancels all queued `0x78`/`0x7e` callbacks for `(client, h_event)` (or all callbacks for
    /// `client` when `h_event == 0`) without blocking. If a matching callback is currently
    /// executing on another thread, returns `Some(seq)` so the caller can pin the slot and join
    /// that execution via [`Self::wait_exec`] strictly outside `nv_rs_rmapi_node_lock`.
    /// If the matching callback is executing on the calling thread (e.g. a callback freeing its
    /// own event through RMAPI), returns `None` to avoid self-deadlocking while still cancelling
    /// any queued duplicate entries.
    #[allow(dead_code)]
    #[inline(never)]
    pub(crate) fn cancel_queued(&self, client: u32, h_event: u32) -> Option<u32> {
        self.cancel_matching(client, h_event, |_| true)
    }

    fn executing_elsewhere(
        &self,
        client: u32,
        h_event: u32,
        gpu_matches: impl Fn(u32) -> bool,
    ) -> bool {
        self.exec_active.load(Ordering::Acquire)
            && self.exec_client.load(Ordering::Relaxed) == client
            && (h_event == 0 || self.exec_handle.load(Ordering::Relaxed) == h_event)
            && gpu_matches(self.exec_gpu.load(Ordering::Relaxed))
            && {
                let exec_thread = self.exec_thread.load(Ordering::Relaxed);
                exec_thread == 0 || exec_thread != current_thread_token()
            }
    }

    fn cancel_matching(
        &self,
        client: u32,
        h_event: u32,
        gpu_matches: impl Fn(u32) -> bool,
    ) -> Option<u32> {
        let _guard = self.lock_kcb();
        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Relaxed);
        let mut idx = head;
        while idx != tail {
            // SAFETY: every access to a slot between `head` and `tail` holds `lock_kcb`.
            let entry = unsafe { &mut *self.ring[(idx as usize) % N].get() };
            if entry.client == client
                && (h_event == 0 || entry.h_event == h_event)
                && gpu_matches(entry.gpu)
            {
                entry.callback_fn = 0;
            }
            idx = idx.wrapping_add(1);
        }
        let wait = self.executing_elsewhere(client, h_event, gpu_matches);
        wait.then(|| self.exec_seq.load(Ordering::Acquire))
    }


    /// Waits until the callback execution observed at `seq` by [`Self::cancel_queued`]
    /// has returned. Caller must NOT hold `nv_rs_rmapi_node_lock` (a running callback may
    /// re-enter RMAPI) and must keep `self` alive until this returns.
    #[allow(dead_code)]
    #[inline(never)]
    pub(crate) fn wait_exec(&self, seq: u32) {
        let mut spins = 0u32;
        while self.exec_seq.load(Ordering::Acquire) == seq {
            spin_then_sleep_pause(&mut spins);
        }
    }

    /// Cancels all queued `0x78`/`0x7e` callbacks for `(client, h_event)` (or all callbacks for
    /// `client` when `h_event == 0`) and waits until any currently executing matching callback
    /// returns so the caller can safely free callback state.
    pub(crate) fn cancel(&self, client: u32, h_event: u32) {
        self.cancel_scoped(client, h_event, None);
    }

    /// Like [`Self::cancel`], but when `gpus` is `Some(authorized)` only cancels and synchronizes
    /// entries whose `gpu` is in `authorized`, preventing cross-owner cancellation on client-ID reuse.
    #[inline(never)]
    pub(crate) fn cancel_scoped(&self, client: u32, h_event: u32, gpus: Option<&[u32]>) {
        let gpu_matches = |gpu: u32| -> bool {
            match gpus {
                None => true,
                Some(list) => list.iter().any(|&g| g == gpu),
            }
        };
        let mut wait = self.cancel_matching(client, h_event, gpu_matches).is_some();
        let mut spins = 0u32;
        while wait {
            spin_then_sleep_pause(&mut spins);
            let guard = self.lock_kcb();
            wait = self.executing_elsewhere(client, h_event, gpu_matches);
            drop(guard);
        }
    }

    pub(crate) fn has_pending(&self) -> bool {
        !self.stopped.load(Ordering::Acquire)
            && self.head.load(Ordering::Acquire) != self.tail.load(Ordering::Acquire)
    }

    /// Prevents any further `0x78`/`0x7e` kernel callback execution and discards queued items.
    #[allow(dead_code)]
    pub(crate) fn cancel_pending(&self) {
        self.stop_begin();
        self.discard_queued();
    }

    /// Invokes any queued `0x78`/`0x7e` kernel callbacks strictly outside RM locks.
    /// Matches `osEventNotificationWithInfo` (`0x10d130`) in 580.178.04 `nv-kernel.o_binary`.
    #[inline(never)]
    pub(crate) fn dispatch(&self) {
        loop {
            if self.stopped.load(Ordering::Acquire) {
                return;
            }
            if self.draining.swap(true, Ordering::AcqRel) {
                return;
            }
            loop {
                let guard = self.lock_kcb();
                if self.stopped.load(Ordering::Acquire) {
                    let tail = self.tail.load(Ordering::Relaxed);
                    self.head.store(tail, Ordering::Release);
                    drop(guard);
                    break;
                }
                let head = self.head.load(Ordering::Relaxed);
                let tail = self.tail.load(Ordering::Relaxed);
                if head == tail {
                    drop(guard);
                    break;
                }
                let cb = unsafe { *self.ring[(head as usize) % N].get() };
                self.head.store(head.wrapping_add(1), Ordering::Release);
                if cb.callback_fn == 0 {
                    drop(guard);
                    continue;
                }
                self.exec_gpu.store(cb.gpu, Ordering::Relaxed);
                self.exec_client.store(cb.client, Ordering::Relaxed);
                self.exec_handle.store(cb.h_event, Ordering::Relaxed);
                self.exec_thread
                    .store(current_thread_token(), Ordering::Relaxed);
                self.exec_active.store(true, Ordering::Release);
                drop(guard);
                unsafe {
                    if cb.class == nv_rs_core::rmapi::event::CLASS_KERNEL_CALLBACK {
                        let f: extern "C" fn(*mut c_void) =
                            core::mem::transmute(cb.callback_fn as usize);
                        f(cb.callback_arg as usize as *mut c_void);
                    } else if cb.class == nv_rs_core::rmapi::event::CLASS_KERNEL_CALLBACK_EX {
                        let f: extern "C" fn(*mut c_void, *mut c_void, u32, u32, u32) =
                            core::mem::transmute(cb.callback_fn as usize);
                        // NULL only where stock passes none (`osNotifyEvent`, a list notification without event
                        // data); a GSP-RM list post always has words (see `deliver_gsp_post`). The words past
                        // `ev_data_words` are zero, and the buffer holds an `NvNotification` (16 bytes, read by
                        // `FrameLockEvent`) so no callback read leaves it.
                        let mut ev_buf = [cb.ev_data[0], cb.ev_data[1], 0, 0];
                        let ev_ptr = if cb.ev_data_words != 0 {
                            ev_buf.as_mut_ptr().cast::<c_void>()
                        } else {
                            core::ptr::null_mut()
                        };
                        f(
                            cb.callback_arg as usize as *mut c_void,
                            ev_ptr,
                            cb.h_event,
                            cb.data,
                            cb.status,
                        );
                    }
                }
                {
                    let _guard = self.lock_kcb();
                    self.exec_active.store(false, Ordering::Release);
                    self.exec_thread.store(0, Ordering::Relaxed);
                    self.exec_seq.fetch_add(1, Ordering::AcqRel);
                }
            }
            self.draining.store(false, Ordering::Release);
            // Re-check after releasing `draining` to eliminate the 2-CPU lost-wakeup race
            // when a producer queues into `ring` right before `draining` clears.
            if !self.has_pending() {
                return;
            }
        }
    }

    pub(crate) fn start(&self) {
        self.stopped.store(false, Ordering::Release);
    }

    pub(crate) fn stop_begin(&self) {
        self.stopped.store(true, Ordering::Release);
    }

    fn discard_queued(&self) {
        let _guard = self.lock_kcb();
        let tail = self.tail.load(Ordering::Relaxed);
        self.head.store(tail, Ordering::Release);
        self.reserved.store(0, Ordering::Relaxed);
    }

    pub(crate) fn stop_drain(&self) {
        self.discard_queued();
        let mut spins = 0u32;
        while self.draining.load(Ordering::Acquire) || self.exec_active.load(Ordering::Acquire) {
            spin_then_sleep_pause(&mut spins);
        }
    }
}

impl Events {
    /// Remaining free slots in the deferred `0x78`/`0x7e` kernel callback ring.
    #[allow(dead_code)]
    pub(crate) fn kcb_free_slots(&self) -> usize {
        self.kcb.free_slots()
    }

    /// True once kernel-callback delivery has been stopped for GPU teardown.
    pub(crate) fn kcb_is_stopped(&self) -> bool {
        self.kcb.is_stopped()
    }

    #[cfg(test)]
    pub(crate) fn new_stopped_for_test() -> Self {
        let ev = GSP_EVENT_EMPTY.into_inner();
        ev.kcb.stop_begin();
        ev
    }

    /// Queues a `0x78`/`0x7e` kernel callback from GSP `EVENT_POST_EVENT` for post-lock delivery.
    pub(crate) fn queue_kernel_cb(&self, cb: PendingKernelCb) -> bool {
        self.kcb.queue(cb)
    }

    /// Reserves one slot in this GPU's deferred kernel-callback ring.
    #[allow(dead_code)]
    pub(crate) fn reserve_kernel_cb(&self) -> Option<KernelCbReservation<'_, KERNEL_CB_RING>> {
        self.kcb.reserve_slot()
    }

    /// Cancels all queued `0x78`/`0x7e` callbacks for `(client, h_event)` (or all callbacks for
    /// `client` when `h_event == 0`) without blocking. If a matching callback is currently
    /// executing on another thread, returns `Some(seq)` so the caller can pin the slot and join
    /// that execution via [`Self::wait_kernel_cb_exec`] strictly outside `nv_rs_rmapi_node_lock`.
    pub(crate) fn cancel_queued_kernel_cb(&self, client: u32, h_event: u32) -> Option<u32> {
        self.kcb.cancel_queued(client, h_event)
    }

    /// Waits until the callback execution observed at `seq` by [`Self::cancel_queued_kernel_cb`]
    /// has returned. Caller must NOT hold `nv_rs_rmapi_node_lock`.
    pub(crate) fn wait_kernel_cb_exec(&self, seq: u32) {
        self.kcb.wait_exec(seq);
    }

    /// Cancels all queued `0x78`/`0x7e` callbacks for `(client, h_event)` (or all callbacks for
    /// `client` when `h_event == 0`) and waits until any currently executing matching callback
    /// returns so the caller can safely free callback state.
    #[cfg(test)]
    pub(crate) fn cancel_kernel_cb(&self, client: u32, h_event: u32) {
        self.kcb.cancel(client, h_event);
    }

    pub(crate) fn has_pending_kcb(&self) -> bool {
        self.kcb.has_pending()
    }

    /// Prevents any further `0x78`/`0x7e` kernel callback execution and discards queued items.
    #[allow(dead_code)]
    pub(crate) fn cancel_pending_kcbs(&self) {
        self.kcb.cancel_pending();
    }

    /// Invokes any queued `0x78`/`0x7e` kernel callbacks strictly outside RM locks.
    pub(crate) fn dispatch_kernel_cbs(&self) {
        self.kcb.dispatch();
    }

    /// Dispatches pending display and kernel callbacks from the IRQ thread.
    ///
    /// # Safety
    /// Caller MUST NOT hold `nv_rs_rmapi_lock` or `nv_rs_rm_api_lock` (strict lock order).
    #[inline(never)]
    pub(crate) fn dispatch_modeset_pending(&self) {
        let pending = self.take_pending_modeset();
        let gpu_id = pending.gpu_id;
        let retry = dispatch_modeset_masks(pending, |kind, head_or_dpy, unplug_mask, vblank_edges| {
            crate::modeset_ffi::try_dispatch_irq(kind, gpu_id, head_or_dpy, unplug_mask, Some(vblank_edges))
        });
        if retry.vblank_heads != 0 || retry.plug_mask != 0 || retry.unplug_mask != 0 {
            for (head, edges) in retry.vblank_edges.iter().enumerate() {
                if retry.vblank_heads & (1 << head) != 0 {
                    self.vblank_pending_edges[head].fetch_max(*edges, Ordering::AcqRel);
                }
            }
            self.vblank_pending.fetch_or(retry.vblank_heads, Ordering::AcqRel);
            self.queue_hotplug(retry.plug_mask, retry.unplug_mask);
            // The acknowledged IRQ may be the last one, so kick the RM event worker.
            unsafe { nv_rs_rmapi_engine_events_later() };
        }
        self.dispatch_kernel_cbs();
        if SEMSURF_KCB.has_pending() {
            SEMSURF_KCB.dispatch();
        }
    }
}

/// Returns the undelivered portion of the snapshot after the first busy event.
fn dispatch_modeset_masks(
    mut pm: PendingModeset,
    mut dispatch: impl FnMut(DispIrqEventKind, u32, u32, u64) -> bool,
) -> PendingModeset {
    for head in 0..MAX_DISP_HEADS {
        let bit = 1 << head;
        if pm.vblank_heads & bit == 0 {
            continue;
        }
        if !dispatch(DispIrqEventKind::Vblank, head, 0, pm.vblank_edges[head as usize]) {
            return pm;
        }
        pm.vblank_heads &= !bit;
    }
    if (pm.plug_mask != 0 || pm.unplug_mask != 0)
        && dispatch(DispIrqEventKind::Hotplug, pm.plug_mask, pm.unplug_mask, 0)
    {
        pm.plug_mask = 0;
        pm.unplug_mask = 0;
    }
    pm
}

/// Delivers a snapshot from the RM event worker, which has released the node mutex.
/// IRQ teardown joins the IRQ thread only, so the worker can wait on `rm_api`.
#[inline(never)]
pub(crate) fn dispatch_one_modeset(pm: PendingModeset) {
    dispatch_modeset_masks(pm, |kind, head_or_dpy, unplug_mask, vblank_edges| {
        crate::modeset_ffi::dispatch_irq(kind, pm.gpu_id, head_or_dpy, unplug_mask, Some(vblank_edges));
        true
    });
    crate::ga10x::dispatch_pending_kcb_for_gpu(pm.gpu_id);
    if SEMSURF_KCB.has_pending() {
        SEMSURF_KCB.dispatch();
    }
}

struct EventsTopBus<'a> {
    e: &'a Events,
}

impl Ga10xTopBus for EventsTopBus<'_> {
    #[inline(always)]
    fn rd32(&mut self, addr: u32) -> u32 {
        rd(self.e.pci, addr)
    }

    #[inline(always)]
    fn wr32(&mut self, addr: u32, val: u32) {
        wr(self.e.pci, addr, val);
    }

    #[inline(always)]
    fn record_seen(&mut self, slot: usize) {
        self.e.seen[slot].fetch_add(1, Ordering::Relaxed);
    }

    #[inline(always)]
    fn fast_post_nonstall(&mut self, engine_slots: u32) -> u32 {
        let rem = fast_post_nonstall(self.e.gpu.load(Ordering::Acquire), engine_slots);
        if rem != engine_slots {
            self.e.posts.fetch_add(1, Ordering::Relaxed);
        }
        rem
    }

    #[inline(always)]
    fn queue_pending(&mut self, rm_slots: u32) {
        self.e.pending.fetch_or(rm_slots, Ordering::AcqRel);
    }

    #[inline(always)]
    fn service_fault(&mut self) -> u32 {
        NONE
    }

    #[inline(always)]
    fn ack_gsp(&mut self) {
        // Acknowledge GSP Falcon SWGEN0/HALT stall interrupt (`kgspService_TU102`;
        // `kflcnIntrRetrigger_GA100` on Ampere+, no-op on Turing per `g_kernel_falcon_nvoc.c:645-649`).
        let stat = rd(self.e.pci, GSP_IRQSTAT);
        if stat != u32::MAX {
            let ack = stat & GSP_IRQ_HOST_BITS;
            if ack != 0 {
                self.e.unhandled_gsp.store(0, Ordering::Relaxed);
                wr(self.e.pci, GSP_IRQSCLR, ack);
                if self.e.msi_policy.should_retrigger_gsp(ack) {
                    wr(self.e.pci, GSP_INTR_RETRIGGER, 1);
                }
            } else if self.e.unhandled_gsp.fetch_add(1, Ordering::Relaxed) >= 7 {
                self.e.mask_slot(SLOT_GSP);
            }
        }
    }

    #[inline(always)]
    fn ack_disp(&mut self) -> (bool, bool) {
        // Acknowledge NVDisplay low-latency interrupts (`kdispServiceLowLatencyIntrs_KERNEL`):
        // AWAKEN (flip completion), WIN_SEM, RG_LINE, RG_SEM, and HEAD_TIMING VBLANK.
        // Note: read masked status from `0x611c00 + 4*head`, W1C clear in `0x611800 + 4*head`.
        let mut vblank_heads = 0u32;
        let mut disp_rm_events = false;
        let mut handled_disp = false;
        let disp_evt = rd(self.e.pci, PDISP_EVT_DISPATCH);
        if disp_evt != u32::MAX {
            if (disp_evt & PDISP_EVT_DISPATCH_AWAKEN_BIT) != 0 {
                let win = rd(self.e.pci, PDISP_EVT_STAT_AWAKEN_WIN);
                if win != 0 && win != u32::MAX {
                    wr(self.e.pci, PDISP_EVT_STAT_AWAKEN_WIN, win);
                    self.e.awaken_win_pending.fetch_or(win, Ordering::AcqRel);
                    handled_disp = true;
                    disp_rm_events = true;
                }
                let other = rd(self.e.pci, PDISP_EVT_STAT_AWAKEN_OTHER);
                if other != u32::MAX && (other & 1) != 0 {
                    wr(self.e.pci, PDISP_EVT_STAT_AWAKEN_OTHER, 1);
                    self.e.awaken_core_pending.fetch_or(1, Ordering::AcqRel);
                    handled_disp = true;
                    disp_rm_events = true;
                }
            }
            if (disp_evt & PDISP_EVT_DISPATCH_WIN_SEM_BIT) != 0 {
                let en_other = rd(self.e.pci, PDISP_EVT_EN_OTHER);
                if en_other != u32::MAX && (en_other & PDISP_EVT_EN_OTHER_WIN_SEM_BIT) != 0 {
                    let wsem = rd(self.e.pci, PDISP_EVT_STAT_WIN_SEM);
                    if wsem != 0 && wsem != u32::MAX {
                        wr(self.e.pci, PDISP_EVT_STAT_WIN_SEM, wsem);
                        self.e.win_sem_pending.fetch_or(wsem, Ordering::AcqRel);
                        handled_disp = true;
                        disp_rm_events = true;
                    }
                }
            }
        }
        for head in 0..MAX_DISP_HEADS {
            let s = rd(self.e.pci, PDISP_HEAD_TIMING_STAT_BASE + 4 * head);
            if s == 0 || s == u32::MAX {
                continue;
            }
            let mut clr = 0u32;
            let vb_last = s & PDISP_HEAD_TIMING_VBLANK_BIT;
            if vb_last != 0 {
                clr |= vb_last;
                vblank_heads |= 1 << head;
                if let Some(edges) = count_vblank_edge(self.e.gpu.load(Ordering::Relaxed), head) {
                    self.e.vblank_pending_edges[head as usize].fetch_max(edges, Ordering::AcqRel);
                }
            }
            let vb_rg = s & PDISP_HEAD_TIMING_RG_VBLANK_BIT;
            if vb_rg != 0 {
                clr |= vb_rg;
            }
            let rgl = s & PDISP_HEAD_TIMING_RG_LINE_MASK;
            if rgl != 0 {
                clr |= rgl;
            }
            let rgs = s & PDISP_HEAD_TIMING_RG_SEM_MASK;
            if rgs != 0 {
                clr |= rgs;
                self.e.rg_sem_pending[head as usize]
                    .fetch_or((rgs >> 16) & 0x3f, Ordering::AcqRel);
                disp_rm_events = true;
            }
            if clr != 0 {
                wr(self.e.pci, PDISP_HEAD_TIMING_EVT_STAT_BASE + 4 * head, clr);
                handled_disp = true;
            }
        }
        if vblank_heads != 0 {
            self.e.vblank_pending.fetch_or(vblank_heads, Ordering::AcqRel);
        }
        {
            let _disp_guard = DispIrqGuard::acquire(self.e.pci);
            let mut masked_storm = false;
            if handled_disp {
                self.e.unhandled_disp.store(0, Ordering::Relaxed);
                self.e.disp_storm_masked.store(false, Ordering::Release);
                self.e.disp_storm_rearm_used.store(false, Ordering::Release);
            } else if self.e.unhandled_disp.fetch_add(1, Ordering::Relaxed) >= 7 {
                // Unacknowledged display vector: mask its leaf bit so it cannot storm.
                self.e.mask_slot(SLOT_DISP);
                self.e.disp_masked.fetch_add(1, Ordering::Relaxed);
                self.e.disp_storm_masked.store(true, Ordering::Release);
                masked_storm = true;
            }
            if !masked_storm && self.e.msi_policy.should_retrigger_disp() {
                // Blackwell NVDisplay v05_01+ requires pulsing `NV_PDISP_FE_INTR_RETRIGGER(1)`
                // (`DISP_INTERRUPT_VECTOR_LOW_LATENCY`, `kern_disp_0501.c:420-431`, `kern_disp.c:1309, 1882`)
                // after servicing `DISP_LOW` so subsequent VBLANK/AWAKEN/WIN_SEM edges fire.
                wr(self.e.pci, PDISP_FE_INTR_RETRIGGER_LOW, 1);
            }
        }
        (vblank_heads != 0, disp_rm_events)
    }
}

unsafe extern "C" fn ga10x_top(ctx: *mut c_void, _vector: u32) -> u32 {
    let e = unsafe { &*ctx.cast::<Events>() };
    e.irqs.fetch_add(1, Ordering::Relaxed);
    // First few interrupts only: how many deliveries the single MSI really carried. A session that
    // never sees a display interrupt then differs from one whose MSI stopped after N deliveries.
    let n = e.irqs.load(Ordering::Relaxed);
    if n <= 8 {
        ga10x_gsp::note(
            e.pci,
            b"events: msi#, top, nleaf\0",
            n,
            u64::from(e.top),
            e.nleaf as u64,
            0,
        );
    }
    let cfg = Ga10xTopConfig {
        vecs: &e.vec,
        leaves: &e.leaf[..e.nleaf],
        top_mask: e.top,
        leaf0: e.leaf0,
        msi_policy: e.msi_policy,
        fault_attached: false,
        fault_top_bit: 0,
        slot_gsp: SLOT_GSP,
        slot_disp: SLOT_DISP,
    };
    let mut bus = EventsTopBus { e };
    execute_ga10x_top(&mut bus, &cfg)
}

unsafe extern "C" fn ga10x_thread(ctx: *mut c_void, _vector: u32) {
    unsafe {
        let e = &*ctx.cast::<Events>();
        if e.on.load(Ordering::Acquire) {
            let gpu = e.gpu.load(Ordering::Relaxed);
            run_ga10x_thread_dispatch(
                || e.dispatch_modeset_pending(),
                |on_retry| post_with_hook(gpu, &e.pending, &e.on, &e.posts, &e.busy, on_retry),
            );
        }
    }
}

unsafe extern "C" fn ga10x_mask(ctx: *mut c_void) -> i32 {
    unsafe {
        let e = &*ctx.cast::<Events>();
        wr(e.pci, INTR + 0x1610, e.top); // TOP_EN_CLEAR
        for &leaf in e.leaf[..e.nleaf].iter() {
            wr(e.pci, INTR + 0x1400 + 4 * leaf, e.leaf_bits(leaf)); // LEAF_EN_CLEAR
        }
        0
    }
}

unsafe extern "C" fn ga10x_unmask(ctx: *mut c_void) -> i32 {
    unsafe {
        let e = &*ctx.cast::<Events>();
        let _disp_guard = DispIrqGuard::acquire(e.pci);
        for &leaf in e.leaf[..e.nleaf].iter() {
            let en = e.leaf_bits(leaf);
            wr(e.pci, INTR + 0x1000 + 4 * leaf, en); // stale ones cleared
            wr(e.pci, INTR + 0x1200 + 4 * leaf, en); // LEAF_EN_SET
        }
        if e.vec[SLOT_DISP] != u32::MAX {
            e.unhandled_disp.store(0, Ordering::Relaxed);
            e.disp_storm_masked.store(false, Ordering::Release);
            e.disp_storm_rearm_used.store(false, Ordering::Release);
        }
        wr(e.pci, INTR + 0x1608, e.top); // TOP_EN_SET
        if e.msi_policy.should_retrigger_disp() && e.vec[SLOT_DISP] != u32::MAX {
            wr(e.pci, PDISP_FE_INTR_RETRIGGER_LOW, 1);
        }
        if e.msi_policy.should_rearm_msi_on_unmask() {
            wr(e.pci, MSI_REARM, 0);
        }
        0
    }
}

static GA10X_OPS: IrqCallbacks = IrqCallbacks {
    mask: ga10x_mask,
    unmask: ga10x_unmask,
    top: ga10x_top,
    thread: ga10x_thread,
};

/// At boot: GSP-RM's kernel interrupt table (`NV2080_CTRL_CMD_INTERNAL_INTR_GET_KERNEL_TABLE` 0x20800a5c, 0x840
/// bytes on R580/615 and 0x850 bytes on 620/621: tableLen, table[128] of { u16 engineIdx; u32 pmcIntrMask,
/// vectorStall, vectorNonStall }), the GR0 (`MC_ENGINE_IDX_GR0` 84) and CE0..9 (15..24) non-stall vectors,
/// then prepare the PCI IRQs for our handler. The IRQs are armed when the first event is registered ([`arm`]).
#[inline(never)]
pub(crate) fn setup(g: &mut Ga10xGpu) -> Result<(), i32> {
    let msi_policy = GspSingleMsiPolicy::for_boot_id(&g.boot_id());
    let (pci, gpu_id) = (g.pci, g.gpu_id);
    let e = g.events_mut();
    e.pci = pci;
    e.msi_policy = GspSingleMsiPolicy::default();
    e.gpu.store(gpu_id, Ordering::Relaxed);
    e.pending.store(0, Ordering::Release);
    e.sleep_quiesced.store(false, Ordering::Release);
    e.unhandled_disp.store(0, Ordering::Relaxed);
    e.disp_storm_masked.store(false, Ordering::Release);
    e.disp_storm_rearm_used.store(false, Ordering::Release);
    for v in e.vec.iter_mut() {
        *v = u32::MAX;
    }
    if !unsafe { nv_rs_ga10x_events_enabled() } {
        return Ok(());
    }
    let gmc = g.gmc();
    let table_bytes = fw::intr_kernel_table_param_size(gmc);
    let mut p = crate::ga10x_mem::params(table_bytes)?;
    let (c, s) = (g.mem.info.client, g.mem.info.subdevice);
    let st = g.rm_control(
        c,
        s,
        fw::CMD_INTERNAL_INTR_GET_KERNEL_TABLE,
        &mut p.get()[..table_bytes],
    )?;
    if st != 0 {
        return Err(crate::ga10x::status_to_errno(st));
    }
    let b = &p.get()[..table_bytes];
    let e = g.events_mut();
    let n = fw::rd32(b, 0).unwrap_or(0).min(128) as usize;
    for i in 0..n {
        let r = 4 + 16 * i;
        let idx = fw::rd16(b, r).unwrap_or(0);
        let stall = fw::rd32(b, r + 8).unwrap_or(u32::MAX);
        let nonstall = fw::rd32(b, r + 12).unwrap_or(u32::MAX);
        match idx {
            // GR0 & CE0..9 use non-stall vectors (+12).
            84 => {
                if nonstall != u32::MAX && nonstall < 32 * 64 {
                    e.vec[0] = nonstall;
                }
            }
            15..=24 => {
                if nonstall != u32::MAX && nonstall < 32 * 64 {
                    e.vec[1 + usize::from(idx - 15)] = nonstall;
                }
            }
            // NVDEC0..7 (`MC_ENGINE_IDX_NVDEC0..7` 0x41..=0x48), NVENC0..3 (0x26..=0x29),
            // NVJPG0 (0x33), OFA0 (0x51), SEC2 (0x2f) use non-stall vectors (+12).
            0x41..=0x48 => {
                if nonstall != u32::MAX && nonstall < 32 * 64 {
                    e.vec[SLOT_NVDEC0 + usize::from(idx - 0x41)] = nonstall;
                }
            }
            0x26..=0x29 => {
                if nonstall != u32::MAX && nonstall < 32 * 64 {
                    e.vec[SLOT_NVENC0 + usize::from(idx - 0x26)] = nonstall;
                }
            }
            0x33 => {
                if nonstall != u32::MAX && nonstall < 32 * 64 {
                    e.vec[SLOT_NVJPG0] = nonstall;
                }
            }
            0x51 => {
                if nonstall != u32::MAX && nonstall < 32 * 64 {
                    e.vec[SLOT_OFA0] = nonstall;
                }
            }
            0x2f => {
                if nonstall != u32::MAX && nonstall < 32 * 64 {
                    e.vec[SLOT_SEC2] = nonstall;
                }
            }
            // MC_ENGINE_IDX_FIFO (0x04) non-stall vector (`intrServiceNonStall_TU102` 0x22996c).
            0x04 => {
                if nonstall != u32::MAX && nonstall < 32 * 64 {
                    e.vec[SLOT_FIFO] = nonstall;
                }
            }
            // MC_ENGINE_IDX_GSP (0x32) uses stall vector (+8) for async MSGQ events.
            0x32 => {
                if stall != u32::MAX && stall < 32 * 64 {
                    e.vec[SLOT_GSP] = stall;
                }
            }
            _ => {}
        }
    }
    // MC_ENGINE_IDX_DISP (0x02) on Ampere/Turing and MC_ENGINE_IDX_DISP_LOW (0xb1 on R580,
    // 0xb5 on GMCAPI/R620+, engine_idx.h:163 / :168) on Ada/Hopper+.
    e.vec[SLOT_DISP] = fw::resolve_disp_stall_vector(b, gmc);
    e.recompute_leaves();
    ga10x_gsp::note(
        pci,
        b"events: GR0, CE2, CE3 non-stall vectors, leaf registers\0",
        u64::from(e.vec[0]),
        u64::from(e.vec[3]),
        u64::from(e.vec[4]),
        e.nleaf as u64,
    );
    ga10x_gsp::note(
        pci,
        b"events: GSP, DISP_LOW stall vectors\0",
        u64::from(e.vec[SLOT_GSP]),
        u64::from(e.vec[SLOT_DISP]),
        0,
        0,
    );
    if e.nleaf == 0 {
        return Err(ENODEV);
    }
    let mut irq = core::ptr::null_mut();
    // Derive IRQ callback context from the root `Heap<Events>::into_raw()` pointer,
    // not `&mut Events`, and store `msi_policy` / `irq` via that same raw pointer so
    // Stacked Borrows provenance for `ctx` stays valid across IRQ callbacks.
    let ev_raw = g.events_raw();
    let ctx = ev_raw.cast::<c_void>();
    // SAFETY: `ev_raw` points to the live out-of-line `Heap<Events>` allocation kept valid
    // until `Ga10xGpu::drop` (which checks `!has_live_irq()` after `Slot::drain_irq_readers()`).
    let rc = unsafe { nv_rs_irq_prepare(g.pci, MSIX | MSI | INTX, 8, &GA10X_OPS, ctx, &mut irq) };
    if rc != 0 {
        return Err(rc);
    }
    // SAFETY: `nv_rs_irq_prepare` succeeded and returned an initialized, unarmed IRQ handle.
    let mode = unsafe { nv_rs_irq_mode(irq) };
    // SAFETY: The IRQ handle is not armed yet during pre-`ACTIVE` setup; writing through
    // `ev_raw` preserves `ctx`'s Stacked Borrows tag instead of creating a new `&mut Events`.
    unsafe {
        (*ev_raw).msi_policy = msi_policy.with_single_msi(mode == MSI);
        (*ev_raw).irq.store(irq, Ordering::Release);
    }
    Ok(())
}

/// A non-stall event was registered on a subdevice of the GPU: the interrupts go on (once).
/// Returns whether they are on: false without an interrupt vector or when arming it failed.
#[inline(never)]
pub(crate) fn arm(g: &mut Ga10xGpu) -> bool {
    let e = g.events();
    let irq = e.irq.load(Ordering::Acquire);
    if irq.is_null() {
        return false;
    }
    if e.armed.load(Ordering::Acquire) {
        return true;
    }
    e.gpu.store(g.gpu_id, Ordering::Relaxed);
    e.kcb.start();
    e.on.store(true, Ordering::Release);
    let rc = unsafe { nv_rs_irq_arm(irq) };
    if rc == 0 {
        e.disp_storm_rearm_used.store(false, Ordering::Release);
        e.armed.store(true, Ordering::Release);
        // The interrupts go on at the first event, long after GSP-RM booted, and by then the Falcon's SWGEN0
        // is already set (seen as IRQSTAT 0x40 on GA106). The source is edge triggered
        // (`kgspService_TU102`: "Clear edge triggered interrupt BEFORE ... servicing it"), so a bit that is
        // already set sends nothing more: no GSP interrupt arrives, and what GSP-RM posts waits in its
        // queue for the next RPC. Have the engine send it again, as the service routine does after an
        // acknowledge (`kflcnIntrRetrigger_GA100`); the handler then acknowledges and drains.
        let stat = rd(g.pci, GSP_IRQSTAT);
        if e.vec[SLOT_GSP] != u32::MAX
            && stat != u32::MAX
            && e.msi_policy.should_retrigger_gsp(stat & GSP_IRQ_HOST_BITS)
        {
            wr(g.pci, GSP_INTR_RETRIGGER, 1);
        }
    } else {
        e.on.store(false, Ordering::Release);
    }
    ga10x_gsp::note(
        g.pci,
        b"events: on (rc, GPU, TOP_EN)\0",
        rc as u64,
        u64::from(g.gpu_id),
        u64::from(rd(g.pci, INTR + 0x1608)),
        0,
    );
    rc == 0
}

/// Masks the interrupts for a system sleep, or enables them again, if they were on. What is registered stays.
#[inline(never)]
pub(crate) fn sleep(g: &mut Ga10xGpu, stop: bool) -> Result<(), i32> {
    let e = g.events();
    if stop {
        e.set_sleep_quiesced(true);
    }
    let irq = e.irq.load(Ordering::Acquire);
    if irq.is_null() || !e.armed.load(Ordering::Acquire) {
        if !stop {
            e.set_sleep_quiesced(false);
        }
        return Ok(());
    }
    // SAFETY: a live interrupt owner; the RM API lock keeps it so.
    match unsafe { if stop { nv_rs_irq_quiesce(irq) } else { nv_rs_irq_arm(irq) } } {
        0 => {
            if !stop {
                wr(g.pci, GSP_INTR_RETRIGGER, 1); // as in `arm`
                e.set_sleep_quiesced(false);
            }
            Ok(())
        }
        e => Err(e),
    }
}

/// At teardown: the enables off, the handler and the vector freed.
#[inline(never)]
pub(crate) fn stop(g: &mut Ga10xGpu, hardware_live: bool) {
    let e = g.events();
    e.on.store(false, Ordering::Release);
    e.kcb.stop_begin();
    e.pending.store(0, Ordering::Release);
    let mut closed = true;
    let irq = e.irq.swap(core::ptr::null_mut(), Ordering::AcqRel);
    if !irq.is_null() {
        let close_rc = unsafe {
            if hardware_live {
                nv_rs_irq_close(irq)
            } else {
                nv_rs_irq_close_lost(irq)
            }
        };
        if close_rc != 0 {
            // Preserve the handle so a subsequent stop/teardown can retry instead of leaking
            // a registered IRQ owner.
            e.irq.store(irq, Ordering::Release);
            closed = false;
            ga10x_gsp::note(
                g.pci,
                b"events: irq close failed (rc, GPU)\0",
                close_rc as u64,
                u64::from(g.gpu_id),
                0,
                0,
            );
        } else {
            ga10x_gsp::note(
                g.pci,
                b"events: stopped (interrupts, GR0 seen, posts, busy retries)\0",
                e.irqs.load(Ordering::Relaxed),
                e.seen[0].load(Ordering::Relaxed),
                e.posts.load(Ordering::Relaxed),
                e.busy.load(Ordering::Relaxed),
            );
            ga10x_gsp::note(
                g.pci,
                b"events: stopped (GSP seen, DISP seen, unhandled GSP, unhandled DISP)\0",
                e.seen[SLOT_GSP].load(Ordering::Relaxed),
                e.seen[SLOT_DISP].load(Ordering::Relaxed),
                u64::from(e.unhandled_gsp.load(Ordering::Relaxed)),
                u64::from(e.unhandled_disp.load(Ordering::Relaxed)),
            );
        }
    }
    e.kcb.stop_drain();
    if closed {
        // The IRQ thread can no longer restore undelivered modeset events.
        e.vblank_pending.store(0, Ordering::Release);
        e.hotplug_plug_pending.store(0, Ordering::Release);
        e.hotplug_unplug_pending.store(0, Ordering::Release);
        e.armed.store(false, Ordering::Release);
        // The GPU's vblank edge entry stays with its registrations (`VblankEdgeTable::unhold` gives it back): one that
        // outlives the interrupt is notified again once it is armed.
        e.vblank_pending_edges.iter().for_each(|edges| edges.store(0, Ordering::Release));
    }
}

/// Enables or disables hardware head VBLANK timing interrupts for `head` (0..4) on a GA10x+ GPU:
/// `NV_PDISP_FE_RM_INTR_EN_HEAD_TIMING(head)` (`0x611d80 + 4*head`, `v04_00..v05_01`) or
/// `NV_PDISP_FE_RM_INTR_EN1_HEAD_TIMING(head)` (`0x611ef0 + 4*head`, `v05_02+` Blackwell).
/// Returns false when the head has no such interrupt or the register could not be read (nothing written).
#[inline(never)]
pub(crate) fn set_vblank_intr(g: &mut Ga10xGpu, head: u32, enable: bool) -> bool {
    let e = g.events();
    if head >= MAX_DISP_HEADS || e.pci.is_null() {
        return false;
    }
    // Without a display stall vector (`fw::resolve_disp_stall_vector`) no VBLANK reaches the IRQ path: enabling one
    // would accept a registration that is never notified. Only the enable is refused; the other vectors are unaffected.
    if enable && e.vec[SLOT_DISP] == u32::MAX {
        return false;
    }
    let en_reg = e.msi_policy.vblank_intr_en_reg(head);
    let Some(cur) = ({
        let _disp_guard = DispIrqGuard::acquire(e.pci);
        set_vblank_intr_locked(
            e,
            head,
            enable,
            |off| rd(e.pci, off),
            |off, val| wr_rc(e.pci, off, val),
        )
    }) else {
        return false;
    };
    crate::gsp_route::trace(
        b"vblank intr (head, enable, EN before, EN after)\0",
        head,
        u32::from(enable),
        cur,
        rd(e.pci, en_reg),
    );
    crate::gsp_route::trace(
        b"vblank intr state (DISP seen, unhandled DISP, DISP masked, armed)\0",
        e.seen[SLOT_DISP].load(Ordering::Relaxed) as u32,
        e.unhandled_disp.load(Ordering::Relaxed),
        e.disp_masked.load(Ordering::Relaxed),
        u32::from(e.armed.load(Ordering::Acquire)),
    );
    true
}

fn set_vblank_intr_locked(
    e: &Events,
    head: u32,
    enable: bool,
    rd32: impl Fn(u32) -> u32,
    mut wr32: impl FnMut(u32, u32) -> i32,
) -> Option<u32> {
    let en_reg = e.msi_policy.vblank_intr_en_reg(head);
    let cur = rd32(en_reg);
    if cur == u32::MAX {
        return None;
    }
    if enable {
        let v = e.vec[SLOT_DISP];
        if v == u32::MAX {
            return None;
        }
        let armed = e.armed.load(Ordering::Acquire);
        let leaf_masked = e.disp_leaf_masked_checked(v, armed, &rd32)?;
        // Clear stale VBLANK status in W1C `NV_PDISP_FE_EVT_STAT_HEAD_TIMING(head)` (`0x611800 + 4*head`,
        // matching `kheadWriteVblankIntrEnable_KERNEL_{v04_00,v05_02}` -> `kheadResetPendingLastData_v03_00`).
        if wr32(
            PDISP_HEAD_TIMING_EVT_STAT_BASE + 4 * head,
            PDISP_HEAD_TIMING_VBLANK_BIT,
        ) != 0
        {
            return None;
        }
        if wr32(en_reg, cur | PDISP_HEAD_TIMING_VBLANK_BIT) != 0 {
            return None;
        }
        let head_was_disabled = (cur & PDISP_HEAD_TIMING_VBLANK_BIT) == 0;
        let was_storm_masked = armed && e.disp_storm_masked.load(Ordering::Acquire);
        if e.finish_vblank_enable(
            v,
            armed,
            leaf_masked,
            was_storm_masked,
            head_was_disabled,
            false,
            &mut wr32,
        ) != 0
        {
            return None;
        }
    } else if wr32(en_reg, cur & !PDISP_HEAD_TIMING_VBLANK_BIT) != 0 {
        return None;
    }
    Some(cur)
}

impl Events {
    #[inline]
    fn disp_leaf_masked_checked(
        &self,
        v: u32,
        armed: bool,
        rd32: &impl Fn(u32) -> u32,
    ) -> Option<bool> {
        if !armed {
            return Some(false);
        }
        let leaf_en = rd32(INTR + 0x1200 + 4 * (v / 32));
        if leaf_en == u32::MAX {
            return None;
        }
        Some((leaf_en & (1 << (v % 32))) == 0)
    }

    #[inline]
    fn finish_vblank_enable(
        &self,
        v: u32,
        armed: bool,
        leaf_masked: bool,
        was_storm_masked: bool,
        head_was_disabled: bool,
        from_kms_rearm: bool,
        wr32: &mut impl FnMut(u32, u32) -> i32,
    ) -> i32 {
        if armed && (leaf_masked || was_storm_masked) {
            let clear_off = INTR + 0x1000 + 4 * (v / 32);
            let en_off = INTR + 0x1200 + 4 * (v / 32);
            let bit = 1 << (v % 32);
            let rc = wr32(clear_off, bit);
            if rc != 0 {
                return rc;
            }
            let rc = wr32(en_off, bit);
            if rc != 0 {
                return rc;
            }
            if self.msi_policy.should_retrigger_disp() {
                let rc = wr32(PDISP_FE_INTR_RETRIGGER_LOW, 1);
                if rc != 0 {
                    return rc;
                }
            }
            if self.msi_policy.should_rearm_msi_on_unmask() {
                let rc = wr32(MSI_REARM, 0);
                if rc != 0 {
                    return rc;
                }
            }
            self.disp_storm_masked.store(false, Ordering::Release);
            self.unhandled_disp.store(0, Ordering::Relaxed);
            self.disp_storm_rearm_used
                .store(from_kms_rearm, Ordering::Release);
        } else {
            if head_was_disabled && armed && self.msi_policy.should_retrigger_disp() {
                let rc = wr32(PDISP_FE_INTR_RETRIGGER_LOW, 1);
                if rc != 0 {
                    return rc;
                }
            }
            if !from_kms_rearm && armed {
                self.disp_storm_rearm_used.store(false, Ordering::Release);
            }
        }
        0
    }

    pub(crate) fn has_live_irq(&self) -> bool {
        !self.irq.load(Ordering::Acquire).is_null()
    }

    pub(crate) fn set_sleep_quiesced(&self, quiesced: bool) {
        self.sleep_quiesced.store(quiesced, Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn is_sleep_quiesced(&self) -> bool {
        self.sleep_quiesced.load(Ordering::Acquire)
    }
}

/// Strictly spinlock/IRQ-safe per-head VBLANK interrupt verification and re-arm:
/// ensures `NV_PDISP_FE_RM_INTR_EN*_HEAD_TIMING(head)` bit 1 is set and unmasks
/// `SLOT_DISP` (plus NVDisplay retrigger + single-MSI XVE rearm) if storm-masked or leaf-disabled.
#[inline(never)]
pub(crate) fn rearm_vblank_intr_irqsafe(e: &Events, head: u32) -> i32 {
    if head >= MAX_DISP_HEADS {
        return EINVAL;
    }
    if e.pci.is_null() {
        return ENODEV;
    }
    rearm_vblank_intr_with(
        e,
        head,
        |off| rd(e.pci, off),
        |off, val| wr_rc(e.pci, off, val),
    )
}

fn rearm_vblank_intr_with(
    e: &Events,
    head: u32,
    rd32: impl Fn(u32) -> u32,
    mut wr32: impl FnMut(u32, u32) -> i32,
) -> i32 {
    if head >= MAX_DISP_HEADS {
        return EINVAL;
    }
    let v = e.vec[SLOT_DISP];
    if v == u32::MAX || e.sleep_quiesced.load(Ordering::Acquire) {
        return ENODEV;
    }
    let armed = e.armed.load(Ordering::Acquire);
    if !armed {
        return ENODEV;
    }
    let _disp_guard = DispIrqGuard::acquire(e.pci);
    let en_reg = e.msi_policy.vblank_intr_en_reg(head);
    let cur_en = rd32(en_reg);
    if cur_en == u32::MAX {
        return -5; // -EIO: PCI read fault / lost device
    }
    let Some(leaf_masked) = e.disp_leaf_masked_checked(v, armed, &rd32) else {
        return -5; // -EIO: PCI read fault / lost device
    };
    let was_storm_masked = e.disp_storm_masked.load(Ordering::Acquire);
    if (leaf_masked || was_storm_masked) && e.disp_storm_rearm_used.load(Ordering::Acquire) {
        return -16; // -EBUSY: shared display leaf already storm-recovered once without a handled IRQ
    }
    let was_disabled = (cur_en & PDISP_HEAD_TIMING_VBLANK_BIT) == 0;
    if was_disabled {
        let rc = wr32(en_reg, cur_en | PDISP_HEAD_TIMING_VBLANK_BIT);
        if rc != 0 {
            return rc;
        }
    }
    e.finish_vblank_enable(
        v,
        armed,
        leaf_masked,
        was_storm_masked,
        was_disabled,
        true,
        &mut wr32,
    )
}

/// The deferred retry (rmapi_node.c's work item, under the RM API node's lock): every slot still pending on a GA10x
/// GPU or a V100 whose events are on is posted through `post_now(gpu, slots)`. Returns the number of GA10x GPUs
/// with snapshotted modeset IRQ work written into `modeset_out` for dispatch after `nv_rs_rmapi_lock` is released.
pub(crate) fn retry(
    mut post_now: impl FnMut(u32, u32),
    modeset_out: &mut [PendingModeset],
) -> usize {
    let mut modeset_n = 0usize;
    crate::ga10x::each_active(|g| {
        let e = g.events();
        if e.on.load(Ordering::Acquire) {
            // The GPU is read before the swap and `on` checked again after it: a concurrent
            // `stop` clears `on` and releases the slot, so a word taken then is not posted.
            let gpu = e.gpu.load(Ordering::Acquire);
            let mut p = e.pending.swap(0, Ordering::AcqRel);
            if g.has_posted_events()
                || g.ecc_ack_owed()
                || g.has_rc_notify()
                || g.has_pending_gsp_msgq()
                || crate::gsp_route::has_deferred_kcbs(g.gpu_id)
            {
                p |= 1 << SLOT_GSP;
            }
            if p != 0 {
                if e.on.load(Ordering::Acquire) {
                    post_now(gpu, p);
                    e.posts.fetch_add(1, Ordering::Relaxed);
                } else {
                    // Paused (or stopping, which clears the table afterwards): keep the word.
                    e.pending.fetch_or(p, Ordering::AcqRel);
                }
            }
            let pm = e.take_pending_modeset();
            if (pm.vblank_heads != 0
                || pm.plug_mask != 0
                || pm.unplug_mask != 0
                || e.has_pending_kcb())
                && modeset_n < modeset_out.len()
            {
                modeset_out[modeset_n] = pm;
                modeset_n += 1;
            }
        } else {
            // no GSP slot is posted while events are off: an owed ECC ack is sent here (flush_async reschedules a
            // send that published nothing, up to its retry limit)
            if g.ecc_ack_owed() {
                g.flush_ecc_ack();
            }
            if crate::gsp_route::has_deferred_kcbs(g.gpu_id)
                && !crate::gsp_route::flush_deferred_kcbs(g, g.gpu_id)
            {
                unsafe { nv_rs_rmapi_engine_events_later() };
            }
            if e.has_pending_kcb() && modeset_n < modeset_out.len() {
                modeset_out[modeset_n] = PendingModeset {
                    gpu_id: g.gpu_id,
                    ..PendingModeset::default()
                };
                modeset_n += 1;
            }
        }
    });
    for (idx, cell) in GSP_EVENTS.0.iter().enumerate() {
        let mut cur = GSP_EVENT_STATE[idx].load(Ordering::Acquire);
        let entered = loop {
            if (cur >> GSP_SLOT_STATE_SHIFT) != GSP_SLOT_ACTIVE {
                break false;
            }
            if (cur & GSP_SLOT_READER_MASK) == GSP_SLOT_READER_MASK {
                break false;
            }
            match GSP_EVENT_STATE[idx].compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::Acquire,
                Ordering::Acquire,
            ) {
                Ok(_) => break true,
                Err(next) => cur = next,
            }
        };
        if !entered {
            continue;
        }
        let (gpu, p) = {
            let e = unsafe { &*cell.get() };
            if e.on.load(Ordering::Acquire) {
                let gpu = e.gpu.load(Ordering::Acquire);
                let p = e.pending.swap(0, Ordering::AcqRel);
                if p != 0 && e.on.load(Ordering::Acquire) {
                    e.posts.fetch_add(1, Ordering::Relaxed);
                    (gpu, p)
                } else {
                    if p != 0 {
                        e.pending.fetch_or(p, Ordering::AcqRel);
                    }
                    (0, 0)
                }
            } else {
                (0, 0)
            }
        };
        // Release the reader refcount before `post_now` so `stop_gsp_slot` never blocks
        // waiting on a callback while the caller may hold RMAPI locks. If `stop_gsp_slot`
        // already closed the IRQ and handed off reclamation (`GSP_SLOT_STOPPING_IRQ_CLOSED`),
        // the last exiting reader owns resetting slot storage and freeing the slot.
        let prev = GSP_EVENT_STATE[idx].fetch_sub(1, Ordering::AcqRel);
        if (prev >> GSP_SLOT_STATE_SHIFT) == GSP_SLOT_STOPPING_IRQ_CLOSED
            && (prev & GSP_SLOT_READER_MASK) == 1
        {
            core::sync::atomic::fence(Ordering::Acquire);
            unsafe { clear_gsp_slot_storage(idx) };
            GSP_EVENT_STATE[idx].store(GSP_SLOT_FREE << GSP_SLOT_STATE_SHIFT, Ordering::Release);
        }
        if p != 0 {
            post_now(gpu, p);
        }
    }
    for cell in GV100.0.iter() {
        let e = unsafe { &*cell.get() };
        if e.pci.load(Ordering::Acquire).is_null() {
            continue;
        }
        if let Some((gpu, p, gen0)) = crate::gp100_events::take_pending_generation_locked(
            &e.gpu,
            &e.on,
            &e.pending,
            &e.generation,
        ) {
            post_now(gpu, p);
            // Account the post only to the activation the word was taken from: a concurrent
            // `gv100_owner_closed` (or a slot rebind after it) bumps `generation`, resets the
            // counters and releases the slot, so the increment is serialized with it.
            let _lock = crate::gp100_events::EventsLock::acquire();
            if !e.pci.load(Ordering::Acquire).is_null()
                && e.generation.load(Ordering::Acquire) == gen0
                && e.on.load(Ordering::Acquire)
            {
                e.posts.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    crate::gp102_events::retry(&mut post_now);
    crate::gp100_events::retry(&mut post_now);
    modeset_n
}

const MAX_GSP_EVENT_SLOTS: usize = 8;

struct GspEventsTable([core::cell::UnsafeCell<Events>; MAX_GSP_EVENT_SLOTS]);
unsafe impl Sync for GspEventsTable {}

#[allow(clippy::declare_interior_mutable_const)]
const GSP_EVENT_EMPTY: core::cell::UnsafeCell<Events> = core::cell::UnsafeCell::new(Events {
    pci: core::ptr::null_mut(),
    irq: AtomicPtr::new(core::ptr::null_mut()),
    vec: [u32::MAX; SLOTS],
    leaf: [0; SLOTS],
    nleaf: 0,
    top: 0,
    leaf0: Leaf0Masks {
        nonstall_bits: 0,
        other_bits: 0,
    },
    msi_policy: GspSingleMsiPolicy::ZERO,
    gpu: AtomicU32::new(0),
    on: AtomicBool::new(false),
    armed: AtomicBool::new(false),
    pending: AtomicU32::new(0),
    vblank_pending: AtomicU32::new(0),
    vblank_pending_edges: [const { AtomicU64::new(0) }; MAX_DISP_HEADS as usize],
    awaken_win_pending: AtomicU32::new(0),
    awaken_core_pending: AtomicU32::new(0),
    win_sem_pending: AtomicU32::new(0),
    rg_sem_pending: [const { AtomicU32::new(0) }; 4],
    hotplug_plug_pending: AtomicU32::new(0),
    hotplug_unplug_pending: AtomicU32::new(0),
    kcb: KcbQueue::new(),
    irqs: AtomicU64::new(0),
    seen: [const { AtomicU64::new(0) }; SLOTS],
    posts: AtomicU64::new(0),
    busy: AtomicU64::new(0),
    unhandled_gsp: AtomicU32::new(0),
    unhandled_disp: AtomicU32::new(0),
    disp_masked: AtomicU32::new(0),
    disp_storm_masked: AtomicBool::new(false),
    disp_storm_rearm_used: AtomicBool::new(false),
    sleep_quiesced: AtomicBool::new(false),
});
const GSP_SLOT_FREE: u32 = 0;
const GSP_SLOT_INIT: u32 = 1;
const GSP_SLOT_ACTIVE: u32 = 2;
const GSP_SLOT_STOPPING: u32 = 3;
const GSP_SLOT_STOPPING_IRQ_CLOSED: u32 = 4;
const GSP_SLOT_STATE_SHIFT: u32 = 28;
const GSP_SLOT_READER_MASK: u32 = (1u32 << GSP_SLOT_STATE_SHIFT) - 1;

static GSP_EVENTS: GspEventsTable = GspEventsTable([GSP_EVENT_EMPTY; MAX_GSP_EVENT_SLOTS]);
/// Packed `(state << GSP_SLOT_STATE_SHIFT) | retry_reader_count` per GSP event slot.
static GSP_EVENT_STATE: [AtomicU32; MAX_GSP_EVENT_SLOTS] =
    [const { AtomicU32::new(GSP_SLOT_FREE << GSP_SLOT_STATE_SHIFT) }; MAX_GSP_EVENT_SLOTS];

/// Clears a closed, reader-free GSP event slot's fields before transitioning it back to
/// `GSP_SLOT_FREE`.
///
/// # Safety
/// Caller must hold exclusive ownership of `slot_idx`: its IRQ handler is closed, its
/// state prevents concurrent `retry()` / `setup_and_arm_gsp()` / `stop_gsp_slot()` access,
/// and all prior `retry()` readers have exited with Acquire visibility.
unsafe fn clear_gsp_slot_storage(slot_idx: usize) {
    let e = unsafe { &mut *GSP_EVENTS.0[slot_idx].get() };
    e.armed.store(false, Ordering::Release);
    e.sleep_quiesced.store(false, Ordering::Release);
    e.disp_storm_masked.store(false, Ordering::Release);
    e.disp_storm_rearm_used.store(false, Ordering::Release);
    e.msi_policy = GspSingleMsiPolicy::default();
    e.pci = core::ptr::null_mut();
}

/// Prepares and arms non-stall GR0/CE interrupt delivery for a live `gsp_bringup` session
/// using the `NV2080_CTRL_CMD_INTERNAL_INTR_GET_KERNEL_TABLE` (`0x2080_0a5c`) reply.
/// Returns the allocated static slot index on success.
#[allow(dead_code)]
#[inline(never)]
pub(crate) fn setup_and_arm_gsp(
    pci: *mut c_void,
    gpu_id: u32,
    table_bytes: &[u8],
) -> Result<usize, i32> {
    if !unsafe { nv_rs_ga10x_events_enabled() } || pci.is_null() {
        return Err(ENODEV);
    }
    let mut slot_idx = None;
    for (idx, state) in GSP_EVENT_STATE.iter().enumerate() {
        if state
            .compare_exchange(
                GSP_SLOT_FREE << GSP_SLOT_STATE_SHIFT,
                GSP_SLOT_INIT << GSP_SLOT_STATE_SHIFT,
                Ordering::AcqRel,
                Ordering::Relaxed,
            )
            .is_ok()
        {
            slot_idx = Some(idx);
            break;
        }
    }
    let Some(idx) = slot_idx else {
        return Err(EINVAL);
    };
    let ptr = GSP_EVENTS.0[idx].get();
    let boot_id = BootId::from_pmc_boot(rd(pci, 0), rd(pci, 0xa00));
    let msi_policy = GspSingleMsiPolicy::for_boot_id(&boot_id);
    let nleaf = {
        // Exclusive access while slot is in `GSP_SLOT_INIT` (`FREE` guarantees 0 readers,
        // `retry` and `stop_gsp_slot` ignore non-ACTIVE slots, and no IRQ handler exists yet).
        let e = unsafe { &mut *ptr };
        e.pci = pci;
        e.msi_policy = GspSingleMsiPolicy::default();
        e.on.store(false, Ordering::Release);
        e.armed.store(false, Ordering::Release);
        e.pending.store(0, Ordering::Release);
        e.irqs.store(0, Ordering::Relaxed);
        e.posts.store(0, Ordering::Relaxed);
        e.busy.store(0, Ordering::Relaxed);
        for s in e.seen.iter() {
            s.store(0, Ordering::Relaxed);
        }
        for v in e.vec.iter_mut() {
            *v = u32::MAX;
        }
        let n = fw::rd32(table_bytes, 0).unwrap_or(0).min(128) as usize;
        for i in 0..n {
            let r = 4 + 16 * i;
            if r + 16 > table_bytes.len() {
                break;
            }
            let idx_eng = fw::rd16(table_bytes, r).unwrap_or(0);
            let nonstall = fw::rd32(table_bytes, r + 12).unwrap_or(u32::MAX);
            let slot = match idx_eng {
                84 => 0,
                15..=24 => 1 + usize::from(idx_eng - 15),
                _ => continue,
            };
            if nonstall != u32::MAX && nonstall < 32 * 64 {
                e.vec[slot] = nonstall;
            }
        }
        e.nleaf = 0;
        for slot in 0..SLOTS {
            let v = e.vec[slot];
            if v == u32::MAX {
                continue;
            }
            if !e.leaf[..e.nleaf].contains(&(v / 32)) {
                e.leaf[e.nleaf] = v / 32;
                e.nleaf += 1;
            }
        }
        e.top = 0;
        for &leaf in e.leaf[..e.nleaf].iter() {
            e.top |= 1 << (leaf / 2);
        }
        ga10x_gsp::note(
            pci,
            b"events: GR0, CE2, CE3 non-stall vectors, leaf registers\0",
            u64::from(e.vec[0]),
            u64::from(e.vec[3]),
            u64::from(e.vec[4]),
            e.nleaf as u64,
        );
        if e.nleaf == 0 {
            e.pci = core::ptr::null_mut();
        }
        e.nleaf
    };
    if nleaf == 0 {
        GSP_EVENT_STATE[idx].store(GSP_SLOT_FREE << GSP_SLOT_STATE_SHIFT, Ordering::Release);
        return Err(ENODEV);
    }
    let mut irq = core::ptr::null_mut();
    let ctx = ptr.cast::<c_void>();
    let rc = unsafe { nv_rs_irq_prepare(pci, MSIX | MSI | INTX, 8, &GA10X_OPS, ctx, &mut irq) };
    if rc != 0 {
        unsafe { (*ptr).pci = core::ptr::null_mut() };
        GSP_EVENT_STATE[idx].store(GSP_SLOT_FREE << GSP_SLOT_STATE_SHIFT, Ordering::Release);
        return Err(rc);
    }
    {
        let e = unsafe { &mut *ptr };
        e.msi_policy = msi_policy.with_single_msi(unsafe { nv_rs_irq_mode(irq) } == MSI);
        e.irq.store(irq, Ordering::Release);
        e.gpu.store(gpu_id, Ordering::Release);
        e.on.store(true, Ordering::Release);
    }
    let arm_rc = unsafe { nv_rs_irq_arm(irq) };
    if arm_rc != 0 {
        let closed = {
            let e = unsafe { &*ptr };
            e.on.store(false, Ordering::Release);
            e.pending.store(0, Ordering::Release);
            let old = e.irq.swap(core::ptr::null_mut(), Ordering::AcqRel);
            if !old.is_null() && unsafe { nv_rs_irq_close(old) } != 0 {
                e.irq.store(old, Ordering::Release);
                false
            } else {
                true
            }
        };
        if closed {
            unsafe { clear_gsp_slot_storage(idx) };
            GSP_EVENT_STATE[idx].store(GSP_SLOT_FREE << GSP_SLOT_STATE_SHIFT, Ordering::Release);
        } else {
            GSP_EVENT_STATE[idx]
                .store(GSP_SLOT_STOPPING << GSP_SLOT_STATE_SHIFT, Ordering::Release);
        }
        return Err(arm_rc);
    }
    let e = unsafe { &*ptr };
    e.armed.store(true, Ordering::Release);
    GSP_EVENT_STATE[idx].store(GSP_SLOT_ACTIVE << GSP_SLOT_STATE_SHIFT, Ordering::Release);
    core::sync::atomic::fence(Ordering::SeqCst);
    if e.pending.load(Ordering::Relaxed) != 0 {
        unsafe { nv_rs_rmapi_engine_events_later() };
    }
    ga10x_gsp::note(
        pci,
        b"events: on (rc, GPU, TOP_EN)\0",
        arm_rc as u64,
        u64::from(gpu_id),
        u64::from(rd(pci, INTR + 0x1608)),
        0,
    );
    Ok(idx)
}

/// Stops and releases a `gsp_bringup` non-stall MSI slot during teardown.
#[allow(dead_code)]
#[inline(never)]
pub(crate) fn stop_gsp_slot(slot_idx: usize) {
    if slot_idx >= MAX_GSP_EVENT_SLOTS {
        return;
    }
    let mut cur = GSP_EVENT_STATE[slot_idx].load(Ordering::Acquire);
    loop {
        if (cur >> GSP_SLOT_STATE_SHIFT) != GSP_SLOT_ACTIVE {
            return;
        }
        let stopping = (GSP_SLOT_STOPPING << GSP_SLOT_STATE_SHIFT) | (cur & GSP_SLOT_READER_MASK);
        match GSP_EVENT_STATE[slot_idx].compare_exchange_weak(
            cur,
            stopping,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => break,
            Err(next) => cur = next,
        }
    }
    let ptr = GSP_EVENTS.0[slot_idx].get();
    let closed = {
        let e = unsafe { &*ptr };
        e.on.store(false, Ordering::Release);
        e.pending.store(0, Ordering::Release);
        let mut closed = true;
        let irq = e.irq.swap(core::ptr::null_mut(), Ordering::AcqRel);
        if !irq.is_null() {
            let close_rc = unsafe { nv_rs_irq_close(irq) };
            if close_rc != 0 {
                e.irq.store(irq, Ordering::Release);
                closed = false;
                if !e.pci.is_null() {
                    ga10x_gsp::note(
                        e.pci,
                        b"events: irq close failed (rc, GPU)\0",
                        close_rc as u64,
                        u64::from(e.gpu.load(Ordering::Relaxed)),
                        0,
                        0,
                    );
                }
            } else if !e.pci.is_null() {
                ga10x_gsp::note(
                    e.pci,
                    b"events: stopped (interrupts, GR0 seen, posts, busy retries)\0",
                    e.irqs.load(Ordering::Relaxed),
                    e.seen[0].load(Ordering::Relaxed),
                    e.posts.load(Ordering::Relaxed),
                    e.busy.load(Ordering::Relaxed),
                );
            }
        }
        closed
    };
    if !closed {
        // Keep the IRQ-active slot quarantined in `GSP_SLOT_STOPPING` (preserving any
        // reader bits) so neither `retry()` nor `setup_and_arm_gsp()` touches it.
        return;
    }
    let mut cur = GSP_EVENT_STATE[slot_idx].load(Ordering::Acquire);
    for _ in 0..1_000_000u32 {
        if (cur & GSP_SLOT_READER_MASK) == 0 {
            break;
        }
        core::hint::spin_loop();
        cur = GSP_EVENT_STATE[slot_idx].load(Ordering::Acquire);
    }
    loop {
        if (cur & GSP_SLOT_READER_MASK) == 0 {
            // IRQ handler is closed and all `retry()` readers have exited; exclusive access
            // is guaranteed.
            core::sync::atomic::fence(Ordering::Acquire);
            unsafe { clear_gsp_slot_storage(slot_idx) };
            GSP_EVENT_STATE[slot_idx]
                .store(GSP_SLOT_FREE << GSP_SLOT_STATE_SHIFT, Ordering::Release);
            return;
        }
        let handoff =
            (GSP_SLOT_STOPPING_IRQ_CLOSED << GSP_SLOT_STATE_SHIFT) | (cur & GSP_SLOT_READER_MASK);
        match GSP_EVENT_STATE[slot_idx].compare_exchange_weak(
            cur,
            handoff,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => {
                // Readers remain active past the drain budget; the last exiting `retry()`
                // reader will clear slot storage and transition the slot back to `GSP_SLOT_FREE`.
                return;
            }
            Err(next) => cur = next,
        }
    }
}

/// The non-stall notifier index of an event slot's engine (subdevice notifiers), or None.
/// Matches `eventGetEngineTypeFromSubNotifyIndex` (`0x329820`) in 580.196.07 `nv-kernel.o_binary`.
pub(crate) fn slot_of_notifier(index: u32) -> Option<u32> {
    match index {
        0x0c => Some(0),                                        // GR0
        0x17..=0x20 => Some(1 + index - 0x17),                  // CE0..9
        0x0e..=0x15 => Some(SLOT_NVDEC0 as u32 + index - 0x0e), // NVDEC0..7
        0x26..=0x28 => Some(SLOT_NVENC0 as u32 + index - 0x26), // NVENC0..2
        0xb7 => Some(SLOT_NVENC0 as u32 + 3),                   // NVENC3
        0x7e => Some(SLOT_NVJPG0 as u32),                       // NVJPG0
        0x99 => Some(SLOT_OFA0 as u32),                         // OFA0
        0x73 => Some(SLOT_SEC2 as u32),                         // SEC2
        _ => None,
    }
}

// ---- GV100 ----

const MAX_GV100: usize = 8;

/// Rejects PRI fault words on every register sample taken by `gp104_nonstall`.
struct P4IrqTopIo(*mut c_void);

impl nv_rs_core::gpu::registers::RegisterIo for P4IrqTopIo {
    fn read32(&mut self, offset: u32) -> Result<u32, nv_rs_abi::NvStatus> {
        let val = crate::rmapi_engine::IrqTopIo(self.0).read32(offset)?;
        if is_pri_fault_word(val) {
            return Err(nv_rs_core::rmapi::status::INVALID_STATE);
        }
        Ok(val)
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), nv_rs_abi::NvStatus> {
        crate::rmapi_engine::IrqTopIo(self.0).write32(offset, value)
    }
}

/// Maps `gp104_nonstall::dispatch` slots (`11..=15`) into the shared `ga10x_events` bitmap.
fn translate_p4_events(p4_events: u32) -> u32 {
    let mut out = p4_events & 0x1f; // GR (0) and CE0..3 (1..=4) already match.
    for (from, to) in [
        (11, SLOT_FIFO),
        (12, SLOT_NVENC0),
        (13, SLOT_NVENC0 + 1),
        (14, SLOT_SEC2),
        (15, SLOT_NVDEC0),
    ] {
        if p4_events & (1 << from) != 0 {
            out |= 1 << to;
        }
    }
    out
}

/// One V100's events. Valid all-zero.
struct Gv100 {
    p4: Option<gp104_nonstall::Sources>,
    p4_mask_attempted: AtomicBool,
    p4_mask_dirty: AtomicBool,
    pci: AtomicPtr<c_void>,
    owner: *mut c_void,
    /// nvdriver's own callbacks and their context (`live_pci_irq` on); `inner_ctx` null = ours alone.
    inner: Option<IrqCallbacks>,
    inner_ctx: *mut c_void,
    /// True when `inner` is `rmapi_engine::LIVE_IRQ_OPS`, so temporary rearm
    /// (`nv_rs_irq_arm_with` with `owner->top_lock` already held) dispatches
    /// directly to `live_irq_unmask_under_top_lock` without function-pointer
    /// address comparisons.
    inner_is_live_irq: bool,
    inner_woke: AtomicBool,
    gpu: AtomicU32,
    mask: AtomicU32,
    /// `0` = PTOP decoded, `1` = BAR0 fault, `2` = unfinished descriptor chain.
    routing_error: u32,
    gr_bit: u32,
    ce_bit: [u32; 9],
    pending: AtomicU32,
    on: AtomicBool,
    /// Incremented whenever the entry is (re)bound or its owner closed, so a deferred snapshot
    /// that swapped `pending` around the change drops the word instead of restoring it.
    generation: AtomicU32,
    stuck: AtomicU32,
    /// Interrupts that left PFIFO pending: start of the window (ns) and their number in it.
    fifo_left_start: AtomicU64,
    fifo_left: AtomicU32,
    irqs: AtomicU64,
    posts: AtomicU64,
    busy: AtomicU64,
}

struct Gv100Table([core::cell::UnsafeCell<Gv100>; MAX_GV100]);
unsafe impl Sync for Gv100Table {}

#[allow(clippy::declare_interior_mutable_const)]
const GV100_EMPTY: core::cell::UnsafeCell<Gv100> = core::cell::UnsafeCell::new(Gv100 {
    p4: None,
    p4_mask_attempted: AtomicBool::new(false),
    p4_mask_dirty: AtomicBool::new(false),
    pci: AtomicPtr::new(core::ptr::null_mut()),
    owner: core::ptr::null_mut(),
    inner: None,
    inner_ctx: core::ptr::null_mut(),
    inner_is_live_irq: false,
    inner_woke: AtomicBool::new(false),
    gpu: AtomicU32::new(0),
    mask: AtomicU32::new(0),
    routing_error: 0,
    gr_bit: u32::MAX,
    ce_bit: [u32::MAX; 9],
    pending: AtomicU32::new(0),
    on: AtomicBool::new(false),
    generation: AtomicU32::new(0),
    stuck: AtomicU32::new(0),
    fifo_left_start: AtomicU64::new(0),
    fifo_left: AtomicU32::new(0),
    irqs: AtomicU64::new(0),
    posts: AtomicU64::new(0),
    busy: AtomicU64::new(0),
});
static GV100: Gv100Table = Gv100Table([GV100_EMPTY; MAX_GV100]);

const ESTALE: i32 = -116;
const PMC_INTR_NONSTALL: u32 = 0x104;
const PMC_INTR_EN_NONSTALL: u32 = 0x144;
const PMC_INTR_EN_SET_NONSTALL: u32 = 0x164;
const PMC_INTR_EN_CLEAR_NONSTALL: u32 = 0x184;
/// More interrupts than this in a row, within a second, that leave PFIFO pending mask it until an owner reopen (stock
/// divergence SD-221).
const FIFO_LEFT_LIMIT: u32 = 10_000;

/// Masks all GP104 PF non-stall PMC sources and reads back `PMC_INTR_EN_NONSTALL`.
/// Returns `Ok(true)` when readback confirms `0`, `Ok(false)` when bits remain enabled,
/// or `Err(())` on a write/read/PRI fault.
fn mask_p4_checked(pci: *mut c_void) -> Result<bool, ()> {
    use nv_rs_core::gpu::registers::RegisterIo;
    let _guard = FifoIrqGuard::acquire(pci);
    let mut io = P4IrqTopIo(pci);
    nonstall::set_enabled(&mut io, true, false).map_err(|_| ())?;
    io.read32(PMC_INTR_EN_NONSTALL).map(|en| en == 0).map_err(|_| ())
}

impl Gv100 {
    /// The PMC non-stall bits: GR and the copy engines (LCE) from `NV_PTOP_DEVICE_INFO`, which does not list PFIFO.
    fn ptop(&mut self) {
        let pci = self.pci.load(Ordering::Relaxed);
        let (routing, error) = match Routing::from_ptop(
            |i| Some(rd(pci, 0x2_2700 + 4 * i)),
            u32::MAX,
        ) {
            Ok(routing) => (routing, 0),
            Err(nv_rs_core::gpu::intr_routing::PtopError::Bar0Failed) => (Routing::NONE, 1),
            Err(nv_rs_core::gpu::intr_routing::PtopError::IncompleteChain) => {
                (Routing::NONE, 2)
            }
        };
        self.routing_error = error;
        self.gr_bit = routing.gr_bit;
        self.ce_bit = routing.ce_bit;
        let mut m = if self.gr_bit < 32 {
            1 << self.gr_bit
        } else {
            0
        };
        for &b in self.ce_bit.iter() {
            if b < 32 {
                m |= 1 << b;
            }
        }
        if m != 0 {
            m |= PMC_BIT_PFIFO;
        }
        self.mask
            .store(m & !self.stuck.load(Ordering::Relaxed), Ordering::Release);
    }

    fn is_msi(&self) -> bool {
        // SAFETY: `self.owner` is set before `nv_rs_irq_bind` and stays live until close.
        unsafe { nv_rs_irq_mode(self.owner) == MSI }
    }

    fn rearm(&self) {
        if self.p4.is_none() || self.is_msi() {
            wr(self.pci.load(Ordering::Relaxed), MSI_REARM, 0);
        }
    }

    fn configure(&mut self, p4: Option<&gp104_nonstall::Sources>) {
        self.p4 = p4.copied();
        if p4.is_some() {
            self.mask.store(u32::MAX, Ordering::Release);
        } else {
            self.ptop();
        }
    }

    /// Hard IRQ: clears our sources, posts nothing; `got` slots into `pending`. A pending bit whose source we cannot
    /// find would send the MSI again at once: that engine's events stay off. Returns `(handled, rearm)`.
    fn top_outcome(&self) -> (bool, bool) {
        let pci = self.pci.load(Ordering::Relaxed);
        self.irqs.fetch_add(1, Ordering::Relaxed);
        if let Some(sources) = &self.p4 {
            let mut events = 0u32;
            let mut io = P4IrqTopIo(pci);
            match gp104_nonstall::pending(&mut io, sources) {
                Ok(true) => {}
                Ok(false) | Err(_) => return (false, false),
            }
            let status = gp104_nonstall::service(&mut io, sources, &mut events);
            let ok = matches!(status, Ok(nv_rs_abi::NvStatus::OK));
            let events = translate_p4_events(events);
            if events != 0 {
                let rem = fast_post_nonstall(self.gpu.load(Ordering::Acquire), events);
                if rem != events {
                    self.posts.fetch_add(1, Ordering::Relaxed);
                }
                if rem != 0 {
                    self.pending.fetch_or(rem, Ordering::AcqRel);
                }
                return (true, ok);
            }
            // A failed second PMC sample leaves the identified source pending for redelivery.
            return (ok, ok || status.is_err());
        }
        let raw = rd(pci, PMC_INTR_NONSTALL);
        let mask = self.mask.load(Ordering::Acquire);
        let p = raw & mask;
        if p == 0 || raw == u32::MAX {
            return (false, false);
        }
        let (mut got, mut stuck) = (0u32, 0u32);
        let mut fifo = (0, 0);
        if self.gr_bit < 32 && p & (1 << self.gr_bit) != 0 {
            let s = rd(pci, 0x40_0120);
            // Acknowledge every pending W1C bit in `NV_PGRAPH_INTR_NONSTALL` (`NOTIFY` bit 0,
            // `SEMAPHORE` bit 1, etc.) so a non-semaphore GR non-stall interrupt does not leave
            // a residual bit that permanently quarantines `gr_bit`.
            if s != 0 && s != u32::MAX {
                wr(pci, 0x40_0120, s);
                got |= 1;
            } else {
                stuck |= 1 << self.gr_bit;
            }
        }
        for (i, &b) in self.ce_bit.iter().enumerate() {
            if b >= 32 || p & (1 << b) == 0 {
                continue;
            }
            let r = 0x10_4410 + 0x80 * i as u32;
            let s = rd(pci, r);
            if s != u32::MAX && s & 2 != 0 {
                wr(pci, r, 2);
                got |= 1 << (1 + i);
            } else {
                stuck |= 1 << b;
            }
        }
        if p & PMC_BIT_PFIFO != 0 {
            // Acknowledged before the post, as stock does: a method that runs after this write sends a new interrupt.
            let shown = |s| !is_pri_fault_word(s) && s & PFIFO_INTR_0_CHANNEL_INTR != 0;
            let s = rd(pci, PFIFO_INTR_0);
            let mut after = s;
            if shown(s) {
                wr(pci, PFIFO_INTR_0, PFIFO_INTR_0_CHANNEL_INTR);
                got |= 1 << SLOT_FIFO;
                after = rd(pci, PFIFO_INTR_0);
            }
            if !shown(after) && !is_pri_fault_word(after) {
                // Bit 31 is clear, before or after the acknowledge: only interrupts in a row that leave it count.
                self.fifo_left.store(0, Ordering::Relaxed);
            } else if self.fifo_left_too_often() {
                stuck |= PMC_BIT_PFIFO;
                fifo = (s, after);
            }
        }
        // A write that fails masks nothing: the bits stay ours, and the next interrupt tries again.
        if stuck != 0 && wr_rc(pci, PMC_INTR_EN_CLEAR_NONSTALL, stuck) == 0 {
            self.mask.fetch_and(!stuck, Ordering::AcqRel);
            self.stuck.fetch_or(stuck, Ordering::AcqRel);
            if stuck & PMC_BIT_PFIFO != 0 {
                ga10x_gsp::error(
                    pci,
                    b"gv100 events: PFIFO non-stall interrupt stays pending, masked (GPU, 0x2100, after the acknowledge, limit)\0",
                    u64::from(self.gpu.load(Ordering::Relaxed)),
                    u64::from(fifo.0),
                    u64::from(fifo.1),
                    u64::from(FIFO_LEFT_LIMIT),
                );
            }
        }
        if got != 0 {
            let rem = fast_post_nonstall(self.gpu.load(Ordering::Acquire), got);
            if rem != got {
                self.posts.fetch_add(1, Ordering::Relaxed);
            }
            if rem != 0 {
                self.pending.fetch_or(rem, Ordering::AcqRel);
            }
        }
        (true, true)
    }

    /// Counts an interrupt that left PFIFO pending; true above [`FIFO_LEFT_LIMIT`] in a row, within a second.
    fn fifo_left_too_often(&self) -> bool {
        let (start, count, trip) = rate_tick(
            self.fifo_left_start.load(Ordering::Relaxed),
            self.fifo_left.load(Ordering::Relaxed),
            ga10x_gsp::now_ns(),
            1_000_000_000,
            FIFO_LEFT_LIMIT,
        );
        self.fifo_left_start.store(start, Ordering::Relaxed);
        self.fifo_left.store(count, Ordering::Relaxed);
        trip
    }

    fn mask_hw(&self) -> i32 {
        self.on.store(false, Ordering::Release);
        let pci = self.pci.load(Ordering::Relaxed);
        if self.p4.is_some() {
            self.p4_mask_attempted.store(true, Ordering::Release);
            self.p4_mask_dirty.store(true, Ordering::Release);
            return match mask_p4_checked(pci) {
                // ESTALE triggers fail-closed disarm in irq_quiesce so C never stays armed with on=false.
                Err(()) | Ok(false) => ESTALE,
                Ok(true) => {
                    self.p4_mask_dirty.store(false, Ordering::Release);
                    0
                }
            };
        }
        wr(
            pci,
            PMC_INTR_EN_CLEAR_NONSTALL,
            self.mask.load(Ordering::Relaxed) | self.stuck.load(Ordering::Relaxed),
        );
        0
    }

    fn unmask_hw(&self, owner_arm: bool) -> i32 {
        let pci = self.pci.load(Ordering::Relaxed);
        if self.p4.is_some() {
            let rc = {
                let _guard = FifoIrqGuard::acquire(pci);
                let mut io = P4IrqTopIo(pci);
                self.on.store(true, Ordering::Release);
                let mut rc = if self.is_msi() {
                    wr_rc(pci, MSI_REARM, 0)
                } else {
                    0
                };
                if rc == 0 && nonstall::set_enabled(&mut io, true, true).is_err() {
                    rc = ENODEV;
                }
                if rc != 0 {
                    self.on.store(false, Ordering::Release);
                }
                rc
            };
            core::sync::atomic::fence(Ordering::SeqCst);
            if rc == 0 && self.pending.load(Ordering::Relaxed) != 0 {
                // SAFETY: only schedules a work item.
                unsafe { nv_rs_rmapi_engine_events_later() };
            }
            return rc;
        }
        let retry = if owner_arm {
            self.stuck.fetch_and(!PMC_BIT_PFIFO, Ordering::AcqRel) & PMC_BIT_PFIFO
        } else {
            0
        };
        let m = self.mask.fetch_or(retry, Ordering::AcqRel) | retry;
        if owner_arm {
            self.fifo_left.store(0, Ordering::Relaxed);
        }
        if m == 0 && owner_arm {
            return ENODEV;
        }
        self.on.store(true, Ordering::Release);
        let mut rc = if m == 0 { 0 } else { wr_rc(pci, MSI_REARM, 0) };
        if rc == 0 && m != 0 {
            rc = wr_rc(pci, PMC_INTR_EN_SET_NONSTALL, m);
        }
        if rc != 0 {
            // Nothing was enabled: a masked PFIFO stays masked for the next arm.
            self.on.store(false, Ordering::Release);
            self.mask.fetch_and(!retry, Ordering::AcqRel);
            self.stuck.fetch_or(retry, Ordering::AcqRel);
        }
        core::sync::atomic::fence(Ordering::SeqCst); // `on` is visible before `pending` is read
        if rc == 0 && self.pending.load(Ordering::Relaxed) != 0 {
            // The interrupt thread gave up on this event because a recovery held the RM API lock and turned the interrupt
            // off. Its bit in the GPU is acknowledged, so it would wait for another interrupt or another run of the work.
            // SAFETY: only schedules a work item.
            unsafe { nv_rs_rmapi_engine_events_later() };
        }
        rc
    }

    /// Enabled stall interrupts still pending (`NV_PMC_INTR(0)` & `NV_PMC_INTR_EN(0)`); 0 if a read fails.
    fn stall_left(&self, status: Option<u32>) -> u32 {
        let pci = self.pci.load(Ordering::Relaxed);
        let raw = status.unwrap_or_else(|| rd(pci, 0x100));
        if raw == 0 || is_pri_fault_word(raw) {
            return 0;
        }
        let en = rd(pci, 0x140);
        if is_pri_fault_word(en) {
            0
        } else {
            raw & en
        }
    }
}

fn note_gv100_ptop_error(pci: *mut c_void, gpu: u32, error: u32) {
    if error != 0 {
        ga10x_gsp::note(
            pci,
            b"gv100 events: PTOP routing rejected (GPU, error)\0",
            u64::from(gpu),
            u64::from(error),
            0,
            0,
        );
    }
}

unsafe extern "C" fn gv100_top(ctx: *mut c_void, _vector: u32) -> u32 {
    // SAFETY: the adapter synchronizes the handlers before retiring the bound static slot.
    unsafe {
        let e = &*ctx.cast::<Gv100>();
        let (handled, rearm) = e.top_outcome();
        if rearm {
            e.rearm();
        }
        if !handled {
            return NONE;
        }
        if e.pending.load(Ordering::Acquire) != 0 {
            WAKE_THREAD
        } else {
            HANDLED
        }
    }
}

unsafe extern "C" fn gv100_thread(ctx: *mut c_void, _vector: u32) {
    unsafe {
        let e = &*ctx.cast::<Gv100>();
        if e.on.load(Ordering::Acquire) {
            post(
                e.gpu.load(Ordering::Acquire),
                &e.pending,
                &e.on,
                &e.posts,
                &e.busy,
            );
        }
    }
}

unsafe extern "C" fn gv100_mask(ctx: *mut c_void) -> i32 {
    // SAFETY: `ctx` is the static `Gv100` pointer registered with the C IRQ adapter.
    unsafe { (*ctx.cast::<Gv100>()).mask_hw() }
}

static GV100_OPS: IrqCallbacks = IrqCallbacks {
    mask: gv100_mask,
    unmask: gv100_unmask,
    top: gv100_top,
    thread: gv100_thread,
};

// nvdriver's callbacks and ours on the one MSI. nvdriver's top half goes first: it masks its pending stall bits
// before ours re-arms the MSI. The GPU sends no MSI until the last one is re-armed (0x88704 = 0), and an MSI for a
// stall interrupt nvdriver's top half leaves alone ended with no re-arm (every later RM event of the GPU then
// waited for libcuda's poll). So the MSI is re-armed after nvdriver's thread, and at the end of each top half that
// does not wake it; an enabled stall interrupt still pending there gets a second look from nvdriver's top half and
// is masked if nvdriver leaves it again (it would send the MSI again at once; nvdriver's storm breaker masks such
// bits too, and its next unmask enables them again). Only what was pending before and after that look is masked, any
// bit already clear after the mask is enabled again, and a last look finds one that came back.

unsafe extern "C" fn chain_mask(ctx: *mut c_void) -> i32 {
    // SAFETY: `ctx` is the `Gv100` pointer registered with the C IRQ adapter and
    // remains valid while the IRQ owner is live.
    unsafe {
        let e = &*ctx.cast::<Gv100>();
        let r = match e.inner {
            Some(inner) => (inner.mask)(e.inner_ctx),
            None => 0,
        };
        // Keep healthy GV100 non-stall completion events enabled when the inner
        // managed stall quiesce fails (the C adapter returns the first mask error
        // without rollback and callers return before rearm).
        if r == 0 {
            e.mask_hw();
        }
        r
    }
}

unsafe extern "C" fn gv100_unmask(ctx: *mut c_void) -> i32 {
    // SAFETY: both GV100 owners bind this callback with a live Gv100 context.
    unsafe { gv100_unmask_mode(ctx, true) }
}

#[cfg(not(nv_rs_edu_guest))]
unsafe extern "C" fn gv100_unmask_preserving_pfifo(ctx: *mut c_void) -> i32 {
    // SAFETY: the adapter verified the bound GV100 callback.
    unsafe { gv100_unmask_mode(ctx, false) }
}

/// # Safety
/// The caller must hold the live IRQ owner through this arm.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn rearm_preserving_gv100_nonstall(irq: *mut c_void) -> i32 {
    // SAFETY: the caller holds the owner and the adapter verifies its bound callback.
    unsafe { nv_rs_irq_arm_with(irq, gv100_unmask, gv100_unmask_preserving_pfifo) }
}

unsafe fn gv100_unmask_mode(ctx: *mut c_void, owner_arm: bool) -> i32 {
    // SAFETY: both GV100 owners bind a static Gv100. The chained stall context stays live for the binding.
    unsafe {
        let e = &*ctx.cast::<Gv100>();
        let mut rc = match e.inner {
            Some(_) if !owner_arm && e.inner_is_live_irq => {
                crate::rmapi_engine::live_irq_unmask_under_top_lock(e.inner_ctx)
            }
            Some(inner) => (inner.unmask)(e.inner_ctx),
            None => 0,
        };
        let retry_pfifo = owner_arm && e.stuck.load(Ordering::Acquire) & PMC_BIT_PFIFO != 0;
        if e.mask.load(Ordering::Acquire) != 0 || retry_pfifo
            || (owner_arm && e.inner.is_none()) || (!owner_arm && rc == 0)
        {
            // Arm healthy non-stall sources or publish delivery after a successful stall-only arm.
            rc = e.unmask_hw(owner_arm);
        }
        rc
    }
}

unsafe extern "C" fn chain_top(ctx: *mut c_void, vector: u32) -> u32 {
    // SAFETY: `gv100_chain` bound this callback with a static Gv100, whose stall context stays live for the binding.
    unsafe {
        let e = &*ctx.cast::<Gv100>();
        let Some(inner) = e.inner else {
            return gv100_top(ctx, vector);
        };
        let look = || {
            if e.inner_is_live_irq {
                crate::rmapi_engine::live_irq_top_status(e.inner_ctx)
            } else {
                ((inner.top)(e.inner_ctx, vector), None)
            }
        };
        let (mut a, mut status) = look();
        let (ours, _) = e.top_outcome();
        let pci = e.pci.load(Ordering::Relaxed);
        // Re-arm delivers an MSI for any stall arriving after this status sample.
        // A nonzero sample can include enabled stall sources outside the inner mask.
        let mut left = if a == WAKE_THREAD { 0 } else { e.stall_left(status) };
        if left != 0 {
            (a, status) = look();
            left = if a == WAKE_THREAD { 0 } else { left & e.stall_left(status) };
        }
        if left != 0 {
            wr(pci, 0x180, left);
            let raw = rd(pci, 0x100);
            let clear = if is_pri_fault_word(raw) { 0 } else { left & !raw };
            if clear != 0 {
                wr(pci, 0x160, clear);
            }
            a = look().0;
        }
        let pending = e.pending.load(Ordering::Acquire) != 0;
        if a == WAKE_THREAD {
            e.inner_woke.store(true, Ordering::Release);
            return WAKE_THREAD; // re-armed after the thread
        }
        wr(pci, MSI_REARM, 0);
        if pending {
            WAKE_THREAD
        } else if a == HANDLED || ours || left != 0 {
            HANDLED
        } else {
            NONE
        }
    }
}

unsafe extern "C" fn chain_thread(ctx: *mut c_void, vector: u32) {
    unsafe {
        let e = &*ctx.cast::<Gv100>();
        if e.inner_woke.swap(false, Ordering::AcqRel) {
            if let Some(inner) = e.inner {
                (inner.thread)(e.inner_ctx, vector);
            }
            wr(e.pci.load(Ordering::Relaxed), MSI_REARM, 0);
        }
        if e.on.load(Ordering::Acquire) {
            post(
                e.gpu.load(Ordering::Acquire),
                &e.pending,
                &e.on,
                &e.posts,
                &e.busy,
            );
        }
    }
}

static CHAIN_OPS: IrqCallbacks = IrqCallbacks {
    mask: chain_mask,
    unmask: gv100_unmask,
    top: chain_top,
    thread: chain_thread,
};

/// The V100 at `pci`'s entry (made when new), its non-stall bits read again. Caller holds
/// `EventsLock` (slot bind/reuse is serialized with the deferred consumption and restore).
#[inline(never)]
fn gv100_entry(
    pci: *mut c_void,
    gpu: u32,
    p4: Option<&gp104_nonstall::Sources>,
) -> Option<&'static mut Gv100> {
    for cell in GV100.0.iter() {
        let e = unsafe { &mut *cell.get() };
        if e.pci.load(Ordering::Acquire) == pci {
            // Neither a second P4 bind nor a non-P4 bind may overwrite a live P4 callback.
            if p4.is_some() || e.p4.is_some() {
                return None;
            }
            e.gpu.store(gpu, Ordering::Release);
            e.generation.fetch_add(1, Ordering::AcqRel);
            e.configure(None);
            return Some(e);
        }
    }
    for cell in GV100.0.iter() {
        let e = unsafe { &mut *cell.get() };
        if e.pci
            .compare_exchange(
                core::ptr::null_mut(),
                pci,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
        {
            e.gpu.store(gpu, Ordering::Release);
            e.generation.fetch_add(1, Ordering::AcqRel);
            e.configure(p4);
            return Some(e);
        }
    }
    None
}

/// The IRQ owner `owner` was closed: its handlers are freed, so nothing reaches the V100 entries bound to it any more,
/// and they are free again (a GPU removed and probed again gets a new owner and a new entry). Ordinary deactivation
/// only quiesces the owner and keeps the entry.
pub(crate) fn gv100_owner_closed(owner: *mut c_void) {
    if owner.is_null() {
        return;
    }
    // Serialized with the deferred retry's generation/`on` checks and paused-owner restore
    // (`take_pending_generation_locked`) and with slot binding (`gv100_entry`): a restore
    // that began before the close completes under `EventsLock` and the close then clears it,
    // so the freed slot never keeps an old activation's word for a later GPU bind.
    let mut notes = [(0u32, 0u64, 0u64, 0u64); MAX_GV100];
    let mut dirty_p4 = [core::ptr::null_mut::<c_void>(); MAX_GV100];
    let mut noted = 0usize;
    {
        let _lock = crate::gp100_events::EventsLock::acquire();
        for cell in GV100.0.iter() {
            let e = unsafe { &mut *cell.get() };
            let pci = e.pci.load(Ordering::Acquire);
            if e.owner != owner || pci.is_null() {
                continue;
            }
            if e.p4_mask_dirty.swap(false, Ordering::AcqRel) {
                dirty_p4[noted] = pci;
            }
            e.on.store(false, Ordering::Release);
            e.generation.fetch_add(1, Ordering::AcqRel);
            e.pending.store(0, Ordering::Release);
            notes[noted] = (
                e.gpu.load(Ordering::Relaxed),
                e.irqs.load(Ordering::Relaxed),
                e.posts.load(Ordering::Relaxed),
                e.busy.load(Ordering::Relaxed),
            );
            noted += 1;
            e.p4 = None;
            e.p4_mask_attempted.store(false, Ordering::Release);
            e.owner = core::ptr::null_mut();
            e.inner = None;
            e.inner_ctx = core::ptr::null_mut();
            e.inner_is_live_irq = false;
            e.inner_woke.store(false, Ordering::Relaxed);
            e.gpu.store(0, Ordering::Relaxed);
            e.mask.store(0, Ordering::Relaxed);
            e.routing_error = 0;
            e.stuck.store(0, Ordering::Relaxed);
            e.irqs.store(0, Ordering::Relaxed);
            e.posts.store(0, Ordering::Relaxed);
            e.busy.store(0, Ordering::Relaxed);
            e.gr_bit = u32::MAX;
            e.ce_bit = [u32::MAX; 9];
            e.pci.store(core::ptr::null_mut(), Ordering::Release);
        }
    }
    for (i, &(gpu, irqs, posts, busy)) in notes.iter().take(noted).enumerate() {
        // `retire` runs before the C adapter drops its `owner->pci` reference, so
        // `dirty_p4[i]` stays valid for `mask_p4_checked` here (still pass null to
        // `error`/`note` since the device name may no longer be registered).
        if !dirty_p4[i].is_null() && mask_p4_checked(dirty_p4[i]) != Ok(true) {
            ga10x_gsp::error(
                core::ptr::null_mut(),
                b"gv100 events: P4 non-stall mask unconfirmed at owner close (GPU, interrupts, posts, busy retries)\0",
                u64::from(gpu),
                irqs,
                posts,
                busy,
            );
        }
        // no device name: the PCI token may be gone with the owner's reference
        ga10x_gsp::note(
            core::ptr::null_mut(),
            b"gv100 events: entry freed, its IRQ owner closed (GPU, interrupts, posts, busy retries)\0",
            u64::from(gpu),
            irqs,
            posts,
            busy,
        );
    }
}

/// `LiveEngine::arm_pgraph_irq` with `live_pci_irq` on, in place of its `nv_rs_irq_bind(owner, inner, inner_ctx)`:
/// binds our callbacks around nvdriver's. Returns what `nv_rs_irq_bind` returns; the caller arms. Without events
/// nvdriver's callbacks are bound alone.
#[inline(never)]
pub(crate) unsafe fn gv100_chain(
    owner: *mut c_void,
    pci: *mut c_void,
    gpu: u32,
    inner: &'static IrqCallbacks,
    inner_ctx: *mut c_void,
    inner_is_live_irq: bool,
) -> i32 {
    // SAFETY: Caller holds RM API lock, `owner` and `pci` are live handles, and
    // `inner`/`inner_ctx` stay valid until `gv100_owner_closed` retires `owner`.
    unsafe {
        if !nv_rs_ga10x_events_enabled() || pci.is_null() || owner.is_null() {
            return nv_rs_irq_bind(owner, inner, inner_ctx);
        }
        let e = {
            let _lock = crate::gp100_events::EventsLock::acquire();
            gv100_entry(pci, gpu, None).map(|e| {
                e.owner = owner;
                e.inner = Some(*inner);
                e.inner_ctx = inner_ctx;
                e.inner_is_live_irq = inner_is_live_irq;
                let error = e.routing_error;
                (e, error)
            })
        };
        // The lock guard is released above: `nv_rs_irq_bind` takes the sleepable IRQ
        // transition mutex, which must not be entered with the leaf spinlock held.
        let Some((e, routing_error)) = e else {
            return nv_rs_irq_bind(owner, inner, inner_ctx);
        };
        note_gv100_ptop_error(pci, gpu, routing_error);
        let rc = nv_rs_irq_bind(owner, &CHAIN_OPS, (e as *mut Gv100).cast());
        ga10x_gsp::note(
            pci,
            b"gv100 events: with nvdriver's interrupt service (rc, GPU, non-stall mask)\0",
            rc as u64,
            u64::from(gpu),
            u64::from(e.mask.load(Ordering::Relaxed)),
            0,
        );
        rc
    }
}

/// `LiveEngine::arm_pgraph_irq` with `live_pci_irq` off: our callbacks alone on the GPU's cold IRQ owner, armed.
#[inline(never)]
pub(crate) unsafe fn gv100_alone(owner: *mut c_void, pci: *mut c_void, gpu: u32) -> i32 {
    // SAFETY: Caller holds RM API lock and `owner`/`pci` are live handles until close.
    unsafe { gv100_alone_with(owner, pci, gpu, None) }
}

/// Bind and arm the GP104 PF non-stall IRQ callbacks alone on the GPU's cold IRQ owner.
#[cfg_attr(not(test), allow(dead_code))]
#[inline(never)]
pub(crate) unsafe fn gv100_alone_p4(
    owner: *mut c_void,
    pci: *mut c_void,
    gpu: u32,
    sources: &gp104_nonstall::Sources,
) -> i32 {
    // SAFETY: Caller holds RM API lock and `owner`/`pci` are live handles until close.
    unsafe { gv100_alone_with(owner, pci, gpu, Some(sources)) }
}

unsafe fn gv100_alone_with(
    owner: *mut c_void,
    pci: *mut c_void,
    gpu: u32,
    p4: Option<&gp104_nonstall::Sources>,
) -> i32 {
    // SAFETY: Caller holds RM API lock and `owner`/`pci` are live handles until close.
    unsafe {
        if (p4.is_none() && !nv_rs_ga10x_events_enabled()) || pci.is_null() || owner.is_null() {
            return EINVAL;
        }
        let bound = {
            let _lock = crate::gp100_events::EventsLock::acquire();
            gv100_entry(pci, gpu, p4).map(|e| {
                e.p4_mask_attempted.store(false, Ordering::Release);
                e.p4_mask_dirty.store(false, Ordering::Release);
                e.owner = owner;
                e.inner = None;
                e.inner_ctx = core::ptr::null_mut();
                e.inner_is_live_irq = false;
                let error = e.routing_error;
                let g = e.generation.load(Ordering::Acquire);
                (e, g, error)
            })
        };
        let Some((e, bound_gen, routing_error)) = bound else {
            return EINVAL;
        };
        note_gv100_ptop_error(pci, gpu, routing_error);
        let mut rc = nv_rs_irq_bind(owner, &GV100_OPS, (e as *mut Gv100).cast());
        if p4.is_some() && rc != 0 {
            // The adapter retries ESTALE under its transition lock and keeps a dirty callback for close.
            if e.p4_mask_attempted.load(Ordering::Acquire) && e.p4_mask_dirty.load(Ordering::Acquire) {
                ga10x_gsp::error(
                    pci,
                    b"gv100 events: P4 bind mask failed after retry; retaining owner for close cleanup\0",
                    rc as u64,
                    u64::from(gpu),
                    0,
                    0,
                );
                return rc;
            }
            let _lock = crate::gp100_events::EventsLock::acquire();
            if e.owner == owner && e.generation.load(Ordering::Acquire) == bound_gen {
                e.on.store(false, Ordering::Release);
                e.p4_mask_attempted.store(false, Ordering::Release);
                e.p4_mask_dirty.store(false, Ordering::Release);
                e.generation.fetch_add(1, Ordering::AcqRel);
                e.p4 = None;
                e.owner = core::ptr::null_mut();
                e.mask.store(0, Ordering::Release);
                e.pci.store(core::ptr::null_mut(), Ordering::Release);
            }
            return rc;
        }
        if rc == 0 || (p4.is_none() && rc == -16) {
            rc = nv_rs_irq_arm(owner);
        }
        ga10x_gsp::note(
            pci,
            b"gv100 events: alone (rc, GPU, non-stall mask)\0",
            rc as u64,
            u64::from(gpu),
            u64::from(e.mask.load(Ordering::Relaxed)),
            0,
        );
        rc
    }
}

#[cfg(test)]
mod kcb_cancel_tests {
    use super::*;
    use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    struct SyncEvents(Events);
    // SAFETY: tests synchronize all shared `Events` accesses through atomic `KcbQueue` methods.
    unsafe impl Send for SyncEvents {}
    // SAFETY: tests synchronize all shared `Events` accesses through atomic `KcbQueue` methods.
    unsafe impl Sync for SyncEvents {}

    fn make_cb(client: u32, h_event: u32, callback_fn: extern "C" fn(*mut c_void), arg: usize) -> PendingKernelCb {
        PendingKernelCb {
            gpu: 0,
            client,
            h_event,
            class: nv_rs_core::rmapi::event::CLASS_KERNEL_CALLBACK,
            callback_fn: callback_fn as *const () as usize as u64,
            callback_arg: arg as u64,
            data: 0,
            status: 0,
            ev_data_words: 0,
            ev_data: [0; 2],
        }
    }

    #[test]
    fn cancel_queued_kernel_cb_serializes_completion_seq_with_active_state() {
        struct Handshake {
            entered: std::sync::mpsc::Sender<()>,
            release: std::sync::mpsc::Receiver<()>,
        }

        extern "C" fn synchronized_kcb(arg: *mut c_void) {
            // SAFETY: the dispatcher owns the handshake throughout synchronous dispatch.
            let ctx = unsafe { &*arg.cast::<Handshake>() };
            if ctx.entered.send(()).is_ok() {
                let _ = ctx.release.recv();
            }
        }

        let ev = std::sync::Arc::new(SyncEvents(GSP_EVENT_EMPTY.into_inner()));
        let client = 0xc1d0_0001u32;
        let h_event = 0xe000_0001u32;
        let (entered, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release) = std::sync::mpsc::channel();
        let (advance_tx, advance_rx) = std::sync::mpsc::channel();
        let ev_disp = std::sync::Arc::clone(&ev);
        let dispatcher = std::thread::spawn(move || {
            let ctx = Handshake { entered, release };
            let arg = &ctx as *const Handshake as usize;
            for _ in 0..2_000 {
                let cb = make_cb(client, h_event, synchronized_kcb, arg);
                assert!(ev_disp.0.queue_kernel_cb(cb));
                ev_disp.0.dispatch_kernel_cbs();
                advance_rx.recv().unwrap();
            }
        });

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let canceller = std::thread::spawn(move || {
            for seq in 0..2_000 {
                entered_rx.recv().unwrap();
                assert_eq!(ev.0.cancel_queued_kernel_cb(client, h_event), Some(seq));
                release_tx.send(()).unwrap();
                ev.0.wait_kernel_cb_exec(seq);
                assert_eq!(ev.0.cancel_queued_kernel_cb(client, h_event), None);
                advance_tx.send(()).unwrap();
                done_tx.send(()).unwrap();
            }
        });

        for _ in 0..2_000 {
            done_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("canceller did not join callback completion");
        }
        dispatcher.join().unwrap();
        canceller.join().unwrap();
    }

    #[test]
    fn cancel_queued_and_cancel_skip_self_join_on_executing_thread() {
        struct SelfCancelCtx {
            ev: *const Events,
            client: u32,
            h_event: u32,
            calls: AtomicU32,
            cancel_seq_was_none: AtomicBool,
        }

        extern "C" fn self_cancel_kcb(arg: *mut c_void) {
            // SAFETY: `arg` points to the stack-pinned `SelfCancelCtx` owned by this test
            // for the entire synchronous `dispatch_kernel_cbs` call.
            let ctx = unsafe { &*(arg.cast::<SelfCancelCtx>()) };
            ctx.calls.fetch_add(1, Ordering::AcqRel);
            // SAFETY: `ctx.ev` points to the test's `Events` which outlives `dispatch_kernel_cbs`.
            let ev = unsafe { &*ctx.ev };
            let seq = ev.cancel_queued_kernel_cb(ctx.client, ctx.h_event);
            ctx.cancel_seq_was_none.store(seq.is_none(), Ordering::Release);
            // Blocking `cancel_kernel_cb` from the executing thread must also skip self-join.
            ev.cancel_kernel_cb(ctx.client, ctx.h_event);
        }

        let ev = GSP_EVENT_EMPTY.into_inner();
        let client = 0xc1d0_0002u32;
        let h_event = 0xe000_0002u32;
        let ctx = SelfCancelCtx {
            ev: &ev as *const Events,
            client,
            h_event,
            calls: AtomicU32::new(0),
            cancel_seq_was_none: AtomicBool::new(false),
        };
        let arg = (&ctx as *const SelfCancelCtx) as usize;
        // Queue two identical callbacks; the first cancels the second without deadlocking.
        assert!(ev.queue_kernel_cb(make_cb(client, h_event, self_cancel_kcb, arg)));
        assert!(ev.queue_kernel_cb(make_cb(client, h_event, self_cancel_kcb, arg)));
        ev.dispatch_kernel_cbs();
        assert_eq!(ctx.calls.load(Ordering::Acquire), 1);
        assert!(ctx.cancel_seq_was_none.load(Ordering::Acquire));
    }

    #[test]
    fn cancel_queued_returns_seq_for_other_thread_and_wait_exec_joins() {
        struct BarrierCtx {
            entered_tx: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
            release_rx: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
            finished: AtomicBool,
        }

        extern "C" fn blocking_kcb(arg: *mut c_void) {
            // SAFETY: the dispatcher owns an Arc to this BarrierCtx throughout dispatch.
            let ctx = unsafe { &*(arg.cast::<BarrierCtx>()) };
            if let Some(tx) = ctx.entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = ctx.release_rx.lock().unwrap().take() {
                let _ = rx.recv();
            }
            ctx.finished.store(true, Ordering::Release);
        }

        let ev = std::sync::Arc::new(SyncEvents(GSP_EVENT_EMPTY.into_inner()));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let ctx = std::sync::Arc::new(BarrierCtx {
            entered_tx: std::sync::Mutex::new(Some(entered_tx)),
            release_rx: std::sync::Mutex::new(Some(release_rx)),
            finished: AtomicBool::new(false),
        });
        let client = 0xc1d0_0003u32;
        let h_event = 0xe000_0003u32;
        let arg = std::sync::Arc::as_ptr(&ctx) as usize;
        assert!(ev.0.queue_kernel_cb(make_cb(client, h_event, blocking_kcb, arg)));

        let ev_disp = std::sync::Arc::clone(&ev);
        let ctx_disp = std::sync::Arc::clone(&ctx);
        let dispatcher = std::thread::spawn(move || {
            ev_disp.0.dispatch_kernel_cbs();
            drop(ctx_disp);
        });
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("callback did not start");

        let seq = ev
            .0
            .cancel_queued_kernel_cb(client, h_event)
            .expect("cross-thread active callback must return a join sequence");

        let ev_wait = std::sync::Arc::clone(&ev);
        let (joined_tx, joined_rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            ev_wait.0.wait_kernel_cb_exec(seq);
            let _ = joined_tx.send(());
        });

        assert!(
            joined_rx
                .recv_timeout(std::time::Duration::from_millis(20))
                .is_err(),
            "wait_kernel_cb_exec returned before callback finished"
        );
        let _ = release_tx.send(());
        joined_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("wait_kernel_cb_exec did not observe callback completion");
        waiter.join().unwrap();
        dispatcher.join().unwrap();
        assert!(ctx.finished.load(Ordering::Acquire));
        assert_eq!(ev.0.cancel_queued_kernel_cb(client, h_event), None);
    }

    #[test]
    fn cancel_pending_stops_queue_and_discards_queued_callbacks() {
        extern "C" fn count_kcb(arg: *mut c_void) {
            // SAFETY: `arg` points to the test's `AtomicU32` counter.
            let counter = unsafe { &*(arg.cast::<AtomicU32>()) };
            counter.fetch_add(1, Ordering::AcqRel);
        }

        let ev = GSP_EVENT_EMPTY.into_inner();
        let calls = AtomicU32::new(0);
        let arg = (&calls as *const AtomicU32) as usize;
        assert!(ev.queue_kernel_cb(make_cb(0x10, 0x20, count_kcb, arg)));
        assert!(ev.has_pending_kcb());

        ev.cancel_pending_kcbs();
        assert!(ev.kcb_is_stopped());
        assert!(!ev.has_pending_kcb());
        assert!(!ev.queue_kernel_cb(make_cb(0x10, 0x20, count_kcb, arg)));
        ev.kcb.start();
        assert!(!ev.has_pending_kcb());
        ev.dispatch_kernel_cbs();
        assert_eq!(calls.load(Ordering::Acquire), 0);
    }

    #[test]
    fn kernel_cb_reservation_commit_and_drop_release() {
        extern "C" fn count_kcb(arg: *mut c_void) {
            // SAFETY: `arg` points to the stack-pinned `AtomicU32` owned by this test
            // for the entire synchronous `dispatch_kernel_cbs` call.
            let counter = unsafe { &*arg.cast::<AtomicU32>() };
            counter.fetch_add(1, Ordering::AcqRel);
        }

        let ev = std::sync::Arc::new(SyncEvents(GSP_EVENT_EMPTY.into_inner()));
        for _ in 0..KERNEL_CB_RING - 2 {
            assert!(ev.0.queue_kernel_cb(PendingKernelCb::default()));
        }
        assert_eq!(ev.0.kcb.free_slots(), 2);

        let reservation = ev
            .0
            .reserve_kernel_cb()
            .expect("reservation should succeed with 2 free slots");
        assert_eq!(ev.0.kcb.free_slots(), 1);

        // Concurrent producer can take the last unreserved slot, but cannot steal the reserved one.
        let ev_other = std::sync::Arc::clone(&ev);
        std::thread::spawn(move || {
            assert!(ev_other.0.queue_kernel_cb(PendingKernelCb::default()));
            assert!(!ev_other.0.queue_kernel_cb(PendingKernelCb::default()));
        })
        .join()
        .unwrap();
        assert_eq!(ev.0.kcb.free_slots(), 0);
        assert!(ev.0.reserve_kernel_cb().is_none());

        // Committing the reservation succeeds even when unreserved capacity is 0 and delivers once.
        let delivered = AtomicU32::new(0);
        let arg = (&raw const delivered) as usize;
        assert!(reservation.commit(make_cb(0x10, 0x20, count_kcb, arg)));
        assert!(!ev.0.queue_kernel_cb(PendingKernelCb::default()));
        ev.0.dispatch_kernel_cbs();
        ev.0.dispatch_kernel_cbs();
        assert_eq!(delivered.load(Ordering::Acquire), 1);
        assert_eq!(ev.0.kcb.free_slots(), KERNEL_CB_RING);

        // Dropping an uncommitted reservation releases its slot back to unreserved capacity.
        for _ in 0..KERNEL_CB_RING - 1 {
            assert!(ev.0.queue_kernel_cb(PendingKernelCb::default()));
        }
        let reservation = ev
            .0
            .reserve_kernel_cb()
            .expect("reservation should succeed for final slot");
        assert_eq!(ev.0.kcb.free_slots(), 0);
        assert!(!ev.0.queue_kernel_cb(PendingKernelCb::default()));
        drop(reservation);
        assert_eq!(ev.0.kcb.free_slots(), 1);
        assert!(ev.0.queue_kernel_cb(PendingKernelCb::default()));
        assert_eq!(ev.0.kcb.free_slots(), 0);
        ev.0.dispatch_kernel_cbs();
        assert_eq!(ev.0.kcb.free_slots(), KERNEL_CB_RING);
    }

    #[test]
    fn kernel_cb_reservation_rejects_stopped_queue_and_releases_on_stop() {
        let ev = Events::new_stopped_for_test();
        assert!(ev.reserve_kernel_cb().is_none());

        // Verify a failed reserve_slot on a full/stopped queue does not decrement another live reservation.
        let q: KcbQueue<2> = KcbQueue::new();
        let r1 = q.reserve_slot().expect("first reservation");
        let r2 = q.reserve_slot().expect("second reservation");
        assert_eq!(q.free_slots(), 0);
        assert!(q.reserve_slot().is_none());
        assert_eq!(q.free_slots(), 0);

        // Stopping the queue causes subsequent commit to return false and release its reservation.
        q.cancel_pending();
        assert!(q.reserve_slot().is_none());
        assert!(!r1.commit(PendingKernelCb::default()));
        drop(r2);
        q.start();
        assert_eq!(q.free_slots(), 2);
        assert!(!q.has_pending());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::RefCell;

    #[test]
    fn ga10x_thread_dispatches_modeset_before_on_retry_and_after_post() {
        let order: RefCell<std::vec::Vec<&'static str>> = RefCell::new(std::vec::Vec::new());
        run_ga10x_thread_dispatch(
            || order.borrow_mut().push("modeset"),
            |on_retry| {
                order.borrow_mut().push("post_try_ebusy");
                on_retry();
                order.borrow_mut().push("post_ok");
            },
        );
        assert_eq!(
            order.borrow().as_slice(),
            &["modeset", "post_try_ebusy", "modeset", "post_ok", "modeset"]
        );
    }

    /// Callers that hold no common lock still take one slot for one listener: in every round all
    /// of them succeed and the ring holds exactly one callback, the one they queued.
    #[test]
    fn queue_once_takes_one_slot_for_concurrent_callers() {
        static RING: KcbQueue<8> = KcbQueue::new();
        const CALLERS: u32 = 4;
        const ROUNDS: u32 = 5_000;
        let barrier = std::sync::Barrier::new(CALLERS as usize);
        // Asserted after the threads end: a panic between two barrier waits would block the rest.
        let accepted = AtomicU32::new(0);
        let exactly_one = AtomicU32::new(0);
        std::thread::scope(|scope| {
            for _ in 0..CALLERS {
                scope.spawn(|| {
                    for round in 0..ROUNDS {
                        // New data each round: a callback left from an earlier one cannot count.
                        let cb = PendingKernelCb {
                            gpu: 1,
                            client: 2,
                            class: 0x78,
                            h_event: 3,
                            data: round,
                            status: 0,
                            callback_fn: 4,
                            callback_arg: 5,
                            ev_data: [0; 2],
                            ev_data_words: 0,
                        };
                        barrier.wait();
                        accepted.fetch_add(RING.queue_once(cb).into(), Ordering::Relaxed);
                        if barrier.wait().is_leader() {
                            let head = RING.head.load(Ordering::Relaxed);
                            let tail = RING.tail.load(Ordering::Relaxed);
                            // SAFETY: the other callers wait at the next barrier, so no other
                            // thread accesses the ring.
                            let queued = unsafe { *RING.ring[head as usize % 8].get() };
                            let one = tail.wrapping_sub(head) == 1 && queued == cb;
                            exactly_one.fetch_add(one.into(), Ordering::Relaxed);
                            RING.head.store(tail, Ordering::Relaxed);
                        }
                    }
                });
            }
        });
        assert_eq!(accepted.into_inner(), CALLERS * ROUNDS);
        assert_eq!(exactly_one.into_inner(), ROUNDS);
    }

    #[test]
    fn rearm_vblank_intr_restores_enable_bit_and_unmasks_storm_masked_disp() {
        let cell = GSP_EVENT_EMPTY;
        // SAFETY: `cell` is a local test value with no concurrent accessors.
        let e = unsafe { &mut *cell.get() };
        e.vec[SLOT_DISP] = 35; // leaf 1 bit 3
        e.armed.store(true, Ordering::Release);
        e.disp_storm_masked.store(true, Ordering::Release);
        e.unhandled_disp.store(8, Ordering::Relaxed);
        e.msi_policy = GspSingleMsiPolicy {
            rearm_msi: true,
            gsp_retrigger: false,
            disp_retrigger: true,
            disp_vblank_en1: true,
        };

        let en_reg = e.msi_policy.vblank_intr_en_reg(1);
        let leaf_en_reg = INTR + 0x1200 + 4 * (35 / 32);
        let writes: RefCell<std::vec::Vec<(u32, u32)>> = RefCell::new(std::vec::Vec::new());

        let rc = rearm_vblank_intr_with(
            e,
            1,
            |off| {
                if off == en_reg {
                    0x0000_0000 // VBLANK_BIT cleared
                } else if off == leaf_en_reg {
                    0x0000_0000 // bit 3 masked
                } else {
                    u32::MAX
                }
            },
            |off, val| {
                writes.borrow_mut().push((off, val));
                0
            },
        );
        assert_eq!(rc, 0);
        assert_eq!(e.unhandled_disp.load(Ordering::Relaxed), 0);
        assert!(!e.disp_storm_masked.load(Ordering::Acquire));
        assert!(e.disp_storm_rearm_used.load(Ordering::Acquire));

        let w = writes.borrow();
        assert!(w.contains(&(en_reg, PDISP_HEAD_TIMING_VBLANK_BIT)));
        assert!(w.contains(&(INTR + 0x1000 + 4, 1 << 3)));
        assert!(w.contains(&(leaf_en_reg, 1 << 3)));
        assert!(w.contains(&(PDISP_FE_INTR_RETRIGGER_LOW, 1)));
        assert!(w.contains(&(MSI_REARM, 0)));

        // Already enabled + leaf unmasked + not storm-masked: no-op verification writes
        // nothing and preserves the shared display storm budget (`unhandled_disp`).
        let writes2: RefCell<std::vec::Vec<(u32, u32)>> = RefCell::new(std::vec::Vec::new());
        e.unhandled_disp.store(3, Ordering::Relaxed);
        let rc2 = rearm_vblank_intr_with(
            e,
            1,
            |off| {
                if off == en_reg {
                    PDISP_HEAD_TIMING_VBLANK_BIT
                } else if off == leaf_en_reg {
                    1 << 3
                } else {
                    u32::MAX
                }
            },
            |off, val| {
                writes2.borrow_mut().push((off, val));
                0
            },
        );
        assert_eq!(rc2, 0);
        assert_eq!(e.unhandled_disp.load(Ordering::Relaxed), 3);
        assert!(writes2.borrow().is_empty());

        // PCI read fault (-EIO = -5) and invalid head (EINVAL = -22) + null pci (ENODEV = -19).
        assert_eq!(
            rearm_vblank_intr_with(e, 1, |_| u32::MAX, |_, _| 0),
            -5
        );
        assert_eq!(
            rearm_vblank_intr_with(e, MAX_DISP_HEADS, |_| 0, |_, _| 0),
            -22
        );
        assert_eq!(rearm_vblank_intr_irqsafe(e, 1), -19);
        assert_eq!(rearm_vblank_intr_irqsafe(e, MAX_DISP_HEADS), -22);
    }

    #[test]
    fn rearm_vblank_intr_rejects_missing_disp_vector_without_mmio() {
        let cell = GSP_EVENT_EMPTY;
        // SAFETY: `cell` is a local test value with no concurrent accessors.
        let e = unsafe { &mut *cell.get() };
        e.vec[SLOT_DISP] = u32::MAX;
        e.unhandled_disp.store(5, Ordering::Relaxed);
        e.disp_storm_masked.store(true, Ordering::Release);

        let reads = AtomicU32::new(0);
        let writes: RefCell<std::vec::Vec<(u32, u32)>> = RefCell::new(std::vec::Vec::new());
        let rc = rearm_vblank_intr_with(
            e,
            0,
            |_| {
                reads.fetch_add(1, Ordering::Relaxed);
                0
            },
            |off, val| {
                writes.borrow_mut().push((off, val));
                0
            },
        );
        assert_eq!(rc, ENODEV);
        assert_eq!(reads.load(Ordering::Relaxed), 0);
        assert!(writes.borrow().is_empty());
        assert_eq!(e.unhandled_disp.load(Ordering::Relaxed), 5);
        assert!(e.disp_storm_masked.load(Ordering::Acquire));
    }

    #[test]
    fn rearm_vblank_intr_rejects_sleep_quiesced_without_mmio() {
        let cell = GSP_EVENT_EMPTY;
        // SAFETY: `cell` is a local test value with no concurrent accessors.
        let e = unsafe { &mut *cell.get() };
        e.vec[SLOT_DISP] = 35;
        e.armed.store(true, Ordering::Release);
        e.set_sleep_quiesced(true);

        let reads = AtomicU32::new(0);
        let writes: RefCell<std::vec::Vec<(u32, u32)>> = RefCell::new(std::vec::Vec::new());
        let rc = rearm_vblank_intr_with(
            e,
            0,
            |_| {
                reads.fetch_add(1, Ordering::Relaxed);
                0
            },
            |off, val| {
                writes.borrow_mut().push((off, val));
                0
            },
        );
        assert_eq!(rc, ENODEV);
        assert_eq!(reads.load(Ordering::Relaxed), 0);
        assert!(writes.borrow().is_empty());
    }

    #[test]
    fn rearm_vblank_intr_preserves_storm_state_while_unarmed_and_head_enabled() {
        let cell = GSP_EVENT_EMPTY;
        // SAFETY: `cell` is a local test value with no concurrent accessors.
        let e = unsafe { &mut *cell.get() };
        e.vec[SLOT_DISP] = 35;
        e.armed.store(false, Ordering::Release);
        e.disp_storm_masked.store(true, Ordering::Release);
        e.unhandled_disp.store(6, Ordering::Relaxed);
        e.msi_policy = GspSingleMsiPolicy {
            rearm_msi: true,
            gsp_retrigger: false,
            disp_retrigger: true,
            disp_vblank_en1: true,
        };
        let reads = AtomicU32::new(0);
        let writes: RefCell<std::vec::Vec<(u32, u32)>> = RefCell::new(std::vec::Vec::new());
        let rc = rearm_vblank_intr_with(
            e,
            0,
            |_| {
                reads.fetch_add(1, Ordering::Relaxed);
                0
            },
            |off, val| {
                writes.borrow_mut().push((off, val));
                0
            },
        );
        assert_eq!(rc, ENODEV);
        assert_eq!(reads.load(Ordering::Relaxed), 0);
        assert!(writes.borrow().is_empty());
        assert!(e.disp_storm_masked.load(Ordering::Acquire));
        assert_eq!(e.unhandled_disp.load(Ordering::Relaxed), 6);
    }

    #[test]
    fn rearm_vblank_intr_retriggers_disp_when_only_head_bit_was_disabled() {
        let cell = GSP_EVENT_EMPTY;
        // SAFETY: `cell` is a local test value with no concurrent accessors.
        let e = unsafe { &mut *cell.get() };
        e.vec[SLOT_DISP] = 35; // leaf 1 bit 3
        e.armed.store(true, Ordering::Release);
        e.unhandled_disp.store(4, Ordering::Relaxed);
        e.msi_policy = GspSingleMsiPolicy {
            rearm_msi: false,
            gsp_retrigger: false,
            disp_retrigger: true,
            disp_vblank_en1: false,
        };
        let en_reg = e.msi_policy.vblank_intr_en_reg(2);
        let leaf_en_reg = INTR + 0x1200 + 4 * (35 / 32);
        let writes: RefCell<std::vec::Vec<(u32, u32)>> = RefCell::new(std::vec::Vec::new());

        let rc = rearm_vblank_intr_with(
            e,
            2,
            |off| {
                if off == en_reg {
                    0x0000_0004 // VBLANK_BIT cleared, another bit preserved
                } else if off == leaf_en_reg {
                    1 << 3 // leaf already enabled
                } else {
                    u32::MAX
                }
            },
            |off, val| {
                writes.borrow_mut().push((off, val));
                0
            },
        );
        assert_eq!(rc, 0);
        assert_eq!(e.unhandled_disp.load(Ordering::Relaxed), 4);
        assert_eq!(
            writes.borrow().as_slice(),
            &[
                (en_reg, 0x0000_0004 | PDISP_HEAD_TIMING_VBLANK_BIT),
                (PDISP_FE_INTR_RETRIGGER_LOW, 1),
            ]
        );
    }

    #[test]
    fn rearm_vblank_intr_returns_eio_without_writes_when_leaf_enable_reads_all_ones() {
        let cell = GSP_EVENT_EMPTY;
        // SAFETY: `cell` is a local test value with no concurrent accessors.
        let e = unsafe { &mut *cell.get() };
        e.vec[SLOT_DISP] = 35; // leaf 1 bit 3
        e.armed.store(true, Ordering::Release);
        e.disp_storm_masked.store(true, Ordering::Release);
        e.unhandled_disp.store(6, Ordering::Relaxed);
        e.msi_policy = GspSingleMsiPolicy {
            rearm_msi: true,
            gsp_retrigger: false,
            disp_retrigger: true,
            disp_vblank_en1: false,
        };
        let en_reg = e.msi_policy.vblank_intr_en_reg(1);
        let leaf_en_reg = INTR + 0x1200 + 4 * (35 / 32);

        for cur_en in [0x0000_0000u32, PDISP_HEAD_TIMING_VBLANK_BIT] {
            let writes: RefCell<std::vec::Vec<(u32, u32)>> = RefCell::new(std::vec::Vec::new());
            let rc = rearm_vblank_intr_with(
                e,
                1,
                |off| {
                    if off == en_reg {
                        cur_en
                    } else if off == leaf_en_reg {
                        u32::MAX
                    } else {
                        0
                    }
                },
                |off, val| {
                    writes.borrow_mut().push((off, val));
                    0
                },
            );
            assert_eq!(rc, -5);
            assert!(writes.borrow().is_empty());
            assert!(e.disp_storm_masked.load(Ordering::Acquire));
            assert_eq!(e.unhandled_disp.load(Ordering::Relaxed), 6);
        }
    }

    #[test]
    fn set_vblank_intr_preserves_storm_budget_unless_unmasking_and_checks_leaf_fault() {
        let cell = GSP_EVENT_EMPTY;
        // SAFETY: `cell` is a local test value with no concurrent accessors.
        let e = unsafe { &mut *cell.get() };
        e.vec[SLOT_DISP] = 35; // leaf 1 bit 3
        e.msi_policy = GspSingleMsiPolicy {
            rearm_msi: true,
            gsp_retrigger: false,
            disp_retrigger: true,
            disp_vblank_en1: false,
        };
        let head = 2u32;
        let evt_stat_reg = PDISP_HEAD_TIMING_EVT_STAT_BASE + 4 * head;
        let en_reg = e.msi_policy.vblank_intr_en_reg(head);
        let leaf_clr_reg = INTR + 0x1000 + 4 * (35 / 32);
        let leaf_en_reg = INTR + 0x1200 + 4 * (35 / 32);

        // Unarmed: preserves unhandled_disp and disp_storm_masked, writes only EVT_STAT + en_reg.
        e.armed.store(false, Ordering::Release);
        e.disp_storm_masked.store(true, Ordering::Release);
        e.unhandled_disp.store(5, Ordering::Relaxed);
        let writes: RefCell<std::vec::Vec<(u32, u32)>> = RefCell::new(std::vec::Vec::new());
        let cur = set_vblank_intr_locked(
            e,
            head,
            true,
            |off| if off == en_reg { 0 } else { u32::MAX },
            |off, val| {
                writes.borrow_mut().push((off, val));
                0
            },
        );
        assert_eq!(cur, Some(0));
        assert!(e.disp_storm_masked.load(Ordering::Acquire));
        assert_eq!(e.unhandled_disp.load(Ordering::Relaxed), 5);
        assert_eq!(
            writes.borrow().as_slice(),
            &[
                (evt_stat_reg, PDISP_HEAD_TIMING_VBLANK_BIT),
                (en_reg, PDISP_HEAD_TIMING_VBLANK_BIT),
            ]
        );

        // Armed with leaf already enabled and not storm-masked:
        // head 0 -> 1 preserves unhandled_disp and pulses retrigger.
        e.armed.store(true, Ordering::Release);
        e.disp_storm_masked.store(false, Ordering::Release);
        e.unhandled_disp.store(4, Ordering::Relaxed);
        let writes2: RefCell<std::vec::Vec<(u32, u32)>> = RefCell::new(std::vec::Vec::new());
        let cur2 = set_vblank_intr_locked(
            e,
            head,
            true,
            |off| {
                if off == en_reg {
                    0x0000_0004
                } else if off == leaf_en_reg {
                    1 << 3
                } else {
                    u32::MAX
                }
            },
            |off, val| {
                writes2.borrow_mut().push((off, val));
                0
            },
        );
        assert_eq!(cur2, Some(0x0000_0004));
        assert_eq!(e.unhandled_disp.load(Ordering::Relaxed), 4);
        assert_eq!(
            writes2.borrow().as_slice(),
            &[
                (evt_stat_reg, PDISP_HEAD_TIMING_VBLANK_BIT),
                (en_reg, 0x0000_0004 | PDISP_HEAD_TIMING_VBLANK_BIT),
                (PDISP_FE_INTR_RETRIGGER_LOW, 1),
            ]
        );

        // Armed with leaf already enabled, not storm-masked, and head already enabled:
        // preserves unhandled_disp and does not retrigger.
        let writes3: RefCell<std::vec::Vec<(u32, u32)>> = RefCell::new(std::vec::Vec::new());
        let cur3 = set_vblank_intr_locked(
            e,
            head,
            true,
            |off| {
                if off == en_reg {
                    PDISP_HEAD_TIMING_VBLANK_BIT
                } else if off == leaf_en_reg {
                    1 << 3
                } else {
                    u32::MAX
                }
            },
            |off, val| {
                writes3.borrow_mut().push((off, val));
                0
            },
        );
        assert_eq!(cur3, Some(PDISP_HEAD_TIMING_VBLANK_BIT));
        assert_eq!(e.unhandled_disp.load(Ordering::Relaxed), 4);
        assert_eq!(
            writes3.borrow().as_slice(),
            &[
                (evt_stat_reg, PDISP_HEAD_TIMING_VBLANK_BIT),
                (en_reg, PDISP_HEAD_TIMING_VBLANK_BIT),
            ]
        );

        // Armed with leaf_en == u32::MAX: read fault returns None with zero writes.
        e.disp_storm_masked.store(true, Ordering::Release);
        e.unhandled_disp.store(7, Ordering::Relaxed);
        let writes4: RefCell<std::vec::Vec<(u32, u32)>> = RefCell::new(std::vec::Vec::new());
        let cur4 = set_vblank_intr_locked(
            e,
            head,
            true,
            |off| if off == en_reg { 0 } else { u32::MAX },
            |off, val| {
                writes4.borrow_mut().push((off, val));
                0
            },
        );
        assert_eq!(cur4, None);
        assert!(writes4.borrow().is_empty());
        assert!(e.disp_storm_masked.load(Ordering::Acquire));
        assert_eq!(e.unhandled_disp.load(Ordering::Relaxed), 7);

        // Armed and storm-masked: unmasks leaf, clears storm state, retriggers, and rearms MSI.
        let writes5: RefCell<std::vec::Vec<(u32, u32)>> = RefCell::new(std::vec::Vec::new());
        let cur5 = set_vblank_intr_locked(
            e,
            head,
            true,
            |off| {
                if off == en_reg {
                    PDISP_HEAD_TIMING_VBLANK_BIT
                } else if off == leaf_en_reg {
                    0
                } else {
                    u32::MAX
                }
            },
            |off, val| {
                writes5.borrow_mut().push((off, val));
                0
            },
        );
        assert_eq!(cur5, Some(PDISP_HEAD_TIMING_VBLANK_BIT));
        assert!(!e.disp_storm_masked.load(Ordering::Acquire));
        assert_eq!(e.unhandled_disp.load(Ordering::Relaxed), 0);
        assert_eq!(
            writes5.borrow().as_slice(),
            &[
                (evt_stat_reg, PDISP_HEAD_TIMING_VBLANK_BIT),
                (en_reg, PDISP_HEAD_TIMING_VBLANK_BIT),
                (leaf_clr_reg, 1 << 3),
                (leaf_en_reg, 1 << 3),
                (PDISP_FE_INTR_RETRIGGER_LOW, 1),
                (MSI_REARM, 0),
            ]
        );
    }

    #[test]
    fn vblank_rearm_and_enable_propagate_rejected_mmio_write_errors() {
        let cell = GSP_EVENT_EMPTY;
        // SAFETY: `cell` is a local test value with no concurrent accessors.
        let e = unsafe { &mut *cell.get() };
        e.vec[SLOT_DISP] = 35; // leaf 1 bit 3
        e.armed.store(true, Ordering::Release);
        e.msi_policy = GspSingleMsiPolicy {
            rearm_msi: true,
            gsp_retrigger: false,
            disp_retrigger: true,
            disp_vblank_en1: false,
        };
        let head = 1u32;
        let evt_stat_reg = PDISP_HEAD_TIMING_EVT_STAT_BASE + 4 * head;
        let en_reg = e.msi_policy.vblank_intr_en_reg(head);
        let leaf_clr_reg = INTR + 0x1000 + 4 * (35 / 32);
        let leaf_en_reg = INTR + 0x1200 + 4 * (35 / 32);

        // 1. Rejected `en_reg` write during `rearm_vblank_intr_with` aborts before leaf unmasking.
        e.disp_storm_masked.store(true, Ordering::Release);
        e.unhandled_disp.store(8, Ordering::Relaxed);
        e.disp_storm_rearm_used.store(false, Ordering::Release);
        let writes: RefCell<std::vec::Vec<(u32, u32)>> = RefCell::new(std::vec::Vec::new());
        let rc = rearm_vblank_intr_with(
            e,
            head,
            |off| if off == en_reg || off == leaf_en_reg { 0 } else { u32::MAX },
            |off, val| {
                writes.borrow_mut().push((off, val));
                if off == en_reg { ENODEV } else { 0 }
            },
        );
        assert_eq!(rc, ENODEV);
        assert_eq!(writes.borrow().as_slice(), &[(en_reg, PDISP_HEAD_TIMING_VBLANK_BIT)]);
        assert!(e.disp_storm_masked.load(Ordering::Acquire));
        assert_eq!(e.unhandled_disp.load(Ordering::Relaxed), 8);
        assert!(!e.disp_storm_rearm_used.load(Ordering::Acquire));

        // 2. Rejected `clear_off` or `en_off` write preserves `disp_storm_masked`, `unhandled_disp`,
        //    and `disp_storm_rearm_used`, and emits no retrigger/MSI_REARM writes.
        for fail_off in [leaf_clr_reg, leaf_en_reg] {
            e.disp_storm_masked.store(true, Ordering::Release);
            e.unhandled_disp.store(7, Ordering::Relaxed);
            e.disp_storm_rearm_used.store(false, Ordering::Release);
            let w: RefCell<std::vec::Vec<(u32, u32)>> = RefCell::new(std::vec::Vec::new());
            let rc = rearm_vblank_intr_with(
                e,
                head,
                |off| if off == en_reg { PDISP_HEAD_TIMING_VBLANK_BIT } else if off == leaf_en_reg { 0 } else { u32::MAX },
                |off, val| {
                    w.borrow_mut().push((off, val));
                    if off == fail_off { ENODEV } else { 0 }
                },
            );
            assert_eq!(rc, ENODEV);
            assert!(e.disp_storm_masked.load(Ordering::Acquire));
            assert_eq!(e.unhandled_disp.load(Ordering::Relaxed), 7);
            assert!(!e.disp_storm_rearm_used.load(Ordering::Acquire));
            assert!(!w.borrow().iter().any(|&(o, _)| o == PDISP_FE_INTR_RETRIGGER_LOW || o == MSI_REARM));
        }

        // 3. Rejected `PDISP_FE_INTR_RETRIGGER_LOW` or `MSI_REARM` write propagates `-ENODEV`
        //    and preserves `disp_storm_masked`, `unhandled_disp`, and `disp_storm_rearm_used`.
        for fail_off in [PDISP_FE_INTR_RETRIGGER_LOW, MSI_REARM] {
            e.disp_storm_masked.store(true, Ordering::Release);
            e.unhandled_disp.store(8, Ordering::Relaxed);
            e.disp_storm_rearm_used.store(false, Ordering::Release);
            let rc = rearm_vblank_intr_with(
                e,
                head,
                |off| if off == en_reg { PDISP_HEAD_TIMING_VBLANK_BIT } else if off == leaf_en_reg { 0 } else { u32::MAX },
                |off, _| if off == fail_off { ENODEV } else { 0 },
            );
            assert_eq!(rc, ENODEV);
            assert!(e.disp_storm_masked.load(Ordering::Acquire));
            assert_eq!(e.unhandled_disp.load(Ordering::Relaxed), 8);
            assert!(!e.disp_storm_rearm_used.load(Ordering::Acquire));
        }

        // 4. `set_vblank_intr_locked` returns `None` if any write (`EVT_STAT`, `en_reg`, leaf unmask,
        //    retrigger, MSI_REARM, or disable `en_reg`) fails, preserving storm state across all 6.
        for fail_off in [evt_stat_reg, en_reg, leaf_clr_reg, leaf_en_reg, PDISP_FE_INTR_RETRIGGER_LOW, MSI_REARM] {
            e.disp_storm_masked.store(true, Ordering::Release);
            e.unhandled_disp.store(6, Ordering::Relaxed);
            e.disp_storm_rearm_used.store(true, Ordering::Release);
            let cur = set_vblank_intr_locked(
                e,
                head,
                true,
                |off| if off == en_reg || off == leaf_en_reg { 0 } else { u32::MAX },
                |off, _| if off == fail_off { ENODEV } else { 0 },
            );
            assert_eq!(cur, None);
            assert!(e.disp_storm_masked.load(Ordering::Acquire));
            assert_eq!(e.unhandled_disp.load(Ordering::Relaxed), 6);
            assert!(e.disp_storm_rearm_used.load(Ordering::Acquire));
        }
        assert_eq!(
            set_vblank_intr_locked(
                e,
                head,
                false,
                |off| if off == en_reg { PDISP_HEAD_TIMING_VBLANK_BIT } else { u32::MAX },
                |_, _| ENODEV,
            ),
            None
        );
    }

    #[test]
    fn disp_storm_rearm_budget_bounds_kms_recovery_until_handled_irq_or_rm_enable() {
        unsafe extern "C" {
            fn fixture_gsp_regs(on: bool);
        }
        struct RegsOff;
        impl Drop for RegsOff {
            fn drop(&mut self) {
                // SAFETY: `fixture_gsp_regs` toggles single-threaded test register fixture state.
                unsafe { fixture_gsp_regs(false) };
            }
        }
        // SAFETY: `fixture_gsp_regs` enables the host-unit fake MMIO register table for this test.
        unsafe { fixture_gsp_regs(true) };
        let _regs_off = RegsOff;

        let cell = GSP_EVENT_EMPTY;
        // SAFETY: `cell` is a local test value with no concurrent accessors.
        let e = unsafe { &mut *cell.get() };
        e.vec[SLOT_DISP] = 35; // leaf 1 bit 3
        e.leaf[0] = 1;
        e.nleaf = 1;
        e.top = 1 << (1 / 2);
        e.armed.store(true, Ordering::Release);
        e.disp_storm_masked.store(true, Ordering::Release);
        e.unhandled_disp.store(8, Ordering::Relaxed);
        e.msi_policy = GspSingleMsiPolicy {
            rearm_msi: false,
            gsp_retrigger: false,
            disp_retrigger: false,
            disp_vblank_en1: false,
        };
        let head = 0u32;
        let en_reg = e.msi_policy.vblank_intr_en_reg(head);
        let leaf_en_reg = INTR + 0x1200 + 4 * (35 / 32);

        // 1. First KMS re-arm recovers a storm-masked display vector once and sets `disp_storm_rearm_used`.
        assert_eq!(
            rearm_vblank_intr_with(
                e,
                head,
                |off| if off == en_reg { PDISP_HEAD_TIMING_VBLANK_BIT } else if off == leaf_en_reg { 0 } else { u32::MAX },
                |_, _| 0,
            ),
            0
        );
        assert!(!e.disp_storm_masked.load(Ordering::Acquire));
        assert!(e.disp_storm_rearm_used.load(Ordering::Acquire));

        // 2. If `ack_disp` storm-masks `SLOT_DISP` again with no handled display IRQ, KMS re-arm
        //    returns -EBUSY (-16) with zero MMIO writes and preserves `disp_storm_masked`.
        wr(core::ptr::null_mut(), PDISP_EVT_DISPATCH, 0);
        for h in 0..MAX_DISP_HEADS {
            wr(core::ptr::null_mut(), PDISP_HEAD_TIMING_STAT_BASE + 4 * h, 0);
        }
        e.unhandled_disp.store(7, Ordering::Relaxed);
        let _ = EventsTopBus { e }.ack_disp();
        assert!(e.disp_storm_masked.load(Ordering::Acquire));
        assert!(e.disp_storm_rearm_used.load(Ordering::Acquire));

        let reads = AtomicU32::new(0);
        let writes: RefCell<std::vec::Vec<(u32, u32)>> = RefCell::new(std::vec::Vec::new());
        let rc_busy = rearm_vblank_intr_with(
            e,
            head,
            |off| {
                reads.fetch_add(1, Ordering::Relaxed);
                if off == en_reg { PDISP_HEAD_TIMING_VBLANK_BIT } else if off == leaf_en_reg { 0 } else { u32::MAX }
            },
            |off, val| {
                writes.borrow_mut().push((off, val));
                0
            },
        );
        assert_eq!(rc_busy, -16);
        assert!(reads.load(Ordering::Relaxed) >= 2);
        assert!(writes.borrow().is_empty());
        assert!(e.disp_storm_masked.load(Ordering::Acquire));

        // 3. A handled display IRQ in `ack_disp` clears both `disp_storm_masked` and
        //    `disp_storm_rearm_used`, so a subsequent healthy KMS re-arm does not burn
        //    `disp_storm_rearm_used`.
        wr(core::ptr::null_mut(), PDISP_HEAD_TIMING_STAT_BASE, PDISP_HEAD_TIMING_VBLANK_BIT);
        let (vb, _) = EventsTopBus { e }.ack_disp();
        assert!(vb);
        assert!(!e.disp_storm_masked.load(Ordering::Acquire));
        assert!(!e.disp_storm_rearm_used.load(Ordering::Acquire));
        assert_eq!(
            rearm_vblank_intr_with(
                e,
                head,
                |off| if off == en_reg { PDISP_HEAD_TIMING_VBLANK_BIT } else if off == leaf_en_reg { 1 << 3 } else { u32::MAX },
                |_, _| 0,
            ),
            0
        );
        assert!(!e.disp_storm_rearm_used.load(Ordering::Acquire));
        // When the leaf is genuinely still masked, KMS recovery succeeds once and sets the budget flag.
        assert_eq!(
            rearm_vblank_intr_with(
                e,
                head,
                |off| if off == en_reg { PDISP_HEAD_TIMING_VBLANK_BIT } else if off == leaf_en_reg { 0 } else { u32::MAX },
                |_, _| 0,
            ),
            0
        );
        assert!(e.disp_storm_rearm_used.load(Ordering::Acquire));

        // 4. Fresh RM `set_vblank_intr_locked(..., true, ...)` clears `disp_storm_rearm_used` even when
        //    the shared leaf is already unmasked (`leaf_masked == false && !was_storm_masked`).
        assert_eq!(
            set_vblank_intr_locked(
                e,
                head,
                true,
                |off| if off == en_reg { PDISP_HEAD_TIMING_VBLANK_BIT } else if off == leaf_en_reg { 1 << 3 } else { u32::MAX },
                |_, _| 0,
            ),
            Some(PDISP_HEAD_TIMING_VBLANK_BIT)
        );
        assert!(!e.disp_storm_rearm_used.load(Ordering::Acquire));

        // 5. `ga10x_unmask` also clears `disp_storm_rearm_used` when `vec[SLOT_DISP] != u32::MAX`.
        e.disp_storm_rearm_used.store(true, Ordering::Release);
        e.disp_storm_masked.store(true, Ordering::Release);
        // SAFETY: `e` is a valid `&mut Events` with null `pci` routed to the active test register fixture.
        assert_eq!(unsafe { ga10x_unmask((e as *mut Events).cast()) }, 0);
        assert!(!e.disp_storm_rearm_used.load(Ordering::Acquire));
        assert!(!e.disp_storm_masked.load(Ordering::Acquire));
    }
}

#[cfg(test)]
mod retry_race_tests {
    use super::*;

    /// A paused-owner restore and an owner close are serialized by `EventsLock`: the close
    /// waits for the restore window to end, then clears the slot, so the restored word can
    /// never land after the close and survive into a later bind of the same slot.
    ///
    /// Contention is confirmed on the closer's actual acquisition path: the host fixture
    /// records a failed `trylock` of `EventsLock` before blocking, and the test waits for that
    /// count to rise before checking that close has not completed. The closer cannot be
    /// descheduled after "starting" and pass the test without reaching the lock.
    #[test]
    fn gv100_restore_is_serialized_with_owner_close() {
        unsafe extern "C" {
            fn fixture_gp100_events_lock_waits() -> usize;
        }
        // SAFETY: host kernel-unit fixture counter, read-only and serialized per test process.
        let waits_base = unsafe { fixture_gp100_events_lock_waits() };
        let owner = 0x3000usize as *mut c_void;
        let pci = 0x2000usize as *mut c_void;
        let idx = GV100
            .0
            .iter()
            .position(|c| {
                // SAFETY: test-only single-threaded fixture setup; no IRQ is bound to a free slot.
                unsafe { (*c.get()).pci.load(Ordering::Acquire).is_null() }
            })
            .expect("free GV100 slot");
        // SAFETY: the slot is free and the test owns it until the assertions below.
        let e = unsafe { &*GV100.0[idx].get() };
        {
            let _lock = crate::gp100_events::EventsLock::acquire();
            // SAFETY: test owns the free slot under `EventsLock`; no IRQ callbacks are bound.
            let m = unsafe { &mut *GV100.0[idx].get() };
            m.pci.store(pci, Ordering::Release);
            m.owner = owner;
            m.gpu.store(7, Ordering::Release);
            m.on.store(true, Ordering::Release);
            m.pending.store(0x5, Ordering::Release);
            m.generation.store(1, Ordering::Release);
        }
        let paused = AtomicBool::new(false);
        let proceed = AtomicBool::new(false);
        let close_done = AtomicBool::new(false);
        let owner_addr = owner as usize;
        let got = std::thread::scope(|scope| {
            let consumer = scope.spawn(|| {
                // SAFETY: the slot stays owned by the test until both threads join.
                let e = unsafe { &*GV100.0[idx].get() };
                crate::gp100_events::take_pending_generation_locked_with_hooks(
                    &e.gpu,
                    &e.on,
                    &e.pending,
                    &e.generation,
                    || {
                        // Owner masks between the generation check and the `on` check.
                        e.on.store(false, Ordering::Release);
                    },
                    || {
                        // Pause between the `on` check and the paused-owner restore.
                        paused.store(true, Ordering::Release);
                        while !proceed.load(Ordering::Acquire) {
                            core::hint::spin_loop();
                        }
                    },
                )
            });
            while !paused.load(Ordering::Acquire) {
                core::hint::spin_loop();
            }
            let close_done = &close_done;
            let closer = scope.spawn(move || {
                gv100_owner_closed(owner_addr as *mut c_void);
                close_done.store(true, Ordering::Release);
            });
            // Wait until the closer's own acquisition path reports contention (its `trylock`
            // failed because the consumer holds `EventsLock`), or it finished without ever
            // contending (a regression: no wait recorded).
            let mut saw_wait = false;
            while !saw_wait && !close_done.load(Ordering::Acquire) {
                // SAFETY: read-only host fixture counter.
                saw_wait = unsafe { fixture_gp100_events_lock_waits() } > waits_base;
                if !saw_wait {
                    core::hint::spin_loop();
                }
            }
            let closed_early = close_done.load(Ordering::Acquire);
            proceed.store(true, Ordering::Release);
            let got = consumer.join().unwrap();
            closer.join().unwrap();
            (saw_wait, closed_early, got)
        });
        let (saw_wait, closed_early, got) = got;
        assert!(
            saw_wait,
            "the closer must reach EventsLock and wait on it before the restore window ends"
        );
        assert!(
            !closed_early,
            "owner close must wait for the paused restore window"
        );
        assert_eq!(got, None);
        assert!(close_done.load(Ordering::Acquire));
        assert!(e.pci.load(Ordering::Acquire).is_null());
        assert_eq!(e.owner, core::ptr::null_mut());
        assert_eq!(
            e.pending.load(Ordering::Acquire),
            0,
            "a restore that began before owner close is cleared by it; no stale word survives for slot reuse"
        );
    }

    /// The deferred retry accounts a GV100 post only to the activation the pending word was
    /// taken from: an owner close or a slot rebind during `post_now` resets `posts` and releases
    /// the slot, and the post made for the old activation must not land on the freed or
    /// rebound entry.
    #[test]
    fn gv100_retry_post_counter_is_attributed_to_captured_activation() {
        let owner = 0x3100usize as *mut c_void;
        let pci = 0x2100usize as *mut c_void;
        let idx = GV100
            .0
            .iter()
            .position(|c| {
                // SAFETY: test-only single-threaded fixture setup; no IRQ is bound to a free slot.
                unsafe { (*c.get()).pci.load(Ordering::Acquire).is_null() }
            })
            .expect("free GV100 slot");
        let setup = |pending: u32, generation: u32| {
            let _lock = crate::gp100_events::EventsLock::acquire();
            // SAFETY: test owns the free slot under `EventsLock`; no IRQ callbacks are bound.
            let m = unsafe { &mut *GV100.0[idx].get() };
            m.pci.store(pci, Ordering::Release);
            m.owner = owner;
            m.gpu.store(7, Ordering::Release);
            m.on.store(true, Ordering::Release);
            m.pending.store(pending, Ordering::Release);
            m.generation.store(generation, Ordering::Release);
            m.posts.store(0, Ordering::Release);
        };
        // 1. Unchanged activation: the post is counted.
        setup(0x5, 1);
        let mut posted = Vec::new();
        retry(|gpu, p| posted.push((gpu, p)), &mut []);
        assert!(posted.contains(&(7, 0x5)), "posted: {posted:?}");
        // SAFETY: the slot is owned by this single-threaded test.
        let e = unsafe { &*GV100.0[idx].get() };
        assert_eq!(e.posts.load(Ordering::Acquire), 1);

        // 2. Owner close during `post_now`: the reset entry does not get the old activation's post.
        setup(0x6, 2);
        let mut posted = Vec::new();
        retry(
            |gpu, p| {
                posted.push((gpu, p));
                gv100_owner_closed(owner);
            },
            &mut [],
        );
        assert_eq!(posted, [(7, 0x6)]);
        assert_eq!(e.posts.load(Ordering::Acquire), 0);
        assert!(e.pci.load(Ordering::Acquire).is_null());

        // 3. Slot rebound to a new activation during `post_now`: the generation changed, so the
        //    old activation's post is not counted for the new one.
        setup(0x7, 3);
        let mut posted = Vec::new();
        retry(
            |gpu, p| {
                posted.push((gpu, p));
                gv100_owner_closed(owner);
                let _lock = crate::gp100_events::EventsLock::acquire();
                // SAFETY: test owns the free slot under `EventsLock`; no IRQ callbacks are bound.
                let m = unsafe { &mut *GV100.0[idx].get() };
                m.pci.store(pci, Ordering::Release);
                m.owner = owner;
                m.gpu.store(9, Ordering::Release);
                m.on.store(true, Ordering::Release);
                m.pending.store(0x8, Ordering::Release);
                m.generation.store(5, Ordering::Release);
                m.posts.store(0, Ordering::Release);
            },
            &mut [],
        );
        assert_eq!(posted, [(7, 0x7)]);
        assert_eq!(
            e.posts.load(Ordering::Acquire),
            0,
            "old post must not be counted into the rebound activation"
        );
        assert_eq!(e.pending.load(Ordering::Acquire), 0x8);
        // Clean up the slot: close the owner.
        gv100_owner_closed(owner);
        assert!(e.pci.load(Ordering::Acquire).is_null());
    }

    /// `gv100_chain` and `gv100_alone` must call `nv_rs_irq_bind` (which takes the sleepable
    /// IRQ transition mutex) with `EventsLock` released: both the normal path and the fallback
    /// when the compatibility table has no free slot.
    #[test]
    fn gv100_bind_is_called_with_events_lock_released() {
        unsafe extern "C" {
            fn fixture_irq_regs(
                model: Option<unsafe extern "C" fn(*mut c_void, u64, *mut u32, bool) -> i32>,
            );
            fn fixture_gp100_events_lock_bind_reset();
            fn fixture_gp100_events_lock_bind_counts(
                free_count: *mut usize,
                held_count: *mut usize,
            );
        }
        unsafe extern "C" fn t_mask(_: *mut c_void) -> i32 {
            0
        }
        unsafe extern "C" fn t_unmask(_: *mut c_void) -> i32 {
            0
        }
        unsafe extern "C" fn t_top(_: *mut c_void, _: u32) -> u32 {
            0
        }
        unsafe extern "C" fn t_thread(_: *mut c_void, _: u32) {}
        static TEST_OPS: IrqCallbacks = IrqCallbacks {
            mask: t_mask,
            unmask: t_unmask,
            top: t_top,
            thread: t_thread,
        };
        unsafe extern "C" fn regs(_: *mut c_void, _: u64, v: *mut u32, write: bool) -> i32 {
            if !write {
                // SAFETY: the fixture passes a valid word.
                unsafe { *v = 1 };
            }
            0
        }
        let counts = || {
            let (mut free, mut held) = (0usize, 0usize);
            // SAFETY: host test fixture counters.
            unsafe {
                fixture_gp100_events_lock_bind_counts(&mut free, &mut held);
            }
            (free, held)
        };
        /// Clears the register model and the table slots on drop, including on an assertion
        /// failure, so one failing case cannot leave events enabled for the next test.
        struct BindFixtureGuard(*mut c_void);
        impl Drop for BindFixtureGuard {
            fn drop(&mut self) {
                gv100_owner_closed(self.0);
                // SAFETY: reverses the `fixture_irq_regs(Some(regs))` of the test.
                unsafe { fixture_irq_regs(None) };
            }
        }
        let owner = 0x4100usize as *mut c_void;
        let pci = 0x2100usize as *mut c_void;
        // SAFETY: test setup; the guard clears the model and the table on return.
        unsafe { fixture_irq_regs(Some(regs)) };
        let _guard = BindFixtureGuard(owner);
        // SAFETY: host test fixture reset.
        unsafe { fixture_gp100_events_lock_bind_reset() };
        let rc = unsafe { gv100_chain(owner, pci, 7, &TEST_OPS, core::ptr::null_mut(), true) };
        assert_eq!(rc, 0);
        assert_eq!(counts(), (1, 0), "normal chain bind must run outside EventsLock");
        gv100_owner_closed(owner);
        // SAFETY: host test fixture reset.
        unsafe { fixture_gp100_events_lock_bind_reset() };
        let _rc = unsafe { gv100_alone(owner, pci, 7) };
        let (free, held) = counts();
        assert!(free >= 1, "alone bind must run outside EventsLock");
        assert_eq!(held, 0, "alone bind must not run under EventsLock");
        gv100_owner_closed(owner);
        // Saturate the compatibility table: the fallback bind must also run outside the lock.
        {
            let _lock = crate::gp100_events::EventsLock::acquire();
            for (i, cell) in GV100.0.iter().enumerate() {
                // SAFETY: the test owns the table under EventsLock.
                let e = unsafe { &mut *cell.get() };
                e.pci.store((0x5000 + i) as *mut c_void, Ordering::Release);
                e.owner = owner;
                e.gpu.store(u32::try_from(i).unwrap() + 1, Ordering::Release);
            }
        }
        // SAFETY: host test fixture reset.
        unsafe { fixture_gp100_events_lock_bind_reset() };
        let rc = unsafe { gv100_chain(owner, pci, 7, &TEST_OPS, core::ptr::null_mut(), true) };
        assert_eq!(rc, 0);
        assert_eq!(
            counts(),
            (1, 0),
            "saturated compatibility-table fallback bind must run outside EventsLock"
        );
        // SAFETY: host test fixture reset; the saturated slots stay until the guard clears them.
        unsafe { fixture_gp100_events_lock_bind_reset() };
        let rc = unsafe { gv100_alone(owner, pci, 7) };
        assert_ne!(rc, 0, "saturated table leaves alone bind with EINVAL");
        assert_eq!(
            counts(),
            (0, 0),
            "a saturated table leaves alone bind without nv_rs_irq_bind"
        );
    }

    /// GV100 compatibility path: a generation change between the generation load and the swap
    /// (a stop/start or owner close inside the window) discards the combined word instead of
    /// restoring it into the new activation; a stable generation still delivers its word.
    #[test]
    fn gv100_take_pending_drops_word_across_generation_change() {
        let gpu = AtomicU32::new(7);
        let on = AtomicBool::new(true);
        let pending = AtomicU32::new(0x3);
        let generation = AtomicU32::new(1);
        assert_eq!(
            crate::gp100_events::take_pending_generation(&gpu, &on, &pending, &generation),
            Some((7, 0x3))
        );
        assert_eq!(pending.load(Ordering::Acquire), 0);

        // Events off: no word is handed to post and the paused owner keeps it.
        on.store(false, Ordering::Release);
        pending.store(0x5, Ordering::Release);
        assert_eq!(
            crate::gp100_events::take_pending_generation(&gpu, &on, &pending, &generation),
            None
        );
        assert_eq!(pending.load(Ordering::Acquire), 0x5);

        // The same activation resumes: its word is delivered to its GPU.
        on.store(true, Ordering::Release);
        assert_eq!(
            crate::gp100_events::take_pending_generation(&gpu, &on, &pending, &generation),
            Some((7, 0x5))
        );

        // The generation changes between the generation load and the swap with a combined
        // old/new word in `pending` (old 0x5 | new 0x8): the swap takes it and the snapshot
        // drops it, never restoring it into the new activation.
        pending.store(0x5, Ordering::Release);
        let got = crate::gp100_events::take_pending_generation_with(
            &gpu,
            &on,
            &pending,
            &generation,
            || {
                generation.fetch_add(1, Ordering::AcqRel);
                gpu.store(11, Ordering::Release);
                pending.fetch_or(0x8, Ordering::AcqRel);
                on.store(false, Ordering::Release);
                generation.fetch_add(1, Ordering::AcqRel);
                on.store(true, Ordering::Release);
            },
        );
        assert_eq!(got, None);
        assert_eq!(pending.load(Ordering::Acquire), 0);

        // A new activation's own word is posted to the new GPU.
        pending.store(0x6, Ordering::Release);
        assert_eq!(
            crate::gp100_events::take_pending_generation(&gpu, &on, &pending, &generation),
            Some((11, 0x6))
        );
    }

    #[test]
    fn gp104_p4_top_mask_unmask_and_close() {
        use nv_rs_core::gpu::timeout::GpuId;
        use nv_rs_core::mmu::{
            engine_cache::EngineCache,
            engine_discovery::{Profile, Topology},
        };
        unsafe extern "C" {
            fn fixture_irq_regs(
                model: Option<unsafe extern "C" fn(*mut c_void, u64, *mut u32, bool) -> i32>,
            );
            fn fixture_set_irq_bind_busy_no_mask(enable: i32);
            fn fixture_set_irq_mode(mode: u32);
            fn fixture_irq_top() -> u32;
            fn nv_rs_irq_close_notify(owner: *mut c_void, retire: extern "C" fn(*mut c_void)) -> i32;
            fn nv_rs_test_fast_nonstall_reset();
        }
        static MODE: AtomicU32 = AtomicU32::new(0);
        static PMC_READS: AtomicU32 = AtomicU32::new(0);
        static GR_ACK: AtomicU32 = AtomicU32::new(0);
        static CLEAR_WRITES: AtomicU32 = AtomicU32::new(0);
        static REARM_BEFORE_SET: AtomicU32 = AtomicU32::new(0);
        static SET_WRITES: AtomicU32 = AtomicU32::new(0);
        unsafe extern "C" fn regs(_: *mut c_void, off: u64, v: *mut u32, write: bool) -> i32 {
            let mode = MODE.load(Ordering::Acquire);
            if mode == 2 {
                return -19;
            }
            if write {
                if mode == 6 && off == u64::from(MSI_REARM) {
                    return -19;
                }
                // SAFETY: the fixture supplies the register value for each write.
                let value = unsafe { *v };
                if off == 0x40_0120 {
                    GR_ACK.store(value, Ordering::Release);
                } else if off == u64::from(MSI_REARM) {
                    REARM_BEFORE_SET.store(if value == 0 { 1 } else { 3 }, Ordering::Release);
                } else if off == u64::from(PMC_INTR_EN_SET_NONSTALL) {
                    if REARM_BEFORE_SET.load(Ordering::Acquire) == 1 {
                        REARM_BEFORE_SET.store(2, Ordering::Release);
                    }
                    SET_WRITES.fetch_add(1, Ordering::Relaxed);
                } else if off == 0x184 {
                    CLEAR_WRITES.fetch_add(1, Ordering::Relaxed);
                }
                return 0;
            }
            // SAFETY: fixture passes a valid output word pointer.
            unsafe {
                *v = match (mode, off) {
                    (5, 0x104) => {
                        if PMC_READS.fetch_add(1, Ordering::Relaxed) == 0 {
                            1 << 12
                        } else {
                            u32::MAX
                        }
                    }
                    (4, 0x104 | 0x144) => u32::MAX,
                    (1, 0x144) => 1,
                    (0, 0x104) => 1 << 12,
                    (0, 0x40_0120) => 2,
                    _ => 0,
                };
            }
            0
        }
        let (mut device_words, mut runlist_masks) = ([0u32; 64], [0u32; 16]);
        (device_words[0], device_words[1], device_words[2]) = (
            0x8000_003e | (1 << 21) | (12 << 15),
            0x8000_0003,
            5 | (0x10 << 3),
        );
        runlist_masks[0] = 1 << 1;
        let topo = Topology {
            pbdma_count: 1,
            fault_id_base: 0,
            runlist_masks,
            device_words,
            skip_unknown_devices: false,
        };
        let mut cache = EngineCache::<8>::new(GpuId(42)).unwrap();
        let owner_id = cache.adopt(GpuId(42)).unwrap();
        cache.construct_for(owner_id, &topo, Profile::Gp104).unwrap();
        let sources = gp104_nonstall::Sources::from_fifo(&cache.published(owner_id).unwrap()).unwrap();
        let (owner, pci) = (0x5100usize as *mut c_void, 0x5200usize as *mut c_void);
        struct Guard(*mut c_void);
        impl Drop for Guard {
            fn drop(&mut self) {
                MODE.store(0, Ordering::Release);
                gv100_owner_closed(self.0);
                // SAFETY: host test fixture reset.
                unsafe {
                    fixture_set_irq_mode(MSI);
                    fixture_set_irq_bind_busy_no_mask(0);
                    fixture_irq_regs(None);
                    nv_rs_test_fast_nonstall_reset();
                }
            }
        }
        let _guard = Guard(owner);
        MODE.store(0, Ordering::Release);
        // SAFETY: host test fixture registers a valid static register model and owner/pci tokens.
        unsafe {
            fixture_irq_regs(Some(regs));
            assert_eq!(gv100_alone_p4(owner, pci, 42, &sources), 0);
            assert_eq!(gv100_alone_p4(owner, pci, 42, &sources), EINVAL);
            assert_eq!(gv100_alone(owner, pci, 42), EINVAL);
        }
        let e = GV100
            .0
            .iter()
            // SAFETY: single-threaded test owns the bound slot until `_guard` drops.
            .map(|c| unsafe { &*c.get() })
            .find(|e| e.pci.load(Ordering::Acquire) == pci)
            .expect("bound P4 slot");
        assert!(e.p4.is_some());
        GR_ACK.store(0, Ordering::Release);
        REARM_BEFORE_SET.store(0, Ordering::Release);
        // SAFETY: the fixture holds the registered callback until close.
        unsafe {
            assert_eq!(fixture_irq_top(), WAKE_THREAD);
            assert_eq!(GR_ACK.load(Ordering::Acquire), 2);
            assert_eq!(REARM_BEFORE_SET.load(Ordering::Acquire), 1);
            fixture_set_irq_mode(INTX);
            GR_ACK.store(0, Ordering::Release);
            REARM_BEFORE_SET.store(0, Ordering::Release);
            assert_eq!(fixture_irq_top(), WAKE_THREAD);
            assert_eq!(GR_ACK.load(Ordering::Acquire), 2);
            assert_eq!(REARM_BEFORE_SET.load(Ordering::Acquire), 0);
            fixture_set_irq_mode(MSI);
        }
        assert_ne!(e.pending.load(Ordering::Acquire) & 1, 0);
        assert_eq!(
            translate_p4_events((1 << 0) | (1 << 11) | (1 << 12) | (1 << 13) | (1 << 14) | (1 << 15)),
            (1 << 0)
                | (1 << SLOT_FIFO)
                | (1 << SLOT_NVENC0)
                | (1 << (SLOT_NVENC0 + 1))
                | (1 << SLOT_SEC2)
                | (1 << SLOT_NVDEC0)
        );
        e.pending.store(0, Ordering::Release);
        PMC_READS.store(0, Ordering::Release);
        MODE.store(5, Ordering::Release);
        // SAFETY: the fixture holds the registered callback until close.
        assert_eq!(unsafe { fixture_irq_top() }, NONE);
        assert_eq!(REARM_BEFORE_SET.load(Ordering::Acquire), 1);
        assert_eq!(e.pending.load(Ordering::Acquire), 0);
        MODE.store(3, Ordering::Release);
        assert_eq!(e.top_outcome(), (false, false));
        MODE.store(4, Ordering::Release);
        assert_eq!(e.top_outcome(), (false, false));
        assert_eq!(e.mask_hw(), ESTALE);
        MODE.store(0, Ordering::Release);
        REARM_BEFORE_SET.store(0, Ordering::Release);
        SET_WRITES.store(0, Ordering::Release);
        assert_eq!(e.unmask_hw(false), 0);
        assert_eq!(REARM_BEFORE_SET.load(Ordering::Acquire), 2);
        assert_eq!(SET_WRITES.load(Ordering::Acquire), 1);
        assert!(e.on.load(Ordering::Acquire));
        MODE.store(6, Ordering::Release);
        SET_WRITES.store(0, Ordering::Release);
        assert_eq!(e.unmask_hw(false), -19);
        assert_eq!(SET_WRITES.load(Ordering::Acquire), 0);
        assert!(!e.on.load(Ordering::Acquire));
        MODE.store(0, Ordering::Release);
        assert_eq!(e.unmask_hw(false), 0);
        assert!(e.on.load(Ordering::Acquire));
        MODE.store(1, Ordering::Release);
        assert_eq!(e.mask_hw(), ESTALE);
        assert!(!e.on.load(Ordering::Acquire));
        MODE.store(2, Ordering::Release);
        assert_eq!((e.top_outcome(), e.mask_hw(), e.unmask_hw(false)), ((false, false), ESTALE, ENODEV));
        assert!(!e.on.load(Ordering::Acquire));
        MODE.store(0, Ordering::Release);
        assert_eq!(e.mask_hw(), 0);
        assert_eq!(e.unmask_hw(false), 0);
        assert!(e.on.load(Ordering::Acquire));
        extern "C" fn retire(owner: *mut c_void) {
            gv100_owner_closed(owner);
        }
        // SAFETY: the fixture holds the live owner and registered callbacks.
        assert_eq!(unsafe { nv_rs_irq_close_notify(owner, retire) }, 0);
        assert!(e.p4.is_none() && e.pci.load(Ordering::Acquire).is_null());
        // Incumbent-owner -EBUSY (ops->mask not invoked) must not touch hardware or retain slot.
        CLEAR_WRITES.store(0, Ordering::Release);
        // SAFETY: fixture register model is active with live tokens.
        unsafe {
            fixture_set_irq_bind_busy_no_mask(1);
            assert_eq!(gv100_alone_p4(owner, pci, 42, &sources), -16);
        }
        assert_eq!(CLEAR_WRITES.load(Ordering::Acquire), 0);
        assert!(
            e.p4.is_none()
                && !e.p4_mask_dirty.load(Ordering::Acquire)
                && !e.p4_mask_attempted.load(Ordering::Acquire)
                && e.pci.load(Ordering::Acquire).is_null()
                && e.owner.is_null()
        );
        MODE.store(1, Ordering::Release);
        // SAFETY: the fixture owns the callback and tokens through the successful close.
        unsafe {
            assert_eq!(gv100_alone_p4(owner, pci, 42, &sources), ESTALE);
            assert_eq!(CLEAR_WRITES.load(Ordering::Acquire), 2);
            assert_eq!(nv_rs_irq_close_notify(owner, retire), -5);
            assert!(e.p4.is_some() && e.p4_mask_dirty.load(Ordering::Acquire));
            MODE.store(0, Ordering::Release);
            assert_eq!(nv_rs_irq_close_notify(owner, retire), 0);
        }
        assert!(e.p4.is_none() && !e.p4_mask_dirty.load(Ordering::Acquire));
    }
}
