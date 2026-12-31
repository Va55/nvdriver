// SPDX-License-Identifier: MIT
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
//! - `_nv046983rm`: `MC_ENGINE_IDX_NVDEC` (`0x41`) -> notifier `0x44`; `_nv046984rm`: BLCG+SLCG.
//! - `_nv046466rm`/`_nv046472rm`/`_nv046474rm`/`_nv046470rm`: channel alloc/free/count/unload.
//!   Fail-closed hardening vs stock (stock divergences `SD-5158`, `SD-5158b`, `SD-5158c`, `SD-5158d`
//!   in `docs/STOCK_DIVERGENCES.md`): `alloc_channel` validates `FALCON_MAILBOX0` ==
//!   `SCRUB_MAILBOX_COMPLETE` after `wait_for_halt` and propagates scrub-wait/mailbox errors
//!   (retaining `scrubbing_in_progress`, `SD-5158`), verifies `LSMODE`/`DMACTL` (`SD-5158b`), and
//!   rolls back `ITFEN` + `DMACTL` on start failure (retaining any failed rollback for `unload`
//!   retry, `SD-5158c`); `unload` refuses active channels (`STATE_IN_USE`, `SD-5158d`), retries
//!   pending rollback (`SD-5158c`), and clears `ITFEN`.

use super::bar0_poll::{read32_checked, Wait, WaitError};
use super::clock_gating::{self, Inputs as ClockGatingInputs, Services as ClockGatingServices};
use super::nvdec_hs_inputs::{GP104_BUNDLE_260, GP104_NVDEC_BASE, GP104_NVDEC_BASE2};
use super::nvdec_hs_run::{
    CPUCTL, CPUCTL_ALIAS, CPUCTL_ALIAS_EN, CPUCTL_HALTED, CPUCTL_STARTCPU, DMACTL, ITFEN,
    NVDEC_ENGINE, NVDEC_TABLE, REG_21644,
};
use super::registers::RegisterIo;
use super::video_falcon::{
    FALCON_BOOTVEC, FALCON_IDLESTATE, FALCON_IRQMCLR, FALCON_MAILBOX0, FALCON_SCTL,
    FALCON_SCTL_LSMODE,
};
use crate::rmapi::status::{
    INSUFFICIENT_RESOURCES, INVALID_ARGUMENT, INVALID_CLASS, INVALID_STATE, STATE_IN_USE, TIMEOUT,
};
use nv_rs_abi::NvStatus;

pub const GP104_NVDEC_CLASS: u32 = 0xc2b0;
pub const FALCON_ITFEN_READY_MASK: u32 = 0x03;
pub const FALCON_DMACTL_SCRUBBING_MASK: u32 = 0x06;
pub const FALCON_DMACTL_REQUIRE_CTX: u32 = 0x01;
pub const GP104_NVDEC_ENGINE_TAG: u32 = 0x0e;
pub const GP104_NVDEC_MC_ENGINE_IDX: u16 = 0x41;
pub const GP104_NVDEC_NOTIFIER_IDX: u32 = 0x44;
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

/// Polls `FALCON_CPUCTL` (`0x8_4100`) until `HALTED` (bit 4) is set (`_nv028782rm`).
pub fn wait_for_halt<R: RegisterIo, D: FnMut(u32)>(
    regs: Gp104NvdecRegisters,
    io: &mut R,
    max_polls: u32,
    delay_us: u32,
    mut delay: D,
) -> Result<u32, NvStatus> {
    let reg = regs.falcon + CPUCTL;
    Wait {
        tries: max_polls,
        step_us: delay_us,
    }
    .until(
        io,
        |io| Ok(read32_checked(io, reg)?),
        |_, us| delay(us),
        |w| (w & CPUCTL_HALTED) != 0,
    )
    .map_err(|error| match error {
        WaitError::Status(status) => status,
        WaitError::TimeOver(_) => TIMEOUT,
        WaitError::ReadFailed(_) | WaitError::GpuGone => INVALID_STATE,
    })
}

/// Maps `MC_ENGINE_IDX_NVDEC` (`0x41`) to `NV2080_NOTIFIERS_NVDEC0` (`0x44`) (`_nv046983rm`).
pub const fn notification_index(mc_engine_idx: u16) -> Option<u32> {
    if mc_engine_idx == GP104_NVDEC_MC_ENGINE_IDX {
        Some(GP104_NVDEC_NOTIFIER_IDX)
    } else {
        None
    }
}

/// Loads BLCG then SLCG for GP104 `NVDEC0` (`0x8_4000`, `_nv046984rm`).
pub fn load_clock_gating<S: ClockGatingServices>(
    services: &mut S,
    inputs: ClockGatingInputs,
) -> Result<(), NvStatus> {
    clock_gating::load_blcg(services, inputs, NVDEC_TABLE)?;
    clock_gating::load_slcg(services, inputs, NVDEC_TABLE)
}

/// Enables/disables `FALCON_ITFEN` (`CTXEN | MTHDEN`), suppressing no-op writes.
pub fn interface_enable<R: RegisterIo>(
    regs: Gp104NvdecRegisters,
    io: &mut R,
    enable: bool,
) -> Result<u32, NvStatus> {
    let reg = regs.falcon + ITFEN;
    let prev = read32_checked(io, reg)?;
    let set = if enable { FALCON_ITFEN_READY_MASK } else { 0 };
    write_masked(io, reg, prev, FALCON_ITFEN_READY_MASK, set)?;
    Ok(prev)
}

fn verify_ls_mode<R: RegisterIo>(regs: Gp104NvdecRegisters, io: &mut R) -> Result<(), NvStatus> {
    if (read32_checked(io, regs.falcon + FALCON_SCTL)? & FALCON_SCTL_LSMODE) == 0 {
        return Err(INVALID_STATE);
    }
    Ok(())
}

/// Writes `(cur & !clear) | set` to `reg` only when it differs from `cur`.
fn write_masked<R: RegisterIo>(
    io: &mut R,
    reg: u32,
    cur: u32,
    clear: u32,
    set: u32,
) -> Result<(), NvStatus> {
    let next = (cur & !clear) | set;
    if next != cur {
        io.write32(reg, next)?;
    }
    Ok(())
}

fn restore_masked<R: RegisterIo>(
    io: &mut R,
    reg: u32,
    clear: u32,
    set: u32,
) -> Result<(), NvStatus> {
    let cur = read32_checked(io, reg)?;
    write_masked(io, reg, cur, clear, set)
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
        fail_w: Option<u32>,
        fail_w_skip: u32,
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
                    return Err(INVALID_STATE);
                }
            }
            self.ops.push((true, offset, value));
            self.regs.insert(offset, value);
            Ok(())
        }
    }

    impl ClockGatingServices for MockIo {
        fn feature_state(&mut self, _: u32, _: u32) -> Result<u32, NvStatus> {
            Ok(0)
        }
        fn record_feature(&mut self, _: u32, _: u32, _: bool) -> Result<(), NvStatus> {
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
        assert_eq!(notification_index(0x41), Some(0x44));
        assert_eq!(notification_index(0x42), None);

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
        let mut cg = MockIo::default();
        load_clock_gating(&mut cg, cg_in).unwrap();
        let w: Vec<u32> = cg.ops.iter().filter(|o| o.0).map(|o| o.1).collect();
        assert_eq!(w.first(), Some(&0x8_5320));
        assert!(w.iter().skip(1).any(|&addr| addr == 0x8_4134));
        let mut cg_err = MockIo {
            fail_w: Some(0x8_5320),
            ..MockIo::default()
        };
        assert_eq!(load_clock_gating(&mut cg_err, cg_in), Err(INVALID_STATE));
        assert!(!cg_err.ops.iter().any(|o| o.0));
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
