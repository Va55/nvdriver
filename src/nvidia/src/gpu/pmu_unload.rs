//! GV100 PMU class Unload after a light-secure start.
//!
//! Original: the class function _nv052517rm (engine-state Unload, vtable
//! +380) with _nv052000rm, for a GPU that is being shut down (not suspended):
//!
//! 1. Falcon bytes +3a7, +3aa and +3af are cleared and the unload flags are
//!    stored for OBJBIF (+b9c);
//! 2. _nv052000rm, unless PMU+9a2 is set.  First the client list function
//!    (vtable +358; no clients here).  With the PMU initialised: the
//!    MemorySystem function _nv044310rm(…, 0); PMU+f70 = 1; the detach
//!    command (unit 0x0f, function 1, 0x14 bytes) on the HIGH-priority
//!    queue; when byte +0x10 of its reply is set, a wait (line 0x7b8) until
//!    the event (0x0f, 1) clears PMU+f70; on success IRQMCLR = 0x40 (PMU+aa0
//!    _nv052235rm).  With the PMU not initialised: the engine reset is
//!    asserted and released (PMU+a70 _nv052194rm twice: 0x10a3c0 = 1, ten
//!    reads, = 0, ten reads).  Then, in every case: the client list function
//!    (vtable +360), the kernel-side state word = 0 (_nv051831rm), the
//!    transport's teardown (_nv052443rm; a request still waiting is
//!    released, which reads its queue's head).  After a failed detach the
//!    reset sequence _nv052253rm follows.
//! 3. _nv015277rm (nothing: PMU+42a is clear);
//! 4. the surface's CPU mapping is removed (_nv052598rm), its mapping in the
//!    PMU address space (_nv052624rm) and, with PMU+5c7 and PMU+42b set and
//!    PMU+d8c == 0 (normal RM bootstrap mode on this chip), the mapping of
//!    the 0x19d0-byte buffer (_nv052322rm).
//!
//! The Unload does not reset a PMU that detached: it is left running with
//! its message interrupt masked.  What follows in the original's unload
//! order is OBJACR Unload, whose launcher (PMU+2e0 _nv052043rm) refuses
//! with status 99 while the state word is above 1 and resets the PMU
//! itself; the state word 0 stored here is what lets it start.  The surface
//! and instance block memory is released by the class's Destroy
//! (_nv051856rm), which is not part of this module.
//!
//! Compared with 11 rows of original instructions (kind U of the service
//! oracle).  The transcript holds no unload.
use super::pmu_fbq::{self, Queue, Transport};
use super::pmu_irq_service::{STATE_INIT_DONE, STATE_NONE, STATE_STARTED};
use nv_rs_abi::NvStatus;

pub const IRQMCLR: u32 = 0x10_a014;
pub const MESSAGE_INTERRUPT: u32 = 0x40;
pub const ENGINE_RESET: u32 = 0x10_a3c0;
pub const ENGINE_RESET_STATUS: u32 = 0x10_a3c4;
pub const REG_1221FC: u32 = 0x12_21fc;
pub const UNIT_MANAGEMENT: u8 = 0x0f;
pub const FUNCTION_DETACH: u8 = 1;
pub const DETACH_BYTES: usize = 0x14;
/// Byte of the reply that asks the driver to wait for the event.
pub const DETACH_WAIT_OFFSET: usize = 0x10;
pub const DETACH_WAIT_LINE: u32 = 0x7b8;
/// Returned by `_nv052194rm` (`0xa1cae2`) when `pmu+0x80`
/// (`ENGINE_RESET_STATUS >> 4 & 1`) is clear (`0x1b`,
/// `NV_ERR_INSUFFICIENT_PERMISSIONS` in `nvstatuscodes.h`, matching
/// `acr_unload::RESET_NOT_ALLOWED`).
pub const RESET_NOT_ALLOWED: NvStatus = NvStatus(0x1b);
pub const NOT_SUPPORTED: NvStatus = NvStatus(0x56);

pub trait Io: pmu_fbq::Io {
    /// _nv044310rm(gpu, MemorySystem, 0) before the detach command.
    fn memory_system_quiesce(&mut self) -> Result<(), NvStatus>;
    /// _nv052253rm after a failed detach: the PMU reset sequence with the
    /// Falcon running (hold and release, as `acr_unload` performs it).
    fn reset_after_failure(&mut self) -> Result<(), NvStatus>;
    fn surface_cpu_unmap(&mut self) -> Result<(), NvStatus>;
    fn surface_unmap(&mut self) -> Result<(), NvStatus>;
    fn buffer_unmap(&mut self) -> Result<(), NvStatus>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Inputs {
    /// Kernel-side state word: 2 started, 4 initialised.
    pub kernel_state: u32,
    /// PMU+9a2: the detach and the state change are skipped.
    pub pmu_9a2: bool,
    /// PMU+5c7 && PMU+42b && PMU+d8c == 0 (true on a GV100 in normal RM
    /// bootstrap mode 0): `_nv052517rm` (`0x9f4d97..0x9f4dce`) unmaps the
    /// 0x19d0-byte buffer via `_nv052322rm`.
    pub buffer_mapped: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Outcome {
    /// What the original returns (0 on every path executed).
    pub status: NvStatus,
    pub kernel_state: u32,
    /// The detach command and, when asked for, its event completed.
    pub detached: bool,
    /// The reset sequence was requested from the provider.
    pub reset: bool,
}

/// The detach request of _nv052000rm.
pub fn detach_request() -> [u8; DETACH_BYTES] {
    let mut request = [0u8; DETACH_BYTES];
    request[1] = UNIT_MANAGEMENT;
    request[2] = FUNCTION_DETACH;
    request
}

fn engine_reset<S: Io>(io: &mut S, hold: bool) -> Result<(), NvStatus> {
    io.read32(REG_1221FC)?;
    if io.read32(ENGINE_RESET_STATUS)? >> 4 & 1 == 0 {
        return Err(RESET_NOT_ALLOWED);
    }
    io.write32(ENGINE_RESET, u32::from(hold))?;
    for _ in 0..10 {
        io.read32(ENGINE_RESET)?;
    }
    Ok(())
}

fn detach<S: Io>(io: &mut S, transport: &mut Transport) -> Result<bool, NvStatus> {
    io.memory_system_quiesce()?;
    transport.detach_pending = true;
    let mut request = detach_request();
    let outcome = transport.execute_with_scratch_outcome(io, Queue::High, &mut request, 0, None);
    let status = outcome.status?;
    if status == pmu_fbq::TIMEOUT {
        // The teardown releases the request that is still waiting.
        io.read32(transport.command_head(Queue::High))?;
    }
    // Stock divergence SD-240: the posted request also begins with zero
    // status and wait bytes, so only a full clean reply can establish success.
    if status != NvStatus::OK || !outcome.has_clean_caller_reply() {
        return Ok(false);
    }
    if request[DETACH_WAIT_OFFSET] == 0 {
        return Ok(true);
    }
    let mut scratch = [0u8; DETACH_BYTES];
    let waited = transport.wait(io, DETACH_WAIT_LINE, &mut scratch, |transport| {
        !transport.detach_pending
    })?;
    Ok(waited == NvStatus::OK)
}

pub fn unload<S: Io>(
    io: &mut S,
    transport: &mut Transport,
    inputs: &Inputs,
) -> Result<Outcome, NvStatus> {
    let mut outcome = Outcome {
        status: NvStatus::OK,
        kernel_state: inputs.kernel_state,
        detached: false,
        reset: false,
    };
    if !inputs.pmu_9a2 {
        match inputs.kernel_state {
            STATE_INIT_DONE if transport.is_ready() => {
                outcome.detached = detach(io, transport)?;
                if outcome.detached {
                    io.write32(IRQMCLR, MESSAGE_INTERRUPT)?;
                }
                outcome.reset = !outcome.detached;
            }
            STATE_STARTED if !transport.is_ready() => {
                engine_reset(io, true)?;
                engine_reset(io, false)?;
            }
            _ => return Err(NOT_SUPPORTED),
        }
        outcome.kernel_state = STATE_NONE;
        transport.shut_down();
        if outcome.reset {
            io.reset_after_failure()?;
        }
    }
    io.surface_cpu_unmap()?;
    io.surface_unmap()?;
    if inputs.buffer_mapped {
        io.buffer_unmap()?;
    }
    Ok(outcome)
}

/// Returns whether PMU teardown cleanup may unmap deferred PMU surfaces and release the
/// PMU address space (`pmu_bar2::Space::release`).
///
/// Confirmed PMU stop (`pmu_stopped`) and no unconfirmed fan stop (`!fan_stop_unconfirmed`)
/// are always required before unmapping deferred surfaces or clearing address-space
/// descriptors (instance block and surface descriptors can remain initialized even when
/// `pmu_bar2::Space::in_use()` is false).
#[must_use]
pub const fn cleanup_may_release_mappings(pmu_stopped: bool, fan_stop_unconfirmed: bool) -> bool {
    pmu_stopped && !fan_stop_unconfirmed
}

#[cfg(test)]
#[path = "pmu_unload_tests.rs"]
mod tests;
