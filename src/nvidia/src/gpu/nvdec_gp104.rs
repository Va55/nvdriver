// SPDX-License-Identifier: LicenseRef-MITNC-1.1
//! GP104 (`chip HAL 0x1f`) `OBJBSP` (`NVDEC0`) runtime Falcon engine state,
//! LS image selection, scrub mailbox/halt checks, and `0xc2b0` channel-alloc lifecycle.
//!
//! Stock 580.178.04 `nv-kernel.o_binary` (`_nv005951rm`/`_nv005952rm`, HAL `0x1f`):
//! - `_nv046934rm` (`+0x3c8`): `base = 0x8_4000`, `base2 = 0x8_4600`; `_nv046468rm`: desc
//!   `0x8f99_e100`, tag `0x0e`; `_nv016036rm`: class `0xc2b0` (`NVC2B0_VIDEO_DECODER`).
//! - `_nv046969rm` (`+0x3d8`) + `_nv046956rm`: `0x2_1644` bit 0 clear (`slot_3d8 == true`)
//!   selects GP104 WPR1 alternate `0x1147148/0x1147118`; bit 0 set selects primary
//!   `0x1147160/0x1147130` (shared signature `0x11475e0`, matching `wpr_blob::GP104_RECORDS`).
//! - `_nv046476rm`: `MAILBOX0` `0xfeed_0000` (in progress) / `0xfeed_0001` (complete) / else `0x40`.
//! - `_nv028782rm`: `CPUCTL` bit 4 (`HALTED`) poll (`TIMEOUT` `0x65`); `_nv028764rm`: `STARTCPU`
//!   via `CPUCTL_ALIAS` (`0x130`) when `CPUCTL_ALIAS_EN` (`0x40`) is set, else `CPUCTL` (`0x100`).
//! - `_nv046983rm`: `MC_ENGINE_IDX_NVDEC` (`0x41`) -> RC error ID `0x44`
//!   (`ROBUST_CHANNEL_NVDEC0_ERROR`, Xid 68, passed to `_nv028741rm` `flcnService`);
//!   distinct from `NV2080_NOTIFIERS_NVDEC0` (`0x0e`). `_nv046984rm`: BLCG+SLCG.
//! - `_nv046466rm`/`_nv046472rm`/`_nv046474rm`/`_nv046470rm`: channel alloc/free/count/unload.
//!   Fail-closed hardening vs stock (stock divergences `SD-5158`, `SD-5158b`, `SD-5158c`, `SD-5158d`
//!   in `docs/STOCK_DIVERGENCES.md`): `alloc_channel` validates `FALCON_MAILBOX0` ==
//!   `SCRUB_MAILBOX_COMPLETE` after `wait_for_halt` and propagates scrub-wait/mailbox errors
//!   (retaining `scrubbing_in_progress`, `SD-5158`), verifies `LSMODE`/`DMACTL` (`SD-5158b`), and
//!   rolls back `ITFEN` + `DMACTL` on start failure (retaining any failed rollback for `unload`
//!   retry, `SD-5158c`); `unload` refuses active channels (`STATE_IN_USE`, `SD-5158d`), retries
//!   pending rollback (`SD-5158c`), and clears `ITFEN`.

use super::bar0_poll::{is_masked_pending, read32_checked};
use super::clock_gating::{
    self, ChipTable, Inputs as ClockGatingInputs, Services as ClockGatingServices,
};
use super::nvdec_hs_inputs::{GP104_BUNDLE_260, GP104_NVDEC_BASE, GP104_NVDEC_BASE2};
use super::nvdec_hs_run::{
    CPUCTL, CPUCTL_ALIAS, CPUCTL_ALIAS_EN, CPUCTL_HALTED, CPUCTL_STARTCPU, DMACTL, ITFEN,
    NVDEC_ENGINE, NVDEC_TABLE, REG_21644,
};
use super::registers::RegisterIo;
use super::video_falcon::{
    service_host_interrupt, set_interface_enable, wait_for_halt as falcon_wait_for_halt,
    wait_idle as falcon_wait_idle, FalconInterruptError, FalconInterruptOutcome, FALCON_BOOTVEC,
    FALCON_IDLESTATE, FALCON_IRQMCLR, FALCON_MAILBOX0, FALCON_SCTL, FALCON_SCTL_LSMODE,
};
use crate::rmapi::status::{
    INSUFFICIENT_RESOURCES, INVALID_ARGUMENT, INVALID_CLASS, INVALID_STATE, STATE_IN_USE, TIMEOUT,
};
use nv_rs_abi::NvStatus;

pub const GP104_NVDEC_CLASS: u32 = 0xc2b0;
pub use super::video_falcon::{
    FALCON_IRQDEST, FALCON_IRQMASK, FALCON_IRQSCLR, FALCON_IRQSTAT, FALCON_IRQ_ERROR_MASK,
    FALCON_IRQ_EXTERR, FALCON_IRQ_HALT, FALCON_IRQ_SWGEN0, FALCON_IRQ_SWGEN1,
    FALCON_ITFEN_READY_MASK,
};
pub const FALCON_DMACTL_SCRUBBING_MASK: u32 = 0x06;
pub const FALCON_DMACTL_REQUIRE_CTX: u32 = 0x01;
pub const GP104_NVDEC_ENGINE_TAG: u32 = 0x0e;
pub const GP104_NVDEC_MC_ENGINE_IDX: u16 = 0x41;
/// `ROBUST_CHANNEL_NVDEC0_ERROR` (Xid 68) passed to `_nv028741rm` by `_nv046983rm`.
/// Distinct from `NV2080_NOTIFIERS_NVDEC0` (`0x0e`).
pub const GP104_NVDEC_RC_ERROR_ID: u32 = 0x44;
pub const SCRUB_MAILBOX_IN_PROGRESS: u32 = 0xfeed_0000;
pub const SCRUB_MAILBOX_COMPLETE: u32 = 0xfeed_0001;
pub const GP104_NVDEC_LS_PRIMARY_IMAGE: u32 = 0x0114_7160;
pub const GP104_NVDEC_LS_PRIMARY_LAYOUT: u32 = 0x0114_7130;
pub const GP104_NVDEC_LS_ALT_IMAGE: u32 = 0x0114_7148;
pub const GP104_NVDEC_LS_ALT_LAYOUT: u32 = 0x0114_7118;
pub const GP104_NVDEC_LS_SIGNATURE: u32 = 0x0114_75e0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gp104NvdecRegisters {
    pub falcon: u32,
    pub base2: u32,
    pub engine_desc: u32,
    pub engine_tag: u32,
    pub class_id: u32,
    pub hs_bundle: u32,
}

impl Gp104NvdecRegisters {
    /// GP104 exposes a single NVDEC instance (`instance == 0`); `_nv046934rm` / `_nv046468rm`.
    pub const fn for_instance(instance: u32) -> Option<Self> {
        if instance != 0 {
            return None;
        }
        Some(Self {
            falcon: GP104_NVDEC_BASE,
            base2: GP104_NVDEC_BASE2,
            engine_desc: NVDEC_ENGINE,
            engine_tag: GP104_NVDEC_ENGINE_TAG,
            class_id: GP104_NVDEC_CLASS,
            hs_bundle: GP104_BUNDLE_260,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gp104NvdecLsSelection {
    pub slot_3d8: bool,
    pub image_descriptor: u32,
    pub layout_descriptor: u32,
    pub signature_descriptor: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gp104NvdecAllocConfig {
    pub class_id: u32,
    pub bootvec: u32,
    pub max_polls: u32,
    pub delay_us: u32,
}

/// Evaluates `_nv046969rm` (`0x2_1644`) -> GP104 WPR1 LS NVDEC descriptors (`_nv046956rm`).
pub fn select_ls_records<R: RegisterIo>(io: &mut R) -> Result<Gp104NvdecLsSelection, NvStatus> {
    let slot_3d8 = (read32_checked(io, REG_21644)? & 1) == 0;
    let (image_descriptor, layout_descriptor) = if slot_3d8 {
        (GP104_NVDEC_LS_ALT_IMAGE, GP104_NVDEC_LS_ALT_LAYOUT)
    } else {
        (GP104_NVDEC_LS_PRIMARY_IMAGE, GP104_NVDEC_LS_PRIMARY_LAYOUT)
    };
    Ok(Gp104NvdecLsSelection {
        slot_3d8,
        image_descriptor,
        layout_descriptor,
        signature_descriptor: GP104_NVDEC_LS_SIGNATURE,
    })
}

/// Decodes `FALCON_MAILBOX0` (`0x8_4040`) for VPR scrub completion (`_nv046476rm`).
pub fn check_scrub_mailbox<R: RegisterIo>(
    regs: Gp104NvdecRegisters,
    io: &mut R,
) -> Result<bool, NvStatus> {
    match read32_checked(io, regs.falcon + FALCON_MAILBOX0)? {
        SCRUB_MAILBOX_IN_PROGRESS => Ok(false),
        SCRUB_MAILBOX_COMPLETE => Ok(true),
        _ => Err(INVALID_STATE),
    }
}

/// Structured outcome of servicing one GP104 `OBJBSP` interrupt (`_nv046983rm` -> `_nv028741rm`).
pub type NvdecInterruptOutcome = FalconInterruptOutcome;

/// Error returned by [`service_interrupt`], retaining any side effects already committed to
/// hardware before the BAR0 failure.
pub type NvdecInterruptError = FalconInterruptError;

/// Polls `FALCON_IDLESTATE` (`0x8_404c`) until zero, failing closed on PRI faults.
pub fn wait_idle<R: RegisterIo, D: FnMut(u32)>(
    regs: Gp104NvdecRegisters,
    io: &mut R,
    max_polls: u32,
    delay_us: u32,
    delay: D,
) -> Result<u32, NvStatus> {
    falcon_wait_idle(io, regs.falcon, max_polls, delay_us, delay)
}

/// Returns `(IRQSTAT & IRQMASK) != 0` (`_nv028543rm`), failing closed on PRI faults.
pub fn is_interrupt_pending<R: RegisterIo>(
    regs: Gp104NvdecRegisters,
    io: &mut R,
) -> Result<bool, NvStatus> {
    is_masked_pending(
        io,
        regs.falcon + FALCON_IRQSTAT,
        regs.falcon + FALCON_IRQMASK,
    )
}

/// Services host-routed Falcon interrupts for GP104 `OBJBSP` (`NVDEC0`,
/// `_nv046983rm` -> `_nv028741rm` -> `_nv028663rm`).
///
/// Validates `mc_engine_idx` before touching BAR0, clears only host-routed pending bits
/// (`IRQSTAT & IRQMASK & IRQDEST`) via `IRQSCLR`, returns early without re-reading when idle,
/// populates `rc_error_id` with `ROBUST_CHANNEL_NVDEC0_ERROR` (`0x44`, Xid 68; distinct from
/// `NV2080_NOTIFIERS_NVDEC0` `0x0e`) for the caller to report on `HALT` or `EXTERR`, and re-reads
/// the remaining pending mask after clearing. On a mid-service BAR0 failure, returns
/// [`NvdecInterruptError`] preserving any `initial_pending`, `acked`, and decoded flags already
/// committed.
pub fn service_interrupt<R: RegisterIo>(
    regs: Gp104NvdecRegisters,
    io: &mut R,
    mc_engine_idx: u16,
) -> Result<NvdecInterruptOutcome, NvdecInterruptError> {
    let Some(error_id) = rc_error_id(mc_engine_idx) else {
        return Err(NvdecInterruptError {
            status: INVALID_ARGUMENT,
            partial: NvdecInterruptOutcome::empty(),
        });
    };
    service_host_interrupt(io, regs.falcon, error_id)
}

/// Polls `FALCON_CPUCTL` (`0x8_4100`) until `HALTED` (bit 4) is set (`_nv028782rm`).
pub fn wait_for_halt<R: RegisterIo, D: FnMut(u32)>(
    regs: Gp104NvdecRegisters,
    io: &mut R,
    max_polls: u32,
    delay_us: u32,
    delay: D,
) -> Result<u32, NvStatus> {
    falcon_wait_for_halt(io, regs.falcon, max_polls, delay_us, delay)
}

/// Maps `MC_ENGINE_IDX_NVDEC` (`0x41`) to `ROBUST_CHANNEL_NVDEC0_ERROR` (`0x44`, Xid 68)
/// (`_nv046983rm`). Distinct from `NV2080_NOTIFIERS_NVDEC0` (`0x0e`).
pub const fn rc_error_id(mc_engine_idx: u16) -> Option<u32> {
    if mc_engine_idx == GP104_NVDEC_MC_ENGINE_IDX {
        Some(GP104_NVDEC_RC_ERROR_ID)
    } else {
        None
    }
}

/// Loads BLCG then SLCG for GP104 `NVDEC0` (`0x8_4000`, `_nv046984rm`) via `ChipTable::Gp104`.
///
/// Both BLCG and SLCG are attempted (matching stock `_nv046984rm`'s call sequence), and the
/// first error (BLCG if it fails, otherwise SLCG) is propagated fail-closed instead of
/// discarding both return values (matching `gp104_nvenc::load_clock_gating` and `SD-5470`).
pub fn load_clock_gating<S: ClockGatingServices>(
    services: &mut S,
    inputs: ClockGatingInputs,
) -> Result<(), NvStatus> {
    let blcg = clock_gating::load_blcg_for(services, ChipTable::Gp104, inputs, NVDEC_TABLE);
    let slcg = clock_gating::load_slcg_for(services, ChipTable::Gp104, inputs, NVDEC_TABLE);
    blcg.and(slcg)
}

/// Enables/disables `FALCON_ITFEN` (`CTXEN | MTHDEN`), suppressing no-op writes.
pub fn interface_enable<R: RegisterIo>(
    regs: Gp104NvdecRegisters,
    io: &mut R,
    enable: bool,
) -> Result<u32, NvStatus> {
    set_interface_enable(io, regs.falcon, enable)
}

fn verify_ls_mode<R: RegisterIo>(regs: Gp104NvdecRegisters, io: &mut R) -> Result<(), NvStatus> {
    if (read32_checked(io, regs.falcon + FALCON_SCTL)? & FALCON_SCTL_LSMODE) == 0 {
        return Err(INVALID_STATE);
    }
    Ok(())
}

/// Writes `(cur & !clear) | set` to `reg` only when it differs from `cur`.
fn restore_masked<R: RegisterIo>(
    io: &mut R,
    reg: u32,
    clear: u32,
    set: u32,
) -> Result<(), NvStatus> {
    let cur = read32_checked(io, reg)?;
    let next = (cur & !clear) | set;
    if next != cur {
        io.write32(reg, next)?;
    }
    Ok(())
}

/// Runtime GP104 `OBJBSP` (`NVDEC0`, `0xc2b0`) engine and channel-allocation state machine.
///
/// Not `Clone`/`Copy`: a copy would carry its own `alloc_count` and load state, so `unload`
/// on the copy could bypass the `STATE_IN_USE` guard.
///
/// Ownership contract: `instance` identifies the NVDEC unit within a single GPU (`0` on GP104),
/// not globally across GPUs. Multi-GPU hosts legitimately instantiate one `Gp104NvdecEngine`
/// per physical GPU; each per-GPU device owner must construct and hold at most one instance
/// for a given `(GPU, instance)` pair.
#[derive(Debug, PartialEq, Eq)]
pub struct Gp104NvdecEngine {
    regs: Gp104NvdecRegisters,
    scrubbing_in_progress: bool,
    ls_mode: bool,
    acr_bootstrapped: bool,
    loaded: bool,
    pending_dmactl_restore: bool,
    pending_itfen_restore: Option<u32>,
    alloc_count: u32,
}

impl Gp104NvdecEngine {
    pub const fn new(instance: u32, ls_mode: bool, scrubbing_in_progress: bool) -> Option<Self> {
        let Some(regs) = Gp104NvdecRegisters::for_instance(instance) else {
            return None;
        };
        Some(Self {
            regs,
            scrubbing_in_progress,
            ls_mode,
            acr_bootstrapped: false,
            loaded: false,
            pending_dmactl_restore: false,
            pending_itfen_restore: None,
            alloc_count: 0,
        })
    }

    pub const fn regs(&self) -> Gp104NvdecRegisters {
        self.regs
    }
    pub const fn alloc_count(&self) -> u32 {
        self.alloc_count
    }
    pub const fn is_loaded(&self) -> bool {
        self.loaded
    }
    pub const fn is_acr_bootstrapped(&self) -> bool {
        self.acr_bootstrapped
    }
    pub const fn is_scrubbing_in_progress(&self) -> bool {
        self.scrubbing_in_progress
    }

    /// Allocates one `0xc2b0` channel object (`_nv046466rm`), rolling back `DMACTL_REQUIRE_CTX`
    /// and `ITFEN` on startup/readiness failure.
    pub fn alloc_channel<R, D, A>(
        &mut self,
        io: &mut R,
        mut delay: D,
        cfg: Gp104NvdecAllocConfig,
        mut acr_bootstrap: A,
    ) -> Result<u32, NvStatus>
    where
        R: RegisterIo,
        D: FnMut(u32),
        A: FnMut(&mut R) -> Result<(), NvStatus>,
    {
        if cfg.class_id != self.regs.class_id {
            return Err(INVALID_CLASS);
        }
        let next_count = self
            .alloc_count
            .checked_add(1)
            .ok_or(INSUFFICIENT_RESOURCES)?;
        if (self.scrubbing_in_progress || !self.loaded) && cfg.max_polls == 0 {
            return Err(INVALID_ARGUMENT);
        }

        if self.scrubbing_in_progress {
            // stock divergence SD-5158: validate scrub mailbox after halt and keep
            // `scrubbing_in_progress` latched on wait/mailbox error.
            wait_for_halt(self.regs, io, cfg.max_polls, cfg.delay_us, &mut delay)?;
            if !check_scrub_mailbox(self.regs, io)? {
                return Err(INVALID_STATE);
            }
            self.scrubbing_in_progress = false;
        }

        let mut ls_verified = false;
        if self.ls_mode && !self.acr_bootstrapped {
            acr_bootstrap(io)?;
            self.acr_bootstrapped = true;
            // stock divergence SD-5158b: verify `FALCON_SCTL.LSMODE` after ACR bootstrap.
            verify_ls_mode(self.regs, io)?;
            ls_verified = true;
        }

        if !self.loaded {
            if self.ls_mode && !ls_verified {
                // stock divergence SD-5158b: re-verify `FALCON_SCTL.LSMODE` before load.
                verify_ls_mode(self.regs, io)?;
            }
            // stock divergence SD-5158b: reject active `FALCON_DMACTL` scrubbing bits.
            let dmactl = read32_checked(io, self.regs.falcon + DMACTL)?;
            if (dmactl & FALCON_DMACTL_SCRUBBING_MASK) != 0 {
                return Err(INVALID_STATE);
            }
            let prev_itfen = interface_enable(self.regs, io, true)?;
            let restore_itfen = self.pending_itfen_restore.or_else(|| {
                let masked = prev_itfen & FALCON_ITFEN_READY_MASK;
                (masked != FALCON_ITFEN_READY_MASK).then_some(masked)
            });
            let mut dmactl_cleared = false;
            if let Err(err) =
                self.start_and_wait_ready(io, &mut delay, dmactl, cfg, &mut dmactl_cleared)
            {
                // stock divergence SD-5158c: roll back `DMACTL_REQUIRE_CTX` and `ITFEN` on start
                // failure and latch deferred restore flags if rollback fails.
                if self.pending_dmactl_restore || dmactl_cleared {
                    self.pending_dmactl_restore =
                        restore_masked(io, self.regs.falcon + DMACTL, 0, FALCON_DMACTL_REQUIRE_CTX)
                            .is_err();
                }
                if let Some(bits) = restore_itfen {
                    self.pending_itfen_restore = if restore_masked(
                        io,
                        self.regs.falcon + ITFEN,
                        FALCON_ITFEN_READY_MASK,
                        bits,
                    )
                    .is_err()
                    {
                        Some(bits)
                    } else {
                        None
                    };
                }
                return Err(err);
            }
            self.pending_dmactl_restore = false;
            self.pending_itfen_restore = None;
            self.loaded = true;
        }

        self.alloc_count = next_count;
        Ok(self.alloc_count)
    }

    fn start_and_wait_ready<R: RegisterIo, D: FnMut(u32)>(
        &self,
        io: &mut R,
        delay: &mut D,
        dmactl: u32,
        cfg: Gp104NvdecAllocConfig,
        dmactl_cleared: &mut bool,
    ) -> Result<(), NvStatus> {
        if cfg.max_polls == 0 {
            return Err(INVALID_ARGUMENT);
        }
        let base = self.regs.falcon;
        let cpuctl = read32_checked(io, base + CPUCTL)?;
        let started = (cpuctl & CPUCTL_HALTED) != 0;
        let cleared = dmactl & !FALCON_DMACTL_REQUIRE_CTX;
        if started {
            io.write32(base + FALCON_IRQMCLR, u32::MAX)?;
            io.write32(base + FALCON_MAILBOX0, 0)?;
            if cleared != dmactl {
                io.write32(base + DMACTL, cleared)?;
                *dmactl_cleared = true;
            }
            io.write32(base + FALCON_BOOTVEC, cfg.bootvec)?;
            // Stock `_nv028764rm`: use `CPUCTL_ALIAS` (`0x130`) when `CPUCTL_ALIAS_EN` (`0x40`)
            // is set (LS mode after ACR bootstrap), else `CPUCTL` (`0x100`).
            let reg = if (cpuctl & CPUCTL_ALIAS_EN) != 0 {
                CPUCTL_ALIAS
            } else {
                CPUCTL
            };
            io.write32(base + reg, CPUCTL_STARTCPU)?;
        } else if cleared != dmactl {
            io.write32(base + DMACTL, cleared)?;
            *dmactl_cleared = true;
        }

        let mut observed_running = !started;
        for iter in 0..cfg.max_polls {
            let cur = if iter == 0 && !started {
                cpuctl
            } else {
                read32_checked(io, base + CPUCTL)?
            };
            if (cur & CPUCTL_HALTED) != 0 {
                let mbox0 = read32_checked(io, base + FALCON_MAILBOX0)?;
                if mbox0 != 0 {
                    return Err(INVALID_STATE);
                }
                // Do not accept the driver's own zero MAILBOX0 write as startup confirmation
                // when `STARTCPU` has not yet cleared `CPUCTL_HALTED`; require observing the
                // Falcon running (`CPUCTL_HALTED == 0`) before treating a clean halt as ready.
                if observed_running {
                    return Ok(());
                }
            } else {
                observed_running = true;
                if read32_checked(io, base + FALCON_IDLESTATE)? == 0 {
                    return Ok(());
                }
            }
            if iter + 1 < cfg.max_polls {
                delay(cfg.delay_us);
            }
        }
        Err(TIMEOUT)
    }

    pub fn free_channel(&mut self, class_id: u32) -> Result<u32, NvStatus> {
        if class_id != self.regs.class_id {
            return Err(INVALID_CLASS);
        }
        self.alloc_count = self.alloc_count.checked_sub(1).ok_or(INVALID_STATE)?;
        Ok(self.alloc_count)
    }

    /// Unloads GP104 `NVDEC0` (`_nv046470rm` + `ITFEN` teardown). Refuses active channels
    /// (`STATE_IN_USE`). Retries any pending `DMACTL`/`ITFEN` rollback from a failed startup
    /// before reporting success. Partial-commit contract: if `interface_enable(false)` succeeds
    /// (`loaded = false`) and `acr_teardown` fails, `acr_bootstrapped` stays `true` so a
    /// retry calls only `acr_teardown` and a later `alloc_channel` re-verifies `LSMODE`.
    pub fn unload<R, T>(&mut self, io: &mut R, mut acr_teardown: T) -> Result<(), NvStatus>
    where
        R: RegisterIo,
        T: FnMut(&mut R) -> Result<(), NvStatus>,
    {
        if self.alloc_count != 0 {
            // stock divergence SD-5158d: refuse unload while `0xc2b0` channels are active.
            return Err(STATE_IN_USE);
        }
        // stock divergence SD-5158c: retry deferred `DMACTL`/`ITFEN` rollback before teardown.
        if self.pending_dmactl_restore {
            restore_masked(io, self.regs.falcon + DMACTL, 0, FALCON_DMACTL_REQUIRE_CTX)?;
            self.pending_dmactl_restore = false;
        }
        if self.loaded {
            interface_enable(self.regs, io, false)?;
            self.loaded = false;
            self.pending_itfen_restore = None;
        } else if let Some(bits) = self.pending_itfen_restore {
            restore_masked(io, self.regs.falcon + ITFEN, FALCON_ITFEN_READY_MASK, bits)?;
            self.pending_itfen_restore = None;
        }
        if self.ls_mode && self.acr_bootstrapped {
            acr_teardown(io)?;
            self.acr_bootstrapped = false;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::collections::BTreeMap;
    use std::vec::Vec;

    #[derive(Default)]
    struct MockIo {
        regs: BTreeMap<u32, u32>,
        seqs: BTreeMap<u32, Vec<u32>>,
        ops: Vec<(bool, u32, u32)>,
        feature_state_val: u32,
        feature_queries: Vec<(u32, u32)>,
        feature_records: Vec<(u32, u32, bool)>,
        fail_w: Option<u32>,
        fail_w_skip: u32,
        fail_w_status: Option<NvStatus>,
        fail_query: Option<(u32, u32)>,
    }

    impl MockIo {
        fn set(&mut self, r: u32, v: u32) {
            self.regs.insert(r, v);
        }
        fn seq(&mut self, r: u32, vals: &[u32]) {
            assert!(!vals.is_empty());
            self.seqs.insert(r, vals.to_vec());
        }
    }

    impl RegisterIo for MockIo {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            let v = match self.seqs.get_mut(&offset) {
                Some(s) if s.len() > 1 => s.remove(0),
                Some(s) => s[0],
                None => *self.regs.get(&offset).unwrap_or(&0),
            };
            self.ops.push((false, offset, v));
            Ok(v)
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            if self.fail_w == Some(offset) {
                if self.fail_w_skip > 0 {
                    self.fail_w_skip -= 1;
                } else {
                    return Err(self.fail_w_status.unwrap_or(INVALID_STATE));
                }
            }
            self.ops.push((true, offset, value));
            self.regs.insert(offset, value);
            Ok(())
        }
    }

    impl ClockGatingServices for MockIo {
        fn feature_state(&mut self, feature: u32, descriptor: u32) -> Result<u32, NvStatus> {
            self.feature_queries.push((feature, descriptor));
            if self.fail_query == Some((feature, descriptor)) {
                return Err(INVALID_STATE);
            }
            Ok(self.feature_state_val)
        }
        fn record_feature(
            &mut self,
            feature: u32,
            descriptor: u32,
            flag: bool,
        ) -> Result<(), NvStatus> {
            self.feature_records.push((feature, descriptor, flag));
            Ok(())
        }
        fn graphics_select(&mut self) -> Result<(), NvStatus> {
            Ok(())
        }
        fn graphics_write32(&mut self, _: u32, _: u32) -> Result<(), NvStatus> {
            Ok(())
        }
        fn nv042890(&mut self) -> Result<bool, NvStatus> {
            Ok(false)
        }
        fn nv042924(&mut self) -> Result<(), NvStatus> {
            Ok(())
        }
        fn nv042925(&mut self) -> Result<(), NvStatus> {
            Ok(())
        }
        fn child_slot_118(&mut self, _: bool) -> Result<(), NvStatus> {
            Ok(())
        }
        fn child_slot_178(&mut self, _: u32) -> Result<bool, NvStatus> {
            Ok(false)
        }
        fn graphics_slot_c78(&mut self) -> Result<u32, NvStatus> {
            Ok(0)
        }
        fn graphics_slot_1038(&mut self) -> Result<(), NvStatus> {
            Ok(())
        }
    }

    const fn c(class_id: u32, bootvec: u32, max_polls: u32) -> Gp104NvdecAllocConfig {
        Gp104NvdecAllocConfig {
            class_id,
            bootvec,
            max_polls,
            delay_us: 3,
        }
    }
    fn ok_a(_: &mut MockIo) -> Result<(), NvStatus> {
        Ok(())
    }
    fn no_a(_: &mut MockIo) -> Result<(), NvStatus> {
        panic!("unexpected ACR")
    }
    fn noop(_: u32) {}

    #[test]
    fn registers_ls_selection_mailbox_notifier_and_clock_gating_match_580() {
        let r = Gp104NvdecRegisters::for_instance(0).expect("inst 0");
        assert!(Gp104NvdecRegisters::for_instance(1).is_none());
        assert_eq!((r.falcon, r.base2), (0x8_4000, 0x8_4600));
        assert_eq!((r.engine_desc, r.engine_tag), (0x8f99_e100, 0x0e));
        assert_eq!((r.class_id, r.hs_bundle), (0xc2b0, 0x114_6f18));
        assert_eq!(rc_error_id(0x41), Some(0x44));
        assert_eq!(rc_error_id(0x42), None);

        // 0x2_1644 bit 0 clear -> alt (0x1147148/0x1147118); set -> primary (0x1147160/0x1147130).
        let mut io = MockIo::default();
        io.set(REG_21644, 0x0);
        let a = select_ls_records(&mut io).unwrap();
        assert_eq!(
            (a.slot_3d8, a.image_descriptor, a.layout_descriptor),
            (true, 0x0114_7148, 0x0114_7118)
        );
        io.set(REG_21644, 0x1);
        let p = select_ls_records(&mut io).unwrap();
        assert_eq!(
            (p.slot_3d8, p.image_descriptor, p.layout_descriptor),
            (false, 0x0114_7160, 0x0114_7130)
        );
        assert_eq!(p.signature_descriptor, 0x0114_75e0);
        io.set(REG_21644, 0xbadf_1201);
        assert_eq!(select_ls_records(&mut io), Err(INVALID_STATE));

        io.set(0x8_4040, SCRUB_MAILBOX_IN_PROGRESS);
        assert_eq!(check_scrub_mailbox(r, &mut io), Ok(false));
        io.set(0x8_4040, SCRUB_MAILBOX_COMPLETE);
        assert_eq!(check_scrub_mailbox(r, &mut io), Ok(true));
        for bad in [0xdead_beef, u32::MAX] {
            io.set(0x8_4040, bad);
            assert_eq!(check_scrub_mailbox(r, &mut io), Err(INVALID_STATE));
        }

        let cg_in = ClockGatingInputs {
            gpu_22c8: None,
            gpu_6d41: false,
        };
        let writes = |io: &MockIo| -> Vec<(u32, u32)> {
            io.ops.iter().filter(|o| o.0).map(|o| (o.1, o.2)).collect()
        };
        let (blcg_en, slcg_en) = (
            [(0x8_5320, 0x42)],
            [
                (0x8_4134, 0x2_0008),
                (0x8_5324, 0),
                (0x8_5328, 0x3fff),
                (0x8_532c, 0x80_0000),
                (0x8_5330, 0xffff_000e),
                (0x8_4674, 0),
            ],
        );
        let desc = 0x8f99_e100;
        let (f_blcg, f_slcg) = (clock_gating::FEATURE_BLCG, clock_gating::FEATURE_SLCG);

        let mut cg = MockIo::default();
        load_clock_gating(&mut cg, cg_in).unwrap();
        assert_eq!(
            writes(&cg),
            [blcg_en.as_slice(), slcg_en.as_slice()].concat()
        );
        assert_eq!(cg.feature_queries, [(f_blcg, desc), (f_slcg, desc)]);
        assert_eq!(
            cg.feature_records,
            [(f_blcg, desc, true), (f_slcg, desc, true)]
        );

        let mut cg_dis = MockIo {
            feature_state_val: 1,
            ..MockIo::default()
        };
        load_clock_gating(&mut cg_dis, cg_in).unwrap();
        assert_eq!(
            writes(&cg_dis),
            [
                (0x8_5320, 0),
                (0x8_4134, 0x3_fffe),
                (0x8_5324, 2),
                (0x8_5328, u32::MAX),
                (0x8_532c, u32::MAX),
                (0x8_5330, u32::MAX),
                (0x8_4674, 0xf),
            ]
        );
        assert_eq!(cg_dis.feature_records, [(f_blcg, desc, false)]);

        let suppressed = |byte_183, byte_184| ClockGatingInputs {
            gpu_22c8: Some(clock_gating::Object22c8 {
                ptr_11c0: false,
                byte_269: false,
                byte_280: false,
                child_11d8: Some(clock_gating::Child11d8 {
                    byte_183,
                    byte_184,
                    byte_189: false,
                    byte_18b: false,
                }),
            }),
            gpu_6d41: false,
        };
        let mut cg_no_blcg = MockIo::default();
        load_clock_gating(&mut cg_no_blcg, suppressed(true, false)).unwrap();
        assert_eq!(writes(&cg_no_blcg), slcg_en);
        assert_eq!(cg_no_blcg.feature_queries, [(f_slcg, desc)]);
        assert_eq!(cg_no_blcg.feature_records, [(f_slcg, desc, true)]);

        let mut cg_no_slcg = MockIo::default();
        load_clock_gating(&mut cg_no_slcg, suppressed(false, true)).unwrap();
        assert_eq!(writes(&cg_no_slcg), blcg_en);
        assert_eq!(cg_no_slcg.feature_queries, [(f_blcg, desc)]);
        assert_eq!(cg_no_slcg.feature_records, [(f_blcg, desc, true)]);

        // BLCG write error still runs SLCG (matching stock _nv046984rm), then fails closed.
        let mut cg_err = MockIo {
            fail_w: Some(0x8_5320),
            ..MockIo::default()
        };
        assert_eq!(load_clock_gating(&mut cg_err, cg_in), Err(INVALID_STATE));
        assert_eq!(writes(&cg_err), slcg_en);
        assert_eq!(cg_err.feature_queries, [(f_blcg, desc), (f_slcg, desc)]);
        assert_eq!(
            cg_err.feature_records,
            [(f_blcg, desc, true), (f_slcg, desc, true)]
        );

        let mut cg_slcg_err = MockIo {
            fail_w: Some(0x8_4134),
            ..MockIo::default()
        };
        assert_eq!(
            load_clock_gating(&mut cg_slcg_err, cg_in),
            Err(INVALID_STATE)
        );
        assert_eq!(writes(&cg_slcg_err), blcg_en);
        assert_eq!(
            cg_slcg_err.feature_queries,
            [(f_blcg, desc), (f_slcg, desc)]
        );

        let mut cg_both_err = MockIo {
            fail_query: Some((f_blcg, desc)),
            fail_w: Some(0x8_4134),
            fail_w_status: Some(crate::rmapi::status::NOT_SUPPORTED),
            ..MockIo::default()
        };
        assert_eq!(
            load_clock_gating(&mut cg_both_err, cg_in),
            Err(INVALID_STATE)
        );
        assert!(writes(&cg_both_err).is_empty());
        assert_eq!(
            cg_both_err.feature_queries,
            [(f_blcg, desc), (f_slcg, desc)]
        );
    }

    #[test]
    fn wait_idle_irq_pending_and_service_interrupt_match_580() {
        let r = Gp104NvdecRegisters::for_instance(0).unwrap();

        // wait_idle: rejects 0 polls, delays between busy reads, times out, fails on PRI/bus-loss.
        let (mut idle_io, mut ds) = (MockIo::default(), Vec::new());
        assert_eq!(
            wait_idle(r, &mut idle_io, 0, 7, |u| ds.push(u)),
            Err(INVALID_ARGUMENT)
        );
        assert!(idle_io.ops.is_empty());
        idle_io.seq(0x8_404c, &[1, 1, 0]);
        assert_eq!(wait_idle(r, &mut idle_io, 4, 7, |u| ds.push(u)), Ok(0));
        assert_eq!(ds, [7, 7]);
        ds.clear();
        idle_io.seq(0x8_404c, &[2]);
        assert_eq!(
            wait_idle(r, &mut idle_io, 2, 7, |u| ds.push(u)),
            Err(TIMEOUT)
        );
        assert_eq!(ds, [7]);
        for bad in [0xbadf_5040, u32::MAX] {
            idle_io.seq(0x8_404c, &[bad]);
            assert_eq!(wait_idle(r, &mut idle_io, 2, 7, noop), Err(INVALID_STATE));
        }

        // is_interrupt_pending (`_nv028543rm`): (IRQSTAT & IRQMASK) != 0 + PRI fault guards.
        let mut p_io = MockIo::default();
        p_io.set(0x8_4008, FALCON_IRQ_SWGEN1);
        p_io.set(0x8_4018, FALCON_IRQ_SWGEN1);
        assert_eq!(is_interrupt_pending(r, &mut p_io), Ok(true));
        p_io.set(0x8_4018, FALCON_IRQ_HALT);
        assert_eq!(is_interrupt_pending(r, &mut p_io), Ok(false));
        p_io.set(0x8_4018, 0xbadf_0000);
        assert_eq!(is_interrupt_pending(r, &mut p_io), Err(INVALID_STATE));
        p_io.set(0x8_4008, u32::MAX);
        p_io.set(0x8_4018, FALCON_IRQ_HALT);
        assert_eq!(is_interrupt_pending(r, &mut p_io), Err(INVALID_STATE));

        // service_interrupt rejects unknown mc_engine_idx before any BAR0 access.
        let mut wrong_io = MockIo::default();
        let err = service_interrupt(r, &mut wrong_io, 0x42).unwrap_err();
        assert_eq!(err.status, INVALID_ARGUMENT);
        assert_eq!(err.partial.acked, 0);
        assert!(wrong_io.ops.is_empty());

        // Non-host bits filtered out by IRQDEST are not cleared.
        let mut filt_io = MockIo::default();
        filt_io.set(0x8_4008, FALCON_IRQ_HALT | FALCON_IRQ_SWGEN1 | 0x01);
        filt_io.set(0x8_4018, FALCON_IRQ_HALT | FALCON_IRQ_SWGEN1);
        filt_io.set(0x8_401c, 0x01);
        assert_eq!(
            service_interrupt(r, &mut filt_io, GP104_NVDEC_MC_ENGINE_IDX).unwrap(),
            NvdecInterruptOutcome {
                initial_pending: 0,
                acked: 0,
                rc_error_id: None,
                swgen0: false,
                swgen1: false,
                remaining_pending: Some(0),
            }
        );
        assert!(!filt_io.ops.iter().any(|&(w, _, _)| w));
        assert_eq!(filt_io.ops.len(), 3);

        // SWGEN0/1 clear without setting error ID; IRQDEST-masked EXTERR is left set.
        let mut sw_io = MockIo::default();
        sw_io.seq(
            0x8_4008,
            &[
                FALCON_IRQ_SWGEN0 | FALCON_IRQ_SWGEN1 | FALCON_IRQ_EXTERR,
                FALCON_IRQ_EXTERR,
            ],
        );
        sw_io.set(
            0x8_4018,
            FALCON_IRQ_SWGEN0 | FALCON_IRQ_SWGEN1 | FALCON_IRQ_EXTERR,
        );
        sw_io.set(0x8_401c, FALCON_IRQ_SWGEN0 | FALCON_IRQ_SWGEN1);
        let sw = service_interrupt(r, &mut sw_io, GP104_NVDEC_MC_ENGINE_IDX).unwrap();
        assert_eq!(
            sw,
            NvdecInterruptOutcome {
                initial_pending: FALCON_IRQ_SWGEN0 | FALCON_IRQ_SWGEN1,
                acked: FALCON_IRQ_SWGEN0 | FALCON_IRQ_SWGEN1,
                rc_error_id: None,
                swgen0: true,
                swgen1: true,
                remaining_pending: Some(0),
            }
        );
        assert!(sw_io
            .ops
            .contains(&(true, 0x8_4004, FALCON_IRQ_SWGEN0 | FALCON_IRQ_SWGEN1)));

        // HALT / EXTERR report ROBUST_CHANNEL_NVDEC0_ERROR (0x44); non-zero remaining_pending surfaced.
        let mut err_io = MockIo::default();
        err_io.seq(
            0x8_4008,
            &[FALCON_IRQ_HALT | FALCON_IRQ_EXTERR, FALCON_IRQ_SWGEN0],
        );
        err_io.set(0x8_4018, FALCON_IRQ_ERROR_MASK | FALCON_IRQ_SWGEN0);
        err_io.set(0x8_401c, FALCON_IRQ_ERROR_MASK | FALCON_IRQ_SWGEN0);
        let out = service_interrupt(r, &mut err_io, GP104_NVDEC_MC_ENGINE_IDX).unwrap();
        assert_eq!(
            out,
            NvdecInterruptOutcome {
                initial_pending: FALCON_IRQ_ERROR_MASK,
                acked: FALCON_IRQ_ERROR_MASK,
                rc_error_id: Some(GP104_NVDEC_RC_ERROR_ID),
                swgen0: false,
                swgen1: false,
                remaining_pending: Some(FALCON_IRQ_SWGEN0),
            }
        );
        assert!(err_io
            .ops
            .contains(&(true, 0x8_4004, FALCON_IRQ_ERROR_MASK)));

        // Pre-write PRI fault on IRQSTAT, IRQMASK, or IRQDEST leaves IRQSCLR untouched.
        for (stat, mask, dest) in [
            (u32::MAX, u32::MAX, u32::MAX),
            (FALCON_IRQ_HALT, 0xbadf_5000, FALCON_IRQ_HALT),
            (FALCON_IRQ_HALT, FALCON_IRQ_HALT, u32::MAX),
        ] {
            let mut pre_fault = MockIo::default();
            pre_fault.set(0x8_4008, stat);
            pre_fault.set(0x8_4018, mask);
            pre_fault.set(0x8_401c, dest);
            let pre = service_interrupt(r, &mut pre_fault, GP104_NVDEC_MC_ENGINE_IDX).unwrap_err();
            assert_eq!(pre.status, INVALID_STATE);
            assert_eq!(pre.partial.acked, 0);
            assert!(!pre_fault.ops.iter().any(|&(w, _, _)| w));
        }

        // Write error on IRQSCLR preserves initial_pending without claiming acked/rc_error_id.
        let mut wr_fault = MockIo {
            fail_w: Some(0x8_4004),
            ..MockIo::default()
        };
        wr_fault.set(0x8_4008, FALCON_IRQ_HALT);
        wr_fault.set(0x8_4018, FALCON_IRQ_HALT);
        wr_fault.set(0x8_401c, FALCON_IRQ_HALT);
        let wr_err = service_interrupt(r, &mut wr_fault, GP104_NVDEC_MC_ENGINE_IDX).unwrap_err();
        assert_eq!(wr_err.status, INVALID_STATE);
        assert_eq!(wr_err.partial.initial_pending, FALCON_IRQ_HALT);
        assert_eq!(wr_err.partial.acked, 0);
        assert_eq!(wr_err.partial.rc_error_id, None);
        assert_eq!(wr_err.partial.remaining_pending, None);

        let mut mid_fault = MockIo::default();
        mid_fault.seq(0x8_4008, &[FALCON_IRQ_HALT, 0xbadf_5000]);
        mid_fault.set(0x8_4018, FALCON_IRQ_HALT);
        mid_fault.set(0x8_401c, FALCON_IRQ_HALT);
        let mid = service_interrupt(r, &mut mid_fault, GP104_NVDEC_MC_ENGINE_IDX).unwrap_err();
        assert_eq!(mid.status, INVALID_STATE);
        assert_eq!(mid.partial.acked, FALCON_IRQ_HALT);
        assert_eq!(mid.partial.rc_error_id, Some(GP104_NVDEC_RC_ERROR_ID));
        assert_eq!(mid.partial.remaining_pending, None);
    }

    #[test]
    fn wait_for_halt_and_interface_enable_cover_polling_noop_and_pri_faults() {
        let r = Gp104NvdecRegisters::for_instance(0).unwrap();
        let (mut io, mut ds) = (MockIo::default(), Vec::new());
        let bad = wait_for_halt(r, &mut io, 0, 5, |u| ds.push(u));
        assert_eq!(bad, Err(INVALID_ARGUMENT));
        assert!(io.ops.is_empty());

        io.seq(0x8_4100, &[0x0, 0x2, CPUCTL_HALTED]);
        let ok = wait_for_halt(r, &mut io, 4, 10, |u| ds.push(u));
        assert_eq!((ok, ds.as_slice()), (Ok(CPUCTL_HALTED), &[10, 10][..]));

        ds.clear();
        io.seq(0x8_4100, &[0x0, 0x0]);
        let to = wait_for_halt(r, &mut io, 2, 7, |u| ds.push(u));
        assert_eq!((to, ds.as_slice()), (Err(TIMEOUT), &[7][..]));

        io.seq(0x8_4100, &[0xbadf_5040]);
        assert_eq!(wait_for_halt(r, &mut io, 3, 7, noop), Err(INVALID_STATE));

        let mut itf = MockIo::default();
        itf.set(0x8_4048, 0x10);
        assert_eq!(interface_enable(r, &mut itf, true), Ok(0x10));
        assert_eq!(interface_enable(r, &mut itf, true), Ok(0x13));
        assert_eq!(itf.ops.iter().filter(|o| o.0).count(), 1);
        assert_eq!(interface_enable(r, &mut itf, false), Ok(0x13));
        assert_eq!(itf.regs.get(&0x8_4048), Some(&0x10));
    }

    #[test]
    fn engine_ls_alias_start_non_ls_and_already_running_lifecycles() {
        assert!(Gp104NvdecEngine::new(1, true, false).is_none());
        let mut eng = Gp104NvdecEngine::new(0, true, true).unwrap();
        let mut io = MockIo::default();
        io.seq(
            0x8_4100,
            &[0x0, CPUCTL_HALTED, CPUCTL_HALTED | CPUCTL_ALIAS_EN, 0x0],
        );
        io.set(0x8_4040, SCRUB_MAILBOX_COMPLETE);
        io.set(0x8_410c, FALCON_DMACTL_REQUIRE_CTX);
        io.set(0x8_4048, 0x10);

        let (mut acr, mut ds) = (0u32, Vec::new());
        let r1 = eng.alloc_channel(
            &mut io,
            |u| ds.push(u),
            c(0xc2b0, 0x200, 4),
            |m| {
                acr += 1;
                m.set(0x8_4240, FALCON_SCTL_LSMODE);
                Ok(())
            },
        );
        assert_eq!((r1, acr, ds.as_slice()), (Ok(1), 1, &[3][..]));
        assert_eq!(io.ops.iter().filter(|o| !o.0 && o.1 == 0x8_4240).count(), 1);
        assert_eq!(io.regs.get(&0x8_4130), Some(&CPUCTL_STARTCPU));
        assert!(!io.ops.iter().any(|o| o.0 && o.1 == 0x8_4100));

        let n0 = io.ops.len();
        let r2 = eng.alloc_channel(&mut io, noop, c(0xc2b0, 0, 0), no_a);
        assert_eq!((r2, eng.unload(&mut io, no_a)), (Ok(2), Err(STATE_IN_USE)));
        assert_eq!(io.ops.len(), n0);
        assert_eq!(eng.free_channel(0xc1b0), Err(INVALID_CLASS));
        assert_eq!(eng.free_channel(0xc2b0), Ok(1));
        assert_eq!(eng.free_channel(0xc2b0), Ok(0));
        assert_eq!(eng.free_channel(0xc2b0), Err(INVALID_STATE));

        // Partial-commit unload: ITFEN cleared; ACR teardown fails then succeeds on retry.
        let mut td = 0u32;
        let u1 = eng.unload(&mut io, |_| {
            td += 1;
            Err(INVALID_STATE)
        });
        assert_eq!(u1, Err(INVALID_STATE));
        assert!(!eng.is_loaded() && eng.is_acr_bootstrapped());
        assert_eq!(io.regs.get(&0x8_4048), Some(&0x10));
        eng.unload(&mut io, |_| {
            td += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!((td, eng.is_acr_bootstrapped()), (2, false));

        // Non-LS skips ACR/SCTL, writes CPUCTL (0x100) when ALIAS_EN=0, accepts clean MBOX0=0
        // halt only after observing the Falcon leave HALTED (`observed_running`).
        let (mut nl, mut m_nl) = (
            Gp104NvdecEngine::new(0, false, false).unwrap(),
            MockIo::default(),
        );
        m_nl.seq(0x8_4100, &[CPUCTL_HALTED, 0x0, CPUCTL_HALTED]);
        m_nl.set(0x8_404c, 0x1);
        assert_eq!(
            nl.alloc_channel(&mut m_nl, noop, c(0xc2b0, 0x100, 3), no_a),
            Ok(1)
        );
        assert!(!m_nl.ops.iter().any(|o| o.1 == 0x8_4240));
        assert_eq!(m_nl.regs.get(&0x8_4100), Some(&CPUCTL_STARTCPU));
        assert_eq!(nl.free_channel(0xc2b0), Ok(0));
        nl.unload(&mut m_nl, no_a).unwrap();

        // Delayed STARTCPU: still HALTED on poll 0 (with MBOX0=0), then starts and idles on poll 1.
        let (mut dl, mut m_dl, mut dl_ds) = (
            Gp104NvdecEngine::new(0, false, false).unwrap(),
            MockIo::default(),
            Vec::new(),
        );
        m_dl.seq(0x8_4100, &[CPUCTL_HALTED, CPUCTL_HALTED, 0x0]);
        assert_eq!(
            dl.alloc_channel(&mut m_dl, |u| dl_ds.push(u), c(0xc2b0, 0x100, 3), no_a),
            Ok(1)
        );
        assert_eq!(dl_ds.as_slice(), &[3][..]);

        // Already-running Falcon polls IDLESTATE without touching start regs or iter-0 CPUCTL.
        let mut run = Gp104NvdecEngine::new(0, false, false).unwrap();
        let (mut m_r, mut r_ds) = (MockIo::default(), Vec::new());
        m_r.seq(0x8_404c, &[0x1, 0x0]);
        let rr = run.alloc_channel(&mut m_r, |u| r_ds.push(u), c(0xc2b0, 0, 3), ok_a);
        assert_eq!((rr, r_ds.as_slice()), (Ok(1), &[3][..]));
        assert_eq!(
            m_r.ops.iter().filter(|o| !o.0 && o.1 == 0x8_4100).count(),
            2
        );
        let touched_start = m_r.ops.iter().any(|o| {
            o.0 && matches!(
                o.1,
                0x8_4014 | 0x8_4040 | 0x8_410c | 0x8_4104 | 0x8_4100 | 0x8_4130
            )
        });
        assert!(!touched_start);
    }

    #[test]
    fn engine_error_paths_preserve_state_and_roll_back_dmactl_and_itfen() {
        let mut eng = Gp104NvdecEngine::new(0, true, true).unwrap();
        let mut io = MockIo::default();
        let bad_cls = eng.alloc_channel(&mut io, noop, c(0xc1b0, 0, 4), no_a);
        let bad_pol = eng.alloc_channel(&mut io, noop, c(0xc2b0, 0, 0), no_a);
        let mut full = Gp104NvdecEngine::new(0, true, false).unwrap();
        full.alloc_count = u32::MAX;
        let ovf = full.alloc_channel(&mut io, noop, c(0xc2b0, 0, 2), no_a);
        assert_eq!(bad_cls, Err(INVALID_CLASS));
        assert_eq!(bad_pol, Err(INVALID_ARGUMENT));
        assert_eq!(ovf, Err(INSUFFICIENT_RESOURCES));
        assert!(io.ops.is_empty());

        io.seq(0x8_4100, &[0x0, 0x0]);
        let st = eng.alloc_channel(&mut io, noop, c(0xc2b0, 0, 2), no_a);
        assert_eq!(st, Err(TIMEOUT));
        assert!(eng.is_scrubbing_in_progress() && !eng.is_acr_bootstrapped());

        io.seq(0x8_4100, &[CPUCTL_HALTED]);
        io.set(0x8_4040, SCRUB_MAILBOX_IN_PROGRESS);
        assert_eq!(
            eng.alloc_channel(&mut io, noop, c(0xc2b0, 0, 2), no_a),
            Err(INVALID_STATE)
        );
        assert!(eng.is_scrubbing_in_progress() && !eng.is_acr_bootstrapped());

        io.set(0x8_4040, 0xdead_beef);
        assert_eq!(
            eng.alloc_channel(&mut io, noop, c(0xc2b0, 0, 2), no_a),
            Err(INVALID_STATE)
        );
        assert!(eng.is_scrubbing_in_progress() && !eng.is_acr_bootstrapped());

        io.set(0x8_4040, SCRUB_MAILBOX_COMPLETE);
        let no_ls = eng.alloc_channel(&mut io, noop, c(0xc2b0, 0, 2), ok_a);
        assert_eq!(no_ls, Err(INVALID_STATE));
        assert!(!eng.is_scrubbing_in_progress() && eng.is_acr_bootstrapped());
        assert_eq!(
            eng.alloc_channel(&mut io, noop, c(0xc2b0, 0, 2), no_a),
            Err(INVALID_STATE)
        );
        let mut td_no_ls = 0u32;
        eng.unload(&mut io, |_| {
            td_no_ls += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!((td_no_ls, eng.is_acr_bootstrapped()), (1, false));

        for bit in [0x2, 0x4] {
            let mut ms = MockIo::default();
            ms.set(0x8_4240, FALCON_SCTL_LSMODE);
            ms.set(0x8_410c, bit);
            let mut es = Gp104NvdecEngine::new(0, true, false).unwrap();
            let res = es.alloc_channel(&mut ms, noop, c(0xc2b0, 0, 2), ok_a);
            assert_eq!(res, Err(INVALID_STATE));
            assert!(!ms.ops.iter().any(|o| o.0 && o.1 == 0x8_4048));
        }

        // Nonzero MAILBOX0 halt, permanently halted (never starts), idle timeout, and BOOTVEC
        // write error all fail closed and roll back DMACTL + ITFEN.
        for (mode, exp) in [
            (0u8, INVALID_STATE),
            (1, TIMEOUT),
            (2, INVALID_STATE),
            (3, TIMEOUT),
        ] {
            let mut e = Gp104NvdecEngine::new(0, true, false).unwrap();
            let (mut m, mut ds) = (MockIo::default(), Vec::new());
            m.set(0x8_4240, FALCON_SCTL_LSMODE);
            m.set(0x8_410c, FALCON_DMACTL_REQUIRE_CTX | 0x10);
            m.set(0x8_4048, 0x20);
            match mode {
                0 => {
                    m.seq(0x8_4100, &[CPUCTL_HALTED, CPUCTL_HALTED]);
                    m.seq(0x8_4040, &[0xdead_0001]);
                }
                1 => {
                    m.seq(0x8_4100, &[CPUCTL_HALTED, 0x0, 0x0]);
                    m.set(0x8_404c, 0x1);
                }
                2 => {
                    m.set(0x8_4100, CPUCTL_HALTED);
                    m.fail_w = Some(0x8_4104);
                }
                _ => {
                    // Falcon never leaves HALTED after STARTCPU; driver's own zero MAILBOX0 write
                    // must NOT satisfy readiness.
                    m.seq(0x8_4100, &[CPUCTL_HALTED, CPUCTL_HALTED, CPUCTL_HALTED]);
                }
            }
            let res = e.alloc_channel(&mut m, |u| ds.push(u), c(0xc2b0, 0x40, 2), ok_a);
            assert_eq!(res, Err(exp));
            assert!(!e.is_loaded() && e.alloc_count() == 0);
            assert_eq!(
                m.regs.get(&0x8_410c),
                Some(&(FALCON_DMACTL_REQUIRE_CTX | 0x10))
            );
            assert_eq!(m.regs.get(&0x8_4048), Some(&0x20));
            if mode == 3 {
                assert_eq!(ds, [3]);
            }
            if mode == 1 {
                assert_eq!(ds, [3]);
                // Retry after STARTCPU timeout while Falcon is still running: must clear
                // REQUIRE_CTX and re-enable ITFEN without re-running ACR or STARTCPU.
                m.set(0x8_404c, 0x0);
                let ops_before_retry = m.ops.len();
                assert_eq!(
                    e.alloc_channel(&mut m, noop, c(0xc2b0, 0x40, 2), no_a),
                    Ok(1)
                );
                assert!(e.is_loaded() && e.alloc_count() == 1);
                assert_eq!(m.regs.get(&0x8_410c), Some(&0x10));
                assert_eq!(
                    m.regs.get(&0x8_4048),
                    Some(&(0x20 | FALCON_ITFEN_READY_MASK))
                );
                assert!(!m.ops[ops_before_retry..]
                    .iter()
                    .any(|o| o.0 && matches!(o.1, 0x8_4100 | 0x8_4130)));
            }
        }

        let (mut eu, mut mu) = (
            Gp104NvdecEngine::new(0, true, false).unwrap(),
            MockIo::default(),
        );
        mu.set(0x8_4240, FALCON_SCTL_LSMODE);
        assert_eq!(
            eu.alloc_channel(&mut mu, noop, c(0xc2b0, 0, 2), ok_a),
            Ok(1)
        );
        assert_eq!(eu.free_channel(0xc2b0), Ok(0));
        mu.fail_w = Some(0x8_4048);
        assert_eq!(eu.unload(&mut mu, no_a), Err(INVALID_STATE));
        assert!(eu.is_loaded() && eu.is_acr_bootstrapped());

        // Failed ITFEN rollback on startup timeout stays pending until unload retries it.
        let mut ef_itf = Gp104NvdecEngine::new(0, false, false).unwrap();
        let mut mf_itf = MockIo::default();
        mf_itf.set(0x8_4048, 0x20);
        mf_itf.set(0x8_410c, FALCON_DMACTL_REQUIRE_CTX);
        mf_itf.set(0x8_404c, 0x1);
        mf_itf.fail_w = Some(0x8_4048);
        mf_itf.fail_w_skip = 1;
        assert_eq!(
            ef_itf.alloc_channel(&mut mf_itf, noop, c(0xc2b0, 0, 1), no_a),
            Err(TIMEOUT)
        );
        assert!(!ef_itf.is_loaded());
        assert_eq!(mf_itf.regs.get(&0x8_410c), Some(&FALCON_DMACTL_REQUIRE_CTX));
        assert_eq!(
            mf_itf.regs.get(&0x8_4048),
            Some(&(0x20 | FALCON_ITFEN_READY_MASK))
        );
        assert_eq!(ef_itf.unload(&mut mf_itf, no_a), Err(INVALID_STATE));
        mf_itf.fail_w = None;
        ef_itf.unload(&mut mf_itf, no_a).unwrap();
        assert_eq!(mf_itf.regs.get(&0x8_4048), Some(&0x20));

        // Failed DMACTL rollback on startup timeout stays pending until unload retries it.
        let mut ef_dma = Gp104NvdecEngine::new(0, false, false).unwrap();
        let mut mf_dma = MockIo::default();
        mf_dma.set(0x8_4048, 0x20);
        mf_dma.set(0x8_410c, FALCON_DMACTL_REQUIRE_CTX | 0x10);
        mf_dma.set(0x8_404c, 0x1);
        mf_dma.fail_w = Some(0x8_410c);
        mf_dma.fail_w_skip = 1;
        assert_eq!(
            ef_dma.alloc_channel(&mut mf_dma, noop, c(0xc2b0, 0, 1), no_a),
            Err(TIMEOUT)
        );
        assert!(!ef_dma.is_loaded());
        assert_eq!(mf_dma.regs.get(&0x8_4048), Some(&0x20));
        assert_eq!(mf_dma.regs.get(&0x8_410c), Some(&0x10));
        assert_eq!(ef_dma.unload(&mut mf_dma, no_a), Err(INVALID_STATE));
        mf_dma.fail_w = None;
        ef_dma.unload(&mut mf_dma, no_a).unwrap();
        assert_eq!(
            mf_dma.regs.get(&0x8_410c),
            Some(&(FALCON_DMACTL_REQUIRE_CTX | 0x10))
        );
    }
}
