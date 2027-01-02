//! Pure Kepler (`GK104`) PFIFO, RAMFC, MMU-v1, preemption, and legacy PMC IRQ
//! register encoding helpers.
//!
//! Offline clean-room `#![no_std]` module — nothing calls it yet, and Kepler
//! runtime admission remains fail-closed (`-EOPNOTSUPP`).
//!
//! Values are derived from MIT-licensed `nouveau` (`nvkm/engine/fifo/gk104.c`
//! and `gf100.c`) for GK104 PFIFO, PBDMA0..2, channel preemption, CCSR runlist,
//! and RAMFC encodings. Reuses `set_pfifo_2a04_low30_word` for `0x2a04` from
//! [`crate::fifo::kepler_pfifo_2a04`], and
//! [`crate::gpu::gv100_irq_service::PMC_BIT_PGRAPH`] and
//! [`crate::gpu::evo_pushbuf::irq_regs`] for shared interrupt register offsets.
//! Deliberate departures from `nouveau` are recorded as SD-5358 at their code
//! sites. None of these values is REA-verified against the closed driver yet:
//! closed-driver REA against the Kepler oracle (`470.256.02` `nv-kernel.o_binary`,
//! since `580.178.04` has no Kepler HAL) is pending for the PBDMA, preemption,
//! CCSR, RAMFC, and IRQ paths, and must land before any runtime wiring.

use crate::fifo::kepler_pfifo_2a04::{set_pfifo_2a04_low30_word, PFIFO_REG_2A04};
use crate::gpu::evo_pushbuf::irq_regs::{
    NV_PDISP_DSI_RM_INTR_EN0_AWAKEN, NV_PDISP_DSI_RM_INTR_EN0_SV,
};
use crate::gpu::gv100_irq_service::PMC_BIT_PGRAPH;

/// `NV_PMC_ENABLE` register offset (`0x200`) and PFIFO engine reset bit (bit 8).
pub const PMC_ENABLE_REG: u32 = 0x0000_0200;
pub const PMC_ENABLE_PFIFO_BIT: u32 = 1 << 8;

/// `NV_PMC_ENABLE_PB` (`0x204`): PBDMA0..2 reset release mask (`0x7`).
pub const PMC_ENABLE_PB_REG: u32 = 0x0000_0204;
pub const PMC_ENABLE_PB_ALL: u32 = 0x7;

/// Single global PFIFO engine timeout register (`0x2a04`), matching
/// [`crate::fifo::kepler_pfifo_2a04::PFIFO_REG_2A04`].
pub const PFIFO_ENG_TIMEOUT_REG: u32 = PFIFO_REG_2A04;

/// GK104 PBDMA0..2 count, register stride (`0x2000`), and per-PBDMA base offsets
/// (`nouveau` `nvkm/engine/fifo/gf100.c` `gf100_runq_init` and `gk104.c` `gk104_runq_init`).
pub const GK104_PBDMA_COUNT: u32 = 3;
pub const PPBDMA_STRIDE: u32 = 0x2000;
pub const PPBDMA_INTR_0_BASE: u32 = 0x0004_0108;
pub const PPBDMA_INTR_EN_0_BASE: u32 = 0x0004_010c;
pub const PPBDMA_PTR_CTL_BASE: u32 = 0x0004_013c;
pub const PPBDMA_HCE_INTR_BASE: u32 = 0x0004_0148;
pub const PPBDMA_HCE_INTR_EN_BASE: u32 = 0x0004_014c;

/// `NV_PFB_PRI_MMU_CTRL` (`0x100c80`): bit 0 selects 64 KiB big pages (`va >> 26`).
pub const PFB_PRI_MMU_CTRL_REG: u32 = 0x0010_0c80;
pub const PFB_MMU_CTRL_BIG_PAGE_64K: u32 = 1 << 0;

/// Kepler `NV_PMC_INTR_EN_0` (`0x140`) and per-engine `NV_PMC_INTR_MSK_0` (`0x640`).
pub const PMC_INTR_EN_0_REG: u32 = 0x0000_0140;
pub const PMC_INTR_MSK_0_REG: u32 = 0x0000_0640;

/// Legacy per-engine interrupt enable/clear registers masked during Kepler compute
/// IRQ initialization (`PBUS`, `PFIFO`, `PTIMER`).
const PBUS_INTR_0_REG: u32 = 0x0000_1100;
const PBUS_INTR_EN_0_REG: u32 = 0x0000_1140;
const PFIFO_INTR_EN_0_REG: u32 = 0x0000_2140;
const PTIMER_INTR_EN_0_REG: u32 = 0x0000_9140;

/// Result of translating a Volta-shaped instance/RAMFC write for GK104 (Kepler 1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RamfcWriteAction {
    /// Skip a Volta-only field that does not exist on GK104.
    Skip,
    /// Write `value` at `offset`, plus an optional GK104-only follow-up `(offset, value)` write.
    Write {
        value: u32,
        extra: Option<(u32, u32)>,
    },
}

/// Computes the `(assert_reset, release_reset)` register values for resetting PFIFO via
/// `NV_PMC_ENABLE` (`0x200` bit 8).
pub const fn pfifo_reset_pair(pmc_enable: u32) -> (u32, u32) {
    (
        pmc_enable & !PMC_ENABLE_PFIFO_BIT,
        pmc_enable | PMC_ENABLE_PFIFO_BIT,
    )
}

/// Enables 64 KiB big-page MMU v1 mode in `NV_PFB_PRI_MMU_CTRL` (`0x100c80`).
pub const fn mmu_v1_enable_64k_big_page(ctrl: u32) -> u32 {
    ctrl | PFB_MMU_CTRL_BIG_PAGE_64K
}

/// Encodes `NV_PFIFO_PREEMPT` (`0x2634`) in GK104 channel mode (12-bit channel ID
/// in `[11:0]`, bit 24 = `0`; TSG preemption bit 24 = `1` was added in GK110).
pub const fn encode_channel_preempt(chid: u32) -> u32 {
    chid & 0x0fff
}

/// Encodes GK104 `NV_PCCSR_CHANNEL` (`0x800004 + 8*ch`) 4-bit runlist field `[19:16]`.
pub const fn encode_ccsr_runlist_bits(ccsr_hi: u32, runlist: u32) -> u32 {
    (ccsr_hi & !0x000f_0000) | ((runlist & 0xf) << 16)
}

/// Sets the low 30 bits (`0x3fff_ffff`) in `PFIFO_ENG_TIMEOUT_REG` (`0x002a04`)
/// while preserving bits `31:30`, delegating to
/// [`crate::fifo::kepler_pfifo_2a04::set_pfifo_2a04_low30_word`].
pub const fn pfifo_eng_timeout_init(old: u32) -> u32 {
    set_pfifo_2a04_low30_word(old)
}

/// Clears bits `[28]` and `[8]` (`0x1000_0100`) in `NV_PPBDMA_PTR_CTL` (`0x04013c + i*0x2000`).
pub const fn pbdma_ptr_ctl_init(old: u32) -> u32 {
    old & !0x1000_0100
}

/// Translates a Volta-style RAMFC/instance-block 32-bit write to GK104 layout
/// (`nouveau` `nvkm/engine/fifo/gk104.c` `gk104_chan_ramfc_write`, reconciled
/// with the 470.256.02-derived [`crate::fifo::kepler_ramfc`] builder for `0xac`
/// and `0xb8`).
pub const fn translate_ramfc_write(offset: u32, mut val: u32) -> RamfcWriteAction {
    match offset {
        0x200 => {
            // Kepler MMU v1 does not use Pascal+/Volta PDB_VER2 (bit 10)
            // or the GM20x per-VAS 64 KiB big-page flag (bit 11).
            val &= !((1 << 10) | (1 << 11));
            RamfcWriteAction::Write {
                value: val,
                extra: None,
            }
        }
        0xac => {
            // stock divergence SD-5358: `nouveau` writes `0x1f` here; this clears
            // only Volta's `0x20000` bit and keeps the other bits. Not REA-verified
            // against 470.256.02.
            RamfcWriteAction::Write {
                value: val & !0x0002_0000,
                extra: None,
            }
        }
        0xfc => {
            // GK104 RAMFC RUNLIST_TIMESLICE (enable + timeout 0x10).
            RamfcWriteAction::Write {
                value: 0x1000_0010,
                extra: None,
            }
        }
        0x94 => {
            // Follow GPFIFO setup with GK104 NV_PPBDMA_FORMATS (+0x9c).
            // stock divergence SD-5358: `nouveau` also writes `0xb8 = 0xf800_0000`;
            // this omits it. Not REA-verified against 470.256.02.
            RamfcWriteAction::Write {
                value: val,
                extra: Some((0x9c, 0x0000_0100)),
            }
        }
        0xe4 => {
            // stock divergence SD-5358: `nouveau` writes `0x20` for a privileged channel
            // or `0`; this forces `0` so root-launched user CUDA channels never receive
            // hardware privilege. Not REA-verified against 470.256.02.
            RamfcWriteAction::Write {
                value: 0,
                extra: None,
            }
        }
        0xe8 => {
            // `gk104_chan_ramfc_write` writes the 12-bit hardware channel ID.
            RamfcWriteAction::Write {
                value: val & 0x0fff,
                extra: None,
            }
        }
        // `gk104_chan_ramfc_write` does not write `0xf4`; `0x218..` are Volta-only.
        0xf4 | 0x218 | 0x220 | 0x224 => RamfcWriteAction::Skip,
        o if o >= 0x2a0 => RamfcWriteAction::Skip,
        _ => RamfcWriteAction::Write {
            value: val,
            extra: None,
        },
    }
}

/// Returns `true` when `offset` is a Volta-only instance-block field ignored by
/// instance-block modification on GK104.
pub const fn skip_instance_modify(offset: u32) -> bool {
    offset == 0x218
}

/// `(bar0_offset, value)` register writes to quiet unrelated Kepler interrupt sources
/// and route only `PGRAPH` (`0x1000`) through `NV_PMC_INTR_MSK_0` (`0x640`) before
/// arming PCI-MSI/INTx. Uses EVO v2.1 (`0x9170`) display interrupt-enable offsets.
pub const fn kepler_irq_init_writes() -> [(u32, u32); 8] {
    [
        (PMC_INTR_EN_0_REG, 0),
        (PMC_INTR_MSK_0_REG, PMC_BIT_PGRAPH),
        (PBUS_INTR_EN_0_REG, 0),
        (PBUS_INTR_0_REG, u32::MAX),
        (PFIFO_INTR_EN_0_REG, 0),
        (PTIMER_INTR_EN_0_REG, 0),
        (NV_PDISP_DSI_RM_INTR_EN0_SV, 0),
        (NV_PDISP_DSI_RM_INTR_EN0_AWAKEN, 0),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pfifo_reset_and_mmu_v1_helpers_toggle_exact_bits() {
        assert_eq!(pfifo_reset_pair(0xfc37_b1ff), (0xfc37_b0ff, 0xfc37_b1ff));
        assert_eq!(mmu_v1_enable_64k_big_page(0x0020_8000), 0x0020_8001);
        assert_eq!(encode_channel_preempt(0x1005), 0x0005);
        assert_eq!(encode_channel_preempt(7) & 0x0100_0000, 0);
        assert_eq!(encode_ccsr_runlist_bits(0x800f_0400, 2), 0x8002_0400);
        assert_eq!(encode_ccsr_runlist_bits(0x8000_0400, 0x13), 0x8003_0400);
    }

    #[test]
    fn ramfc_translation_handles_kepler_differences() {
        assert_eq!(
            translate_ramfc_write(0x200, 0x0000_1c01),
            RamfcWriteAction::Write {
                value: 0x0000_1001,
                extra: None,
            }
        );
        assert_eq!(
            translate_ramfc_write(0x200, 0x0000_0401),
            RamfcWriteAction::Write {
                value: 0x0000_0001,
                extra: None,
            }
        );
        assert_eq!(
            translate_ramfc_write(0xac, 0x0002_0000),
            RamfcWriteAction::Write {
                value: 0,
                extra: None,
            }
        );
        assert_eq!(
            translate_ramfc_write(0xac, 0x0002_1234),
            RamfcWriteAction::Write {
                value: 0x1234,
                extra: None,
            }
        );
        assert_eq!(
            translate_ramfc_write(0xfc, 0),
            RamfcWriteAction::Write {
                value: 0x1000_0010,
                extra: None,
            }
        );
        assert_eq!(
            translate_ramfc_write(0x94, 0x1234),
            RamfcWriteAction::Write {
                value: 0x1234,
                extra: Some((0x9c, 0x0000_0100)),
            }
        );
        assert_eq!(
            translate_ramfc_write(0xe4, 0x20),
            RamfcWriteAction::Write {
                value: 0,
                extra: None,
            }
        );
        assert_eq!(
            translate_ramfc_write(0xe8, 0xf02a),
            RamfcWriteAction::Write {
                value: 0x002a,
                extra: None,
            }
        );
        for skipped in [0xf4, 0x218, 0x220, 0x224, 0x2a0, 0x300] {
            assert_eq!(
                translate_ramfc_write(skipped, 1),
                RamfcWriteAction::Skip,
                "offset {skipped:#x}"
            );
        }
        // Pass-through boundaries just before 0x2a0 and at 0x000.
        for pass in [0x000, 0x29c] {
            assert_eq!(
                translate_ramfc_write(pass, 0xdead_beef),
                RamfcWriteAction::Write {
                    value: 0xdead_beef,
                    extra: None,
                }
            );
        }
        assert!(skip_instance_modify(0x218));
        assert!(!skip_instance_modify(0x200));
    }

    #[test]
    fn pfifo_eng_timeout_and_pbdma_ptr_ctl_helpers_mask_expected_bits() {
        assert_eq!(pfifo_eng_timeout_init(0), 0x3fff_ffff);
        assert_eq!(pfifo_eng_timeout_init(0x4000_0000), 0x7fff_ffff);
        assert_eq!(pfifo_eng_timeout_init(0x8000_0000), 0xbfff_ffff);
        assert_eq!(pfifo_eng_timeout_init(0xc000_0000), 0xffff_ffff);
        assert_eq!(pbdma_ptr_ctl_init(0x1234_5100), 0x0234_5000);
    }

    #[test]
    fn kepler_irq_init_masks_only_pgraph_and_uses_evo_v21_disp_offsets() {
        let writes = kepler_irq_init_writes();
        assert_eq!(
            writes,
            [
                (0x0000_0140, 0),
                (0x0000_0640, 0x0000_1000),
                (0x0000_1140, 0),
                (0x0000_1100, u32::MAX),
                (0x0000_2140, 0),
                (0x0000_9140, 0),
                (NV_PDISP_DSI_RM_INTR_EN0_SV, 0),
                (NV_PDISP_DSI_RM_INTR_EN0_AWAKEN, 0),
            ]
        );
        assert_eq!(PMC_BIT_PGRAPH, 0x0000_1000);
    }
}
