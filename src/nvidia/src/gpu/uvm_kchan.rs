//! The UVM kernel channels of a GPU run by GSP-RM (managed plan step B), as pure code: their RM objects and channel
//! buffer layout ([`SPEC`] and dedicated D2H [`SPEC_D2H`]), and where one push goes in that buffer ([`slot`]). The kernel side
//! (`kernel/uvm_kchan.rs`) builds the channel with `ga10x_kchan`, writes the methods `gpu::uvm_push` encodes, and
//! waits on the tracking semaphore.
//!
//! Stock (open-gpu-kernel-modules 615.71.09, `kernel-open/nvidia-uvm`; the same in 620.85.02): UVM's channels are
//! allocated through `nvUvmInterfaceChannelAllocate` -> `nvGpuOpsChannelAllocate` (`nv_gpu_ops.c`): kernel-privileged,
//! `UVM_OWNED`, GPFIFO and GP_PUT (USERD) in cached system memory with the default `uvm_channel_gpfifo_loc` /
//! `uvm_channel_gpput_loc` (`nv_gpu_ops.c:6141-6157`), and a `GP100_UVM_SW` object under each channel
//! (`nv_gpu_ops.c:6279-6290`). A push is written into the shared pushbuffer, ended with the tracking semaphore's
//! release (`uvm_channel_end_push`, `uvm_channel.c:1492-1600`), entered in the GPFIFO
//! (`internal_channel_submit_work`, `:984-1015`), GP_PUT written and the doorbell rung with the work-submit token
//! (`uvm_hal_turing_host_write_gpu_put`, `uvm_turing_host.c:222-235`).
//!
//! Where this differs from stock, on purpose (none of it is visible to the GPU's methods):
//! - Primary channel ([`SPEC`]) plus one dedicated `GPU_TO_CPU` channel spec ([`SPEC_D2H`]; nothing builds the D2H
//!   channel yet), still not stock's pools of channels per type (`uvm_channel_manager_t`): replays and cancels use the
//!   MEMOPS type, which the primary channel serves.
//! - The pushbuffer is the channel buffer's first part, one [`PUSH_SLOT_BYTES`] slot per GPFIFO entry, instead of
//!   stock's shared `uvm_pushbuffer_t` with chunks of `UVM_PUSHBUFFER_CHUNK_SIZE`; a push is at most [`PUSH_DWORDS`]
//!   dwords (stock: `UVM_MAX_PUSH_SIZE`, 128 KiB). The tracking semaphore is a word of the channel buffer, not an
//!   entry of the GPU semaphore pool.
//! - The copy engine is the first async one (`ga10x_kchan::pick_first_async_ce`), not the one stock's CE selection
//!   picks for MEMOPS (`channel_manager_pick_ces`).
//! - Every push is waited for before the next begins (the caller's `push_wait`): one push in flight, so the slot and
//!   the GPFIFO entry of the next put are always free.
#![forbid(unsafe_code)]

use super::kchan::{kernel_client, Extra, Geometry, Handles, Spec, CLASS_UVM_SW, MEMORY_CACHED};

/// GPFIFO entries (stock's `uvm_channel_num_gpfifo_entries` default, 1024, `uvm_channel.c`).
pub const GPFIFO_ENTRIES: u32 = 1024;
/// The pushbuffer slot of one GPFIFO entry.
pub const PUSH_SLOT_BYTES: u32 = 1024;
/// The most dwords one push may hold, its end (the tracking semaphore release) included.
pub const PUSH_DWORDS: u32 = PUSH_SLOT_BYTES / 4;
/// Dwords a push keeps in reserve for its end: `end_semaphore_release` is a 4-dword SET_SEMAPHORE_A..C method plus a
/// 2-dword LAUNCH_DMA (`gpu::uvm_push::Push::ce_semaphore_release`).
pub const END_DWORDS: u32 = 6;
/// The pages of the pushbuffer, then the GPFIFO ring, the USERD page and the semaphore page.
const PUSHBUFFER_PAGES: u32 = GPFIFO_ENTRIES * PUSH_SLOT_BYTES / 0x1000;
const GPFIFO_PAGES: u32 = GPFIFO_ENTRIES * 8 / 0x1000;
/// The channel buffer page holding USERD (GP_PUT in system memory, as stock's `uvm_channel_gpput_loc=sys`).
pub const USERD_PAGE: u32 = PUSHBUFFER_PAGES + GPFIFO_PAGES;
/// The channel buffer page holding the tracking semaphore.
pub const SEMAPHORE_PAGE: u32 = USERD_PAGE + 1;
/// Byte offset of the tracking semaphore's word in the channel buffer.
pub const SEMAPHORE_OFFSET: u32 = SEMAPHORE_PAGE * 0x1000;
/// Byte offset of the GPFIFO ring in the channel buffer.
pub const GPFIFO_OFFSET: u32 = PUSHBUFFER_PAGES * 0x1000;
const CHANNEL_PAGES: u32 = SEMAPHORE_PAGE + 1;
/// The channel buffer's GPU VA in the channel's own VA space (below the split-VAS window, 4 KiB aligned).
pub const PB_VA: u64 = 0x0000_0020_0000_0000;
/// The tracking semaphore's GPU VA.
pub const SEMAPHORE_VA: u64 = PB_VA + SEMAPHORE_OFFSET as u64;

/// Shared buffer geometry for both UVM kernel copy-engine channels (primary [`SPEC`] and dedicated
/// D2H [`SPEC_D2H`]). Each channel owns its own `FERMI_VASPACE_A`, so both reuse the same GPU VAs.
const GEOMETRY: Geometry = Geometry {
    channel_pages: CHANNEL_PAGES,
    channel_size: CHANNEL_PAGES * 0x1000,
    gpfifo_offset: GPFIFO_OFFSET,
    gpfifo_entries: GPFIFO_ENTRIES,
    pb_va: PB_VA,
    notifier_va: PB_VA + 0x0020_0000,
    notifier_size: 0x30,
    // the tracking semaphore starts at 0 (the build zeroes this word after the token)
    zero_word: Some(SEMAPHORE_OFFSET),
    channel_cache: MEMORY_CACHED,
    userd_page: Some(USERD_PAGE),
};

const fn uvm_spec(handles: Handles, uvm_sw: u32) -> Spec {
    Spec {
        handles,
        // stock UVM passes no NVOS04 flags beyond the privilege of a kernel client
        request_flags: 0,
        uvm_owned: true,
        extra: Some(Extra {
            handle: uvm_sw,
            class: CLASS_UVM_SW,
        }),
        geometry: GEOMETRY,
    }
}

/// The UVM kernel channel's objects and layout. Handles from the reserved kernel-client range
/// ([`kernel_client::UVM`]).
pub const SPEC: Spec = uvm_spec(
    Handles {
        client: kernel_client::UVM,
        device: 0xcaf0_0020,
        subdevice: 0xcaf0_0021,
        vaspace: 0xbaba_0062,
        channel: 0xbaba_0065,
        copy: 0xbaba_0066,
        group: 0xcaf0_0022,
        error_notifier: 0xbaba_0063,
        userd: 0xbaba_0064,
    },
    0xbaba_0067,
);

/// The dedicated D2H (`GPU_TO_CPU`) UVM kernel channel's objects and layout: same flags,
/// ownership, `GP100_UVM_SW` class, and buffer geometry as [`SPEC`], with its own client
/// ([`kernel_client::UVM_D2H`]) and disjoint object handle block (`0xcaf0_003x` / `0xbaba_007x`).
pub const SPEC_D2H: Spec = uvm_spec(
    Handles {
        client: kernel_client::UVM_D2H,
        device: 0xcaf0_0030,
        subdevice: 0xcaf0_0031,
        vaspace: 0xbaba_0072,
        channel: 0xbaba_0075,
        copy: 0xbaba_0076,
        group: 0xcaf0_0032,
        error_notifier: 0xbaba_0073,
        userd: 0xbaba_0074,
    },
    0xbaba_0077,
);

const _: () = assert!(SPEC.geometry.fits());
const _: () = assert!(SPEC_D2H.geometry.fits());

/// Where the push at GPFIFO entry `put` goes ([`slot`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slot {
    /// Byte offset and GPU VA of the push's pushbuffer slot.
    pub pb_offset: u32,
    pub pb_va: u64,
    /// Byte offset of GPFIFO entry `put` in the channel buffer.
    pub entry_offset: u32,
    /// GP_PUT after this push (`(cpu_put + 1) % num_gpfifo_entries`, `uvm_channel.c:1540`).
    pub new_put: u32,
}

/// The slot, GPFIFO entry and next GP_PUT of a push at entry `put`; `None` for a put outside the ring.
pub const fn slot(put: u32) -> Option<Slot> {
    if put >= GPFIFO_ENTRIES {
        return None;
    }
    let pb_offset = put * PUSH_SLOT_BYTES;
    Some(Slot {
        pb_offset,
        pb_va: PB_VA + pb_offset as u64,
        entry_offset: GPFIFO_OFFSET + put * 8,
        new_put: (put + 1) % GPFIFO_ENTRIES,
    })
}

/// Whether the push of `queued` has completed, given the completed value `completed` the tracking semaphore gave
/// (`uvm_gpu_tracking_semaphore_is_value_completed`).
pub const fn is_completed(completed: u64, queued: u64) -> bool {
    completed >= queued
}

#[cfg(test)]
#[path = "uvm_kchan_tests.rs"]
mod tests;
