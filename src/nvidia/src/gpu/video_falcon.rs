//! Runtime Video & Security Engine Falcon Boot (`NVDEC`, `NVENC0..2`, `SEC2` `0xb6b9`).
//!
//! Boots Light-Secure (LS) Falcon microcode for GV100–Blackwell video/security engines
//! on runlists `1..=5` after ACR WPR authentication, enabling hardware video decode/encode
//! (`NVDEC` `0xc3b0`, `NVENC` `0xc3b7`) and `SEC2` (`0xb6b9`) channel execution.

use super::bar0_poll::{is_bus_loss_word, is_pri_error_word, poll_register, read32_checked};
use crate::gpu::registers::RegisterIo;
use nv_rs_abi::NvStatus;

// GV100 Falcon register offsets relative to engine base.
/// Falcon interrupt clear, status, mask, and host-destination offsets (`_nv028543rm`, `_nv028663rm`).
pub const FALCON_IRQSCLR: u32 = 0x04;
pub const FALCON_IRQSTAT: u32 = 0x08;
pub const FALCON_IRQMCLR: u32 = 0x014;
pub const FALCON_IRQMASK: u32 = 0x18;
pub const FALCON_IRQDEST: u32 = 0x1c;
pub const FALCON_MAILBOX0: u32 = 0x040;
pub const FALCON_MAILBOX1: u32 = 0x044;
/// Falcon interface-enable register (`CTXEN | MTHDEN`) offset relative to engine base.
pub const FALCON_ITFEN: u32 = 0x048;
pub const FALCON_IDLESTATE: u32 = 0x04c;
pub const FALCON_CPUCTL: u32 = 0x100;
pub const FALCON_BOOTVEC: u32 = 0x104;
pub const FALCON_DMACTL: u32 = 0x10c;
pub const FALCON_SCTL: u32 = 0x240;

/// Falcon interrupt bits (`dev_falcon_v4.h`, matching `pmu_irq_service`, `gp104_nvenc`,
/// `nvdec_gp104`, and `gp104_nonstall`).
pub const FALCON_IRQ_HALT: u32 = 1 << 4;
pub const FALCON_IRQ_EXTERR: u32 = 1 << 5;
pub const FALCON_IRQ_SWGEN0: u32 = 1 << 6;
pub const FALCON_IRQ_SWGEN1: u32 = 1 << 7;
/// Error interrupt bits triggering `ROBUST_CHANNEL_*_ERROR` reporting.
pub const FALCON_IRQ_ERROR_MASK: u32 = FALCON_IRQ_HALT | FALCON_IRQ_EXTERR;

/// `FALCON_ITFEN` bits enabling host context and method interfaces (`CTXEN | MTHDEN`).
pub const FALCON_ITFEN_READY_MASK: u32 = 0x03;

pub const FALCON_CPUCTL_STARTCPU: u32 = 1 << 1;
pub const FALCON_CPUCTL_HALTED: u32 = 1 << 4;
pub const FALCON_SCTL_LSMODE: u32 = 1 << 2;

/// Video & security Falcon engines on GV100.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoEngine {
    Nvdec0,
    Nvenc0,
    Nvenc1,
    Nvenc2,
    Sec2,
}

impl VideoEngine {
    pub const ALL: [VideoEngine; 5] = [
        VideoEngine::Nvdec0,
        VideoEngine::Nvenc0,
        VideoEngine::Nvenc1,
        VideoEngine::Nvenc2,
        VideoEngine::Sec2,
    ];

    /// BAR0 Falcon base address on GV100 (`_nv046934rm` / `_nv055811rm`).
    pub const fn base(self) -> u32 {
        self.base_for_arch(0x140)
    }

    /// Architecture-parameterized BAR0 Falcon base address across Maxwell, Pascal, Volta,
    /// Turing, and Ampere+.
    pub const fn base_for_arch(self, arch_id: u32) -> u32 {
        match (arch_id, self) {
            // Maxwell (GM10x/GM20x) & Pascal (GP10x): NVDEC0=0x84000, NVENC0..2=0x1c8000/1cc000/1d0000, SEC2=0x87000
            (0x110..=0x14f, Self::Nvdec0) => 0x0008_4000,
            (0x110..=0x14f, Self::Nvenc0) => 0x001c_8000,
            (0x110..=0x14f, Self::Nvenc1) => 0x001c_c000,
            (0x110..=0x14f, Self::Nvenc2) => 0x001d_0000,
            (0x110..=0x14f, Self::Sec2) => 0x0008_7000,
            // Turing (TU10x/TU11x) & Ampere+ (GA10x/AD10x/GH100/GB10x): NVDEC0=0x848000
            (_, Self::Nvdec0) => 0x0084_8000,
            (_, Self::Nvenc0) => 0x001c_8000,
            (_, Self::Nvenc1) => 0x001c_c000,
            (_, Self::Nvenc2) => 0x001d_0000,
            (_, Self::Sec2) => 0x0084_0000,
        }
    }

    /// RM class ID exposed on GV100.
    pub const fn class_id(self) -> u32 {
        self.class_id_for_arch(0x140)
    }

    /// Architecture-parameterized RM class ID for `arch_id` and `implementation` (Maxwell
    /// `0xb0b0`, Pascal `0xc1b0`/`0xc2b0`, Volta `0xc3b0`/`0xc3b7`, Turing `0xc4b0`/`0xc4b7`
    /// and TU117 `0xb4b7`, Ampere+ `0xc6b0`/`0xc7b7`).
    pub const fn class_id_for_chip(self, arch_id: u32, implementation: u32) -> u32 {
        match (arch_id, implementation, self) {
            (_, _, Self::Sec2) => 0xb6b9,
            (0x110..=0x12f, _, Self::Nvdec0) => 0xb0b0,
            (0x110..=0x12f, _, _) => 0xb0b7,
            (0x130, 0, Self::Nvdec0) => 0xc1b0,
            (0x130, 0, _) => 0xc1b7,
            (0x130..=0x13f, _, Self::Nvdec0) => 0xc2b0,
            (0x130..=0x13f, _, _) => 0xc2b7,
            (0x140..=0x14f, _, Self::Nvdec0) => 0xc3b0,
            (0x140..=0x14f, _, _) => 0xc3b7,
            (0x160..=0x16f, 7, Self::Nvdec0) => 0xc4b0,
            (0x160..=0x16f, 7, _) => 0xb4b7,
            (0x160..=0x16f, _, Self::Nvdec0) => 0xc4b0,
            (0x160..=0x16f, _, _) => 0xc4b7,
            (_, _, Self::Nvdec0) => 0xc6b0,
            (_, _, _) => 0xc7b7,
        }
    }

    /// Architecture-parameterized RM class ID when the implementation is not supplied
    /// (Maxwell `0xb0b0`, Pascal `0xc1b0`/`0xc2b0`, Volta `0xc3b0`/`0xc3b7`, Turing
    /// `0xc4b0`/`0xc4b7`, Ampere+ `0xc6b0`/`0xc7b7`).
    pub const fn class_id_for_arch(self, arch_id: u32) -> u32 {
        self.class_id_for_chip(arch_id, 0)
    }

    /// PFIFO runlist ID on GV100.
    pub const fn runlist_id(self) -> u8 {
        match self {
            Self::Nvdec0 => 1,
            Self::Nvenc0 => 2,
            Self::Nvenc1 => 3,
            Self::Nvenc2 => 4,
            Self::Sec2 => 5,
        }
    }

    /// Bit index in `VideoBootReport::ready_mask`.
    pub const fn bit(self) -> u32 {
        1u32 << (self.runlist_id() as u32)
    }
}

/// Summary of runtime video/security Falcon bring-up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoBootReport {
    pub ls_authenticated_mask: u32,
    pub started_mask: u32,
    pub ready_mask: u32,
}

impl VideoBootReport {
    pub const fn empty() -> Self {
        Self {
            ls_authenticated_mask: 0,
            started_mask: 0,
            ready_mask: 0,
        }
    }
}

enum CheckedWord {
    Ok(u32),
    PriError,
}

// Not `bar0_poll::read32_checked`: that helper maps every PRI fault and bus-loss word to
// INVALID_STATE, but batch boot must skip an engine-local PRI error and still abort on
// bus-loss. Uses the same `is_bus_loss_word` / `is_pri_error_word` predicates as bar0_poll.
fn read32_classify(io: &mut impl RegisterIo, offset: u32) -> Result<CheckedWord, NvStatus> {
    let value = io.read32(offset)?;
    if is_bus_loss_word(value) {
        return Err(crate::rmapi::status::INVALID_STATE);
    }
    if is_pri_error_word(value) {
        return Ok(CheckedWord::PriError);
    }
    Ok(CheckedWord::Ok(value))
}

enum LsAuth {
    Yes,
    No,
    PriError,
}

fn probe_ls_authenticated_for_arch(
    io: &mut impl RegisterIo,
    engine: VideoEngine,
    arch_id: u32,
) -> Result<LsAuth, NvStatus> {
    let sctl = match read32_classify(io, engine.base_for_arch(arch_id) + FALCON_SCTL)? {
        CheckedWord::Ok(value) => value,
        CheckedWord::PriError => return Ok(LsAuth::PriError),
    };
    Ok(if (sctl & FALCON_SCTL_LSMODE) != 0 {
        LsAuth::Yes
    } else {
        LsAuth::No
    })
}

/// Returns true if ACR has authenticated this Falcon into Light-Secure (LS) mode
/// on the given architecture (`arch_id`, e.g. `0x140` GV100, `0x160` Turing, `0x170` Ampere).
/// Fails closed with `INVALID_STATE` on PRI-fault or bus-loss readbacks.
pub fn is_ls_authenticated_for_arch(
    io: &mut impl RegisterIo,
    engine: VideoEngine,
    arch_id: u32,
) -> Result<bool, NvStatus> {
    match probe_ls_authenticated_for_arch(io, engine, arch_id)? {
        LsAuth::Yes => Ok(true),
        LsAuth::No => Ok(false),
        LsAuth::PriError => Err(crate::rmapi::status::INVALID_STATE),
    }
}

/// Returns true if ACR has authenticated this Falcon into Light-Secure (LS) mode on GV100.
pub fn is_ls_authenticated(
    io: &mut impl RegisterIo,
    engine: VideoEngine,
) -> Result<bool, NvStatus> {
    is_ls_authenticated_for_arch(io, engine, 0x140)
}

enum StartOutcome {
    Ready,
    NotReady,
    PreStartPriError,
    StartedPriError,
}

fn start_ls_falcon_outcome(
    io: &mut impl RegisterIo,
    engine: VideoEngine,
    arch_id: u32,
    bootvec: u32,
) -> Result<StartOutcome, NvStatus> {
    let base = engine.base_for_arch(arch_id);
    // Validate DMACTL before mutating IRQ/mailbox/boot registers so a PRI fault or
    // bus-loss never writes a corrupted word back or starts the Falcon CPU.
    // Deliberate sequence change: DMACTL is read before the IRQMCLR/MAILBOX0 writes
    // (previously read after them). Divergence entry: SD-5318 (docs/STOCK_DIVERGENCES.md).
    let dmactl = match read32_classify(io, base + FALCON_DMACTL)? {
        CheckedWord::Ok(value) => value,
        CheckedWord::PriError => return Ok(StartOutcome::PreStartPriError),
    };
    // Mask interrupts during bootstrap and clear mailbox status.
    io.write32(base + FALCON_IRQMCLR, u32::MAX)?;
    io.write32(base + FALCON_MAILBOX0, 0)?;
    // Disable REQUIRE_CTX so LS microcode can issue boot DMA before a channel context is bound.
    io.write32(base + FALCON_DMACTL, dmactl & !0x1)?;
    io.write32(base + FALCON_BOOTVEC, bootvec)?;
    io.write32(base + FALCON_CPUCTL, FALCON_CPUCTL_STARTCPU)?;

    // Bounded wait for Falcon CPU to run and become idle (or halt cleanly with MAILBOX0 == 0).
    for _ in 0..256 {
        let cpuctl = match read32_classify(io, base + FALCON_CPUCTL)? {
            CheckedWord::Ok(value) => value,
            CheckedWord::PriError => return Ok(StartOutcome::StartedPriError),
        };
        if (cpuctl & FALCON_CPUCTL_HALTED) != 0 {
            // Bus-loss on MAILBOX0 aborts; a PRI fault or firmware error code stays not-ready.
            let mbox0 = match read32_classify(io, base + FALCON_MAILBOX0)? {
                CheckedWord::Ok(value) => value,
                CheckedWord::PriError => return Ok(StartOutcome::NotReady),
            };
            return Ok(if mbox0 == 0 {
                StartOutcome::Ready
            } else {
                StartOutcome::NotReady
            });
        }
        let idle = match read32_classify(io, base + FALCON_IDLESTATE)? {
            CheckedWord::Ok(value) => value,
            CheckedWord::PriError => return Ok(StartOutcome::StartedPriError),
        };
        if idle == 0 {
            return Ok(StartOutcome::Ready);
        }
    }
    Ok(StartOutcome::NotReady)
}

/// Starts a Light-Secure (LS) video/security Falcon for `arch_id` from `bootvec` and waits
/// for it to reach ready/idle (bounded poll, never hangs).
///
/// If the Falcon halts (`FALCON_CPUCTL_HALTED`), `FALCON_MAILBOX0` must be `0` to report
/// ready; a non-zero mailbox code reports `Ok(false)`. Fails closed with `INVALID_STATE`
/// on PRI-fault or bus-loss readbacks.
pub fn start_ls_falcon_for_arch(
    io: &mut impl RegisterIo,
    engine: VideoEngine,
    arch_id: u32,
    bootvec: u32,
) -> Result<bool, NvStatus> {
    match start_ls_falcon_outcome(io, engine, arch_id, bootvec)? {
        StartOutcome::Ready => Ok(true),
        StartOutcome::NotReady => Ok(false),
        StartOutcome::PreStartPriError | StartOutcome::StartedPriError => {
            Err(crate::rmapi::status::INVALID_STATE)
        }
    }
}

/// Starts a Light-Secure (LS) video/security Falcon on GV100 from `bootvec`.
pub fn start_ls_falcon(
    io: &mut impl RegisterIo,
    engine: VideoEngine,
    bootvec: u32,
) -> Result<bool, NvStatus> {
    start_ls_falcon_for_arch(io, engine, 0x140, bootvec)
}

/// Boots all ACR-authenticated video/security Falcons (`NVDEC0`, `NVENC0..2`, `SEC2`)
/// using the BAR0 bases for `arch_id`.
pub fn boot_video_engines_for_arch(
    io: &mut impl RegisterIo,
    arch_id: u32,
) -> Result<VideoBootReport, NvStatus> {
    boot_selected_video_engines_for_arch(io, arch_id, u32::MAX)
}

fn boot_selected_video_engines_for_arch(
    io: &mut impl RegisterIo,
    arch_id: u32,
    present: u32,
) -> Result<VideoBootReport, NvStatus> {
    let mut report = VideoBootReport::empty();
    for engine in VideoEngine::ALL {
        if present & engine.bit() == 0 {
            continue;
        }
        // Distinguish engine-local SCTL PRI errors (e.g. fused/powered-off engine: skip
        // and keep booting the remaining engines) from PCIe bus-loss (abort the batch).
        match probe_ls_authenticated_for_arch(io, engine, arch_id)? {
            LsAuth::No | LsAuth::PriError => continue,
            LsAuth::Yes => {}
        }
        report.ls_authenticated_mask |= engine.bit();
        match start_ls_falcon_outcome(io, engine, arch_id, 0)? {
            StartOutcome::PreStartPriError => continue,
            StartOutcome::StartedPriError | StartOutcome::NotReady => {
                report.started_mask |= engine.bit();
            }
            StartOutcome::Ready => {
                report.started_mask |= engine.bit();
                report.ready_mask |= engine.bit();
            }
        }
    }
    Ok(report)
}

/// Boots all ACR-authenticated video/security Falcons (`NVDEC0`, `NVENC0..2`, `SEC2`) on GV100.
pub fn boot_video_engines(io: &mut impl RegisterIo) -> Result<VideoBootReport, NvStatus> {
    boot_video_engines_for_arch(io, 0x140)
}

/// Boot only the registered video/security Falcons on GV100.
pub fn boot_selected_video_engines(
    io: &mut impl RegisterIo,
    present: u32,
) -> Result<VideoBootReport, NvStatus> {
    boot_selected_video_engines_for_arch(io, 0x140, present)
}

/// Structured outcome of servicing one host-routed Falcon interrupt
/// (`_nv028741rm` -> `_nv028663rm`, shared by `gp104_nvenc` and `nvdec_gp104`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FalconInterruptOutcome {
    pub initial_pending: u32,
    pub acked: u32,
    pub rc_error_id: Option<u32>,
    pub swgen0: bool,
    pub swgen1: bool,
    pub remaining_pending: Option<u32>,
}

impl FalconInterruptOutcome {
    pub const fn empty() -> Self {
        Self {
            initial_pending: 0,
            acked: 0,
            rc_error_id: None,
            swgen0: false,
            swgen1: false,
            remaining_pending: None,
        }
    }
}

/// Error returned by [`service_host_interrupt`], retaining any side effects already committed
/// to hardware before the BAR0 failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FalconInterruptError {
    pub status: NvStatus,
    pub partial: FalconInterruptOutcome,
}

fn read_host_pending<R: RegisterIo>(io: &mut R, falcon_base: u32) -> Result<u32, NvStatus> {
    let stat = read32_checked(io, falcon_base + FALCON_IRQSTAT)?;
    let mask = read32_checked(io, falcon_base + FALCON_IRQMASK)?;
    let dest = read32_checked(io, falcon_base + FALCON_IRQDEST)?;
    Ok(stat & mask & dest)
}

/// Services host-routed Falcon interrupts at `falcon_base` (`_nv028741rm` -> `_nv028663rm`).
///
/// Clears only host-routed pending bits (`IRQSTAT & IRQMASK & IRQDEST`) via `IRQSCLR`, returns
/// early without re-reading when idle, sets `rc_error_id` to `Some(error_id)` when `HALT` or
/// `EXTERR` fires, and re-reads the remaining pending mask after clearing. On a mid-service
/// BAR0 failure, returns [`FalconInterruptError`] preserving any `initial_pending`, `acked`,
/// and decoded flags already committed.
pub fn service_host_interrupt<R: RegisterIo>(
    io: &mut R,
    falcon_base: u32,
    error_id: u32,
) -> Result<FalconInterruptOutcome, FalconInterruptError> {
    let mut outcome = FalconInterruptOutcome::empty();
    let fail = |status, partial| FalconInterruptError { status, partial };

    let pending = read_host_pending(io, falcon_base).map_err(|s| fail(s, outcome))?;
    outcome.initial_pending = pending;
    if pending == 0 {
        outcome.remaining_pending = Some(0);
        return Ok(outcome);
    }
    io.write32(falcon_base + FALCON_IRQSCLR, pending)
        .map_err(|s| fail(s, outcome))?;
    outcome.acked = pending;
    outcome.swgen0 = (pending & FALCON_IRQ_SWGEN0) != 0;
    outcome.swgen1 = (pending & FALCON_IRQ_SWGEN1) != 0;
    if (pending & FALCON_IRQ_ERROR_MASK) != 0 {
        outcome.rc_error_id = Some(error_id);
    }
    outcome.remaining_pending =
        Some(read_host_pending(io, falcon_base).map_err(|s| fail(s, outcome))?);
    Ok(outcome)
}

/// Polls `FALCON_IDLESTATE` (`falcon_base + 0x4c`) until zero, failing closed on PRI faults.
pub fn wait_idle<R: RegisterIo, D: FnMut(u32)>(
    io: &mut R,
    falcon_base: u32,
    max_polls: u32,
    delay_us: u32,
    delay: D,
) -> Result<u32, NvStatus> {
    poll_register(
        io,
        falcon_base + FALCON_IDLESTATE,
        max_polls,
        delay_us,
        delay,
        |w| w == 0,
    )
}

/// Polls `FALCON_CPUCTL` (`falcon_base + 0x100`) until `HALTED` (bit 4) sets (`_nv028782rm`).
pub fn wait_for_halt<R: RegisterIo, D: FnMut(u32)>(
    io: &mut R,
    falcon_base: u32,
    max_polls: u32,
    delay_us: u32,
    delay: D,
) -> Result<u32, NvStatus> {
    poll_register(
        io,
        falcon_base + FALCON_CPUCTL,
        max_polls,
        delay_us,
        delay,
        |w| (w & FALCON_CPUCTL_HALTED) != 0,
    )
}

/// Writes `FALCON_ITFEN` (`falcon_base + 0x48`) updated from an `old` word the caller already
/// read, setting or clearing `FALCON_ITFEN_READY_MASK` (`0x03`) and suppressing no-op writes.
pub fn write_interface_enable<R: RegisterIo>(
    io: &mut R,
    falcon_base: u32,
    old: u32,
    enable: bool,
) -> Result<(), NvStatus> {
    let next = if enable {
        old | FALCON_ITFEN_READY_MASK
    } else {
        old & !FALCON_ITFEN_READY_MASK
    };
    if next != old {
        io.write32(falcon_base + FALCON_ITFEN, next)?;
    }
    Ok(())
}

/// Enables or disables `FALCON_ITFEN` (`CTXEN | MTHDEN`) at `falcon_base` via
/// [`read32_checked`], suppressing no-op writes and returning the previous register word.
pub fn set_interface_enable<R: RegisterIo>(
    io: &mut R,
    falcon_base: u32,
    enable: bool,
) -> Result<u32, NvStatus> {
    let prev = read32_checked(io, falcon_base + FALCON_ITFEN)?;
    write_interface_enable(io, falcon_base, prev, enable)?;
    Ok(prev)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockVideoRegs {
        sctl_mask: u32,
        unavailable: u32,
        started: u32,
    }

    impl RegisterIo for MockVideoRegs {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            for eng in VideoEngine::ALL {
                if offset == eng.base() + FALCON_SCTL {
                    if self.unavailable & eng.bit() != 0 {
                        return Err(NvStatus::NOT_SUPPORTED);
                    }
                    return Ok(if (self.sctl_mask & eng.bit()) != 0 {
                        FALCON_SCTL_LSMODE
                    } else {
                        0
                    });
                }
                if offset == eng.base() + FALCON_IDLESTATE {
                    return Ok(0);
                }
                if offset == eng.base() + FALCON_DMACTL {
                    return Ok(1);
                }
            }
            Ok(0)
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            for eng in VideoEngine::ALL {
                if offset == eng.base() + FALCON_CPUCTL && value == FALCON_CPUCTL_STARTCPU {
                    self.started |= eng.bit();
                }
            }
            Ok(())
        }
    }

    #[test]
    fn pascal_video_class_ids_distinguish_gp100_from_gp10x() {
        assert_eq!(VideoEngine::Nvdec0.class_id_for_chip(0x130, 0), 0xc1b0);
        assert_eq!(VideoEngine::Nvenc0.class_id_for_chip(0x130, 0), 0xc1b7);
        assert_eq!(VideoEngine::Nvdec0.class_id_for_arch(0x130), 0xc1b0);
        assert_eq!(VideoEngine::Nvenc0.class_id_for_arch(0x130), 0xc1b7);
        for impl_id in [2u32, 4, 6, 7, 8] {
            assert_eq!(
                VideoEngine::Nvdec0.class_id_for_chip(0x130, impl_id),
                0xc2b0
            );
            assert_eq!(
                VideoEngine::Nvenc0.class_id_for_chip(0x130, impl_id),
                0xc2b7
            );
            assert_eq!(
                VideoEngine::Nvenc1.class_id_for_chip(0x130, impl_id),
                0xc2b7
            );
            assert_eq!(VideoEngine::Sec2.class_id_for_chip(0x130, impl_id), 0xb6b9);
        }
        assert_eq!(VideoEngine::Nvdec0.class_id_for_arch(0x132), 0xc2b0);
        assert_eq!(VideoEngine::Nvenc0.class_id_for_arch(0x132), 0xc2b7);
    }

    #[test]
    fn turing_video_class_ids_follow_580_descriptor_lists() {
        for impl_id in [2u32, 4, 6, 8] {
            assert_eq!(
                VideoEngine::Nvdec0.class_id_for_chip(0x160, impl_id),
                0xc4b0
            );
            assert_eq!(
                VideoEngine::Nvenc0.class_id_for_chip(0x160, impl_id),
                0xc4b7
            );
        }
        assert_eq!(VideoEngine::Nvdec0.class_id_for_chip(0x160, 7), 0xc4b0);
        assert_eq!(VideoEngine::Nvenc0.class_id_for_chip(0x160, 7), 0xb4b7);
        assert_eq!(VideoEngine::Nvenc0.class_id_for_arch(0x160), 0xc4b7);
    }

    #[test]
    fn boots_only_acr_authenticated_video_falcons() {
        let mut regs = MockVideoRegs {
            sctl_mask: VideoEngine::Nvdec0.bit() | VideoEngine::Sec2.bit(),
            unavailable: 0,
            started: 0,
        };
        let report = boot_video_engines(&mut regs).unwrap();
        assert_eq!(
            report.ls_authenticated_mask,
            VideoEngine::Nvdec0.bit() | VideoEngine::Sec2.bit()
        );
        assert_eq!(report.ready_mask, report.ls_authenticated_mask);
        assert_eq!(regs.started, report.ls_authenticated_mask);
        assert_eq!(VideoEngine::Sec2.class_id(), 0xb6b9);
        assert_eq!(VideoEngine::Nvdec0.runlist_id(), 1);
    }

    #[test]
    fn boots_sec2_when_video_falcons_are_absent() {
        let sec2 = VideoEngine::Sec2.bit();
        let mut regs = MockVideoRegs {
            sctl_mask: sec2,
            unavailable: !sec2,
            started: 0,
        };
        let report = boot_selected_video_engines(&mut regs, sec2).unwrap();
        assert_eq!(report.ls_authenticated_mask, sec2);
        assert_eq!(report.started_mask, sec2);
        assert_eq!(report.ready_mask, sec2);
        assert_eq!(regs.started, sec2);
    }

    #[test]
    fn halted_falcon_checks_mailbox0_and_supports_arch_bases() {
        struct ArchVideoRegs {
            arch_id: u32,
            sctl_mask: u32,
            halted_mask: u32,
            mailbox_err_mask: u32,
            started: u32,
        }
        impl RegisterIo for ArchVideoRegs {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                for eng in VideoEngine::ALL {
                    let base = eng.base_for_arch(self.arch_id);
                    if offset == base + FALCON_SCTL {
                        return Ok(if (self.sctl_mask & eng.bit()) != 0 {
                            FALCON_SCTL_LSMODE
                        } else {
                            0
                        });
                    }
                    if offset == base + FALCON_CPUCTL {
                        return Ok(if (self.halted_mask & eng.bit()) != 0 {
                            FALCON_CPUCTL_HALTED
                        } else {
                            0
                        });
                    }
                    if offset == base + FALCON_MAILBOX0 {
                        return Ok(if (self.mailbox_err_mask & eng.bit()) != 0 {
                            0xbad0_0001
                        } else {
                            0
                        });
                    }
                    if offset == base + FALCON_IDLESTATE {
                        return Ok(0);
                    }
                }
                Ok(0)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                for eng in VideoEngine::ALL {
                    if offset == eng.base_for_arch(self.arch_id) + FALCON_CPUCTL
                        && value == FALCON_CPUCTL_STARTCPU
                    {
                        self.started |= eng.bit();
                    }
                }
                Ok(())
            }
        }

        // Ampere arch 0x170: NVDEC0 at 0x848000 halts with error in MAILBOX0 -> NOT ready;
        // SEC2 at 0x840000 halts cleanly with MAILBOX0 == 0 -> ready.
        let mut regs = ArchVideoRegs {
            arch_id: 0x170,
            sctl_mask: VideoEngine::Nvdec0.bit() | VideoEngine::Sec2.bit(),
            halted_mask: VideoEngine::Nvdec0.bit() | VideoEngine::Sec2.bit(),
            mailbox_err_mask: VideoEngine::Nvdec0.bit(),
            started: 0,
        };
        let report = boot_video_engines_for_arch(&mut regs, 0x170).unwrap();
        assert_eq!(
            report.ls_authenticated_mask,
            VideoEngine::Nvdec0.bit() | VideoEngine::Sec2.bit()
        );
        assert_eq!(report.started_mask, report.ls_authenticated_mask);
        assert_eq!(regs.started, report.ls_authenticated_mask);
        assert_eq!(report.ready_mask, VideoEngine::Sec2.bit());
    }

    #[test]
    fn video_falcon_helpers_fail_closed_on_pri_faults_and_bus_loss() {
        extern crate std;
        use std::vec::Vec;

        struct FaultIo {
            sctl: u32,
            dmactl: u32,
            cpuctl: u32,
            idlestate: u32,
            writes: Vec<(u32, u32)>,
        }

        impl RegisterIo for FaultIo {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                let base = VideoEngine::Nvdec0.base_for_arch(0x132);
                Ok(match offset - base {
                    FALCON_SCTL => self.sctl,
                    FALCON_DMACTL => self.dmactl,
                    FALCON_CPUCTL => self.cpuctl,
                    FALCON_IDLESTATE => self.idlestate,
                    _ => 0,
                })
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                self.writes.push((offset, value));
                Ok(())
            }
        }

        // PRI fault / bus-loss on SCTL (even with LSMODE bit 2 set) fails closed.
        for bad in [0xbadf_5004, u32::MAX] {
            let mut io = FaultIo {
                sctl: bad,
                dmactl: 1,
                cpuctl: 0,
                idlestate: 0,
                writes: Vec::new(),
            };
            assert_eq!(
                is_ls_authenticated_for_arch(&mut io, VideoEngine::Nvdec0, 0x132),
                Err(crate::rmapi::status::INVALID_STATE)
            );
            assert!(io.writes.is_empty());
        }

        // PRI fault / bus-loss on DMACTL fails closed with zero BAR0 writes.
        for bad in [0xbad0_0001, u32::MAX] {
            let mut io = FaultIo {
                sctl: FALCON_SCTL_LSMODE,
                dmactl: bad,
                cpuctl: 0,
                idlestate: 0,
                writes: Vec::new(),
            };
            assert_eq!(
                start_ls_falcon_for_arch(&mut io, VideoEngine::Nvdec0, 0x132, 0),
                Err(crate::rmapi::status::INVALID_STATE)
            );
            assert!(io.writes.is_empty());
        }

        // PRI fault / bus-loss on CPUCTL or IDLESTATE fails closed instead of Ok(false).
        for (cpuctl, idlestate) in [
            (0xbadf_5010, 0),
            (u32::MAX, 0),
            (0, 0xbadf_5000),
            (0, u32::MAX),
        ] {
            let mut io = FaultIo {
                sctl: FALCON_SCTL_LSMODE,
                dmactl: 1,
                cpuctl,
                idlestate,
                writes: Vec::new(),
            };
            assert_eq!(
                start_ls_falcon_for_arch(&mut io, VideoEngine::Nvdec0, 0x132, 0),
                Err(crate::rmapi::status::INVALID_STATE)
            );
        }

        // Batch boot skips an engine-local SCTL PRI error and still boots SEC2,
        // while PCIe bus-loss (0xffff_ffff) aborts the batch without touching SEC2.
        struct BatchIo {
            nvdec_sctl: u32,
            nvdec_dmactl: u32,
            nvdec_cpuctl: u32,
            nvdec_idlestate: u32,
            sec2_touched: bool,
        }
        impl RegisterIo for BatchIo {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                let nvdec = VideoEngine::Nvdec0.base();
                let sec2 = VideoEngine::Sec2.base();
                if offset == nvdec + FALCON_SCTL {
                    return Ok(self.nvdec_sctl);
                }
                if offset == nvdec + FALCON_DMACTL {
                    return Ok(self.nvdec_dmactl);
                }
                if offset == nvdec + FALCON_CPUCTL {
                    return Ok(self.nvdec_cpuctl);
                }
                if offset == nvdec + FALCON_IDLESTATE {
                    return Ok(self.nvdec_idlestate);
                }
                if offset == sec2 + FALCON_SCTL {
                    self.sec2_touched = true;
                    return Ok(FALCON_SCTL_LSMODE);
                }
                Ok(0)
            }
            fn write32(&mut self, _offset: u32, _value: u32) -> Result<(), NvStatus> {
                Ok(())
            }
        }
        let present = VideoEngine::Nvdec0.bit() | VideoEngine::Sec2.bit();
        let mut pri_batch = BatchIo {
            nvdec_sctl: 0xbadf_5004,
            nvdec_dmactl: 1,
            nvdec_cpuctl: 0,
            nvdec_idlestate: 0,
            sec2_touched: false,
        };
        let rep = boot_selected_video_engines(&mut pri_batch, present).unwrap();
        assert!(pri_batch.sec2_touched);
        assert_eq!(rep.ls_authenticated_mask, VideoEngine::Sec2.bit());
        assert_eq!(rep.started_mask, VideoEngine::Sec2.bit());
        assert_eq!(rep.ready_mask, VideoEngine::Sec2.bit());

        // Engine-local DMACTL PRI error skips starting NVDEC0 and still boots SEC2.
        let mut pri_dmactl = BatchIo {
            nvdec_sctl: FALCON_SCTL_LSMODE,
            nvdec_dmactl: 0xbad0_0001,
            nvdec_cpuctl: 0,
            nvdec_idlestate: 0,
            sec2_touched: false,
        };
        let rep = boot_selected_video_engines(&mut pri_dmactl, present).unwrap();
        assert!(pri_dmactl.sec2_touched);
        assert_eq!(rep.ls_authenticated_mask, present);
        assert_eq!(rep.started_mask, VideoEngine::Sec2.bit());
        assert_eq!(rep.ready_mask, VideoEngine::Sec2.bit());

        // Engine-local IDLESTATE / CPUCTL PRI error records NVDEC0 as started (not ready)
        // and still boots SEC2.
        for (cpuctl, idlestate) in [(0xbadf_5010, 0), (0, 0xbadf_5000)] {
            let mut pri_post = BatchIo {
                nvdec_sctl: FALCON_SCTL_LSMODE,
                nvdec_dmactl: 1,
                nvdec_cpuctl: cpuctl,
                nvdec_idlestate: idlestate,
                sec2_touched: false,
            };
            let rep = boot_selected_video_engines(&mut pri_post, present).unwrap();
            assert!(pri_post.sec2_touched);
            assert_eq!(rep.ls_authenticated_mask, present);
            assert_eq!(rep.started_mask, present);
            assert_eq!(rep.ready_mask, VideoEngine::Sec2.bit());
        }

        // PCIe bus-loss (0xffff_ffff) on SCTL, DMACTL, CPUCTL, or IDLESTATE aborts the batch
        // without touching SEC2.
        for (sctl, dmactl, cpuctl, idlestate) in [
            (u32::MAX, 1, 0, 0),
            (FALCON_SCTL_LSMODE, u32::MAX, 0, 0),
            (FALCON_SCTL_LSMODE, 1, u32::MAX, 0),
            (FALCON_SCTL_LSMODE, 1, 0, u32::MAX),
        ] {
            let mut lost_batch = BatchIo {
                nvdec_sctl: sctl,
                nvdec_dmactl: dmactl,
                nvdec_cpuctl: cpuctl,
                nvdec_idlestate: idlestate,
                sec2_touched: false,
            };
            assert_eq!(
                boot_selected_video_engines(&mut lost_batch, present),
                Err(crate::rmapi::status::INVALID_STATE)
            );
            assert!(!lost_batch.sec2_touched);
        }
    }

    #[test]
    fn halted_falcon_mailbox0_bus_loss_fails_closed_and_pri_stays_not_ready() {
        struct MailboxIo {
            mailbox0: u32,
        }
        impl RegisterIo for MailboxIo {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                let base = VideoEngine::Nvdec0.base_for_arch(0x132);
                Ok(match offset - base {
                    FALCON_SCTL => FALCON_SCTL_LSMODE,
                    FALCON_DMACTL => 1,
                    FALCON_CPUCTL => FALCON_CPUCTL_HALTED,
                    FALCON_MAILBOX0 => self.mailbox0,
                    _ => 0,
                })
            }
            fn write32(&mut self, _offset: u32, _value: u32) -> Result<(), NvStatus> {
                Ok(())
            }
        }

        // PCIe bus-loss on the halted-branch MAILBOX0 read fails closed.
        let mut lost = MailboxIo { mailbox0: u32::MAX };
        assert_eq!(
            start_ls_falcon_for_arch(&mut lost, VideoEngine::Nvdec0, 0x132, 0),
            Err(crate::rmapi::status::INVALID_STATE)
        );

        // A PRI-pattern firmware error code in MAILBOX0 stays a plain not-ready result.
        let mut pri = MailboxIo {
            mailbox0: 0xbad0_0001,
        };
        assert_eq!(
            start_ls_falcon_for_arch(&mut pri, VideoEngine::Nvdec0, 0x132, 0),
            Ok(false)
        );
    }

    #[test]
    fn shared_wait_halt_and_itfen_helpers_cover_noop_and_pri_faults() {
        extern crate std;
        use crate::rmapi::status::{INVALID_ARGUMENT, INVALID_STATE, TIMEOUT};
        use std::vec::Vec;

        struct HelperIo {
            idle: Vec<u32>,
            cpuctl: Vec<u32>,
            itfen: u32,
            writes: Vec<(u32, u32)>,
        }
        impl RegisterIo for HelperIo {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset.checked_sub(0x8_4000) {
                    Some(FALCON_IDLESTATE) => Ok(if self.idle.len() > 1 {
                        self.idle.remove(0)
                    } else {
                        self.idle[0]
                    }),
                    Some(FALCON_CPUCTL) => Ok(if self.cpuctl.len() > 1 {
                        self.cpuctl.remove(0)
                    } else {
                        self.cpuctl[0]
                    }),
                    Some(FALCON_ITFEN) => Ok(self.itfen),
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                self.writes.push((offset, value));
                if offset == 0x8_4000 + FALCON_ITFEN {
                    self.itfen = value;
                }
                Ok(())
            }
        }

        let mut io = HelperIo {
            idle: std::vec![1, 0],
            cpuctl: std::vec![0, FALCON_CPUCTL_HALTED],
            itfen: 0x10,
            writes: Vec::new(),
        };
        let mut delays = Vec::new();
        assert_eq!(
            wait_idle(&mut io, 0x8_4000, 0, 5, |u| delays.push(u)),
            Err(INVALID_ARGUMENT)
        );
        assert_eq!(
            wait_for_halt(&mut io, 0x8_4000, 0, 7, |u| delays.push(u)),
            Err(INVALID_ARGUMENT)
        );
        assert_eq!(
            wait_idle(&mut io, 0x8_4000, 3, 5, |u| delays.push(u)),
            Ok(0)
        );
        assert_eq!(
            wait_for_halt(&mut io, 0x8_4000, 3, 7, |u| delays.push(u)),
            Ok(FALCON_CPUCTL_HALTED)
        );
        assert_eq!(delays, [5, 7]);
        io.idle = std::vec![1];
        io.cpuctl = std::vec![0];
        assert_eq!(wait_idle(&mut io, 0x8_4000, 2, 5, |_| {}), Err(TIMEOUT));
        assert_eq!(wait_for_halt(&mut io, 0x8_4000, 2, 7, |_| {}), Err(TIMEOUT));

        assert_eq!(set_interface_enable(&mut io, 0x8_4000, true), Ok(0x10));
        assert_eq!(set_interface_enable(&mut io, 0x8_4000, true), Ok(0x13));
        assert_eq!(
            write_interface_enable(&mut io, 0x8_4000, 0x13, true),
            Ok(())
        );
        assert_eq!(io.writes, [(0x8_4000 + FALCON_ITFEN, 0x13)]);
        assert_eq!(
            write_interface_enable(&mut io, 0x8_4000, 0x13, false),
            Ok(())
        );
        assert_eq!(
            write_interface_enable(&mut io, 0x8_4000, 0x10, false),
            Ok(())
        );
        assert_eq!(
            io.writes,
            [
                (0x8_4000 + FALCON_ITFEN, 0x13),
                (0x8_4000 + FALCON_ITFEN, 0x10),
            ]
        );
        assert_eq!(set_interface_enable(&mut io, 0x8_4000, false), Ok(0x10));
        assert_eq!(io.writes.len(), 2);

        for bad in [0xbadf_5000, u32::MAX] {
            io.idle = std::vec![bad];
            io.cpuctl = std::vec![bad];
            io.itfen = bad;
            assert_eq!(
                wait_idle(&mut io, 0x8_4000, 2, 5, |_| {}),
                Err(INVALID_STATE)
            );
            assert_eq!(
                wait_for_halt(&mut io, 0x8_4000, 2, 7, |_| {}),
                Err(INVALID_STATE)
            );
            for enable in [false, true] {
                assert_eq!(
                    set_interface_enable(&mut io, 0x8_4000, enable),
                    Err(INVALID_STATE)
                );
            }
            assert_eq!(io.writes.len(), 2);
        }
    }
}
