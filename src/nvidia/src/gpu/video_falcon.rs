//! Runtime Video & Security Engine Falcon Boot (`NVDEC`, `NVENC0..2`, `SEC2` `0xb6b9`).
//!
//! Boots Light-Secure (LS) Falcon microcode for GV100–Blackwell video/security engines
//! on runlists `1..=5` after ACR WPR authentication, enabling hardware video decode/encode
//! (`NVDEC` `0xc3b0`, `NVENC` `0xc3b7`) and `SEC2` (`0xb6b9`) channel execution.

use crate::gpu::registers::RegisterIo;
use nv_rs_abi::NvStatus;

/// GV100 Falcon register offsets relative to engine base.
pub const FALCON_IRQMCLR: u32 = 0x014;
pub const FALCON_MAILBOX0: u32 = 0x040;
pub const FALCON_MAILBOX1: u32 = 0x044;
pub const FALCON_IDLESTATE: u32 = 0x04c;
pub const FALCON_CPUCTL: u32 = 0x100;
pub const FALCON_BOOTVEC: u32 = 0x104;
pub const FALCON_DMACTL: u32 = 0x10c;
pub const FALCON_SCTL: u32 = 0x240;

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

/// Returns true if ACR has authenticated this Falcon into Light-Secure (LS) mode
/// on the given architecture (`arch_id`, e.g. `0x140` GV100, `0x160` Turing, `0x170` Ampere).
pub fn is_ls_authenticated_for_arch(
    io: &mut impl RegisterIo,
    engine: VideoEngine,
    arch_id: u32,
) -> Result<bool, NvStatus> {
    let sctl = io.read32(engine.base_for_arch(arch_id) + FALCON_SCTL)?;
    Ok((sctl & FALCON_SCTL_LSMODE) != 0)
}

/// Returns true if ACR has authenticated this Falcon into Light-Secure (LS) mode on GV100.
pub fn is_ls_authenticated(
    io: &mut impl RegisterIo,
    engine: VideoEngine,
) -> Result<bool, NvStatus> {
    is_ls_authenticated_for_arch(io, engine, 0x140)
}

/// Starts a Light-Secure (LS) video/security Falcon for `arch_id` from `bootvec` and waits
/// for it to reach ready/idle (bounded poll, never hangs).
///
/// If the Falcon halts (`FALCON_CPUCTL_HALTED`), `FALCON_MAILBOX0` must be `0` to report
/// ready; a non-zero mailbox code reports `Ok(false)`.
pub fn start_ls_falcon_for_arch(
    io: &mut impl RegisterIo,
    engine: VideoEngine,
    arch_id: u32,
    bootvec: u32,
) -> Result<bool, NvStatus> {
    let base = engine.base_for_arch(arch_id);
    // Mask interrupts during bootstrap and clear mailbox status.
    io.write32(base + FALCON_IRQMCLR, u32::MAX)?;
    io.write32(base + FALCON_MAILBOX0, 0)?;
    // Disable REQUIRE_CTX so LS microcode can issue boot DMA before a channel context is bound.
    let dmactl = io.read32(base + FALCON_DMACTL)?;
    io.write32(base + FALCON_DMACTL, dmactl & !0x1)?;
    io.write32(base + FALCON_BOOTVEC, bootvec)?;
    io.write32(base + FALCON_CPUCTL, FALCON_CPUCTL_STARTCPU)?;

    // Bounded wait for Falcon CPU to run and become idle (or halt cleanly with MAILBOX0 == 0).
    for _ in 0..256 {
        let cpuctl = io.read32(base + FALCON_CPUCTL)?;
        if (cpuctl & FALCON_CPUCTL_HALTED) != 0 {
            let mbox0 = io.read32(base + FALCON_MAILBOX0)?;
            return Ok(mbox0 == 0);
        }
        let idle = io.read32(base + FALCON_IDLESTATE)?;
        if idle == 0 {
            return Ok(true);
        }
    }
    Ok(false)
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
        if present & engine.bit() != 0 && is_ls_authenticated_for_arch(io, engine, arch_id)? {
            report.ls_authenticated_mask |= engine.bit();
            let ready = start_ls_falcon_for_arch(io, engine, arch_id, 0)?;
            report.started_mask |= engine.bit();
            if ready {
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
}
