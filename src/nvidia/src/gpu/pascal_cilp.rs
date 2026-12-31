//! Compute instruction-level preemption (CILP) for the Tesla P100 (GP100) signed Pascal runtime,
//! behind the opt-in module parameter `gp100_cilp` (default 0 = off).
//!
//! Pure helper library only: no hardware accesses, no callers, and the module parameter itself
//! lands with the kernel hooks. It is the shared vocabulary for the channel mode request, the
//! per-TSG MAIN image setup and teardown notes, and the FECS `CTXSW_INTR1` clear.
//!
//! What the public sources say a Pascal kernel driver does for CILP of a compute context (nvgpu
//! for gp10b, <https://github.com/OE4T/linux-nvgpu>, branch `patches-rel-36`):
//! - It writes `CILP` (2) to the compute preemption word of the context's MAIN image
//!   (`gp10b_ctxsw_prog_set_compute_preemption_mode_cilp`, `hal/gr/ctxsw_prog/ctxsw_prog_gp10b.c`;
//!   offset 0x84, CTA = 1, CILP = 2 in `include/nvgpu/hw/gp10b/hw_ctxsw_prog_gp10b.h`).
//! - It allocates no buffer for it: the preempt, spill, beta CB, page pool and RTV buffers are
//!   allocated and their pointers (MAIN 0x68 among them) written only for graphics preemption
//!   (GFXP): `nvgpu_gr_obj_ctx_set_graphics_preemption_mode` and
//!   `nvgpu_gr_obj_ctx_update_ctxsw_preemption_mode` (`common/gr/obj_ctx.c`),
//!   `nvgpu_gr_ctx_alloc_ctx_preemption_buffers` (`common/gr/ctx.c`, "Skip allocating the gfxp
//!   preemption buffers if GFXP mode is not set").
//! - It zeroes the MAIN save-operation counters of a new context (WFI 0xd0, CTA 0xd4, GFXP 0xd8,
//!   CILP 0xdc; `gp10b_ctxsw_prog_init_ctxsw_hdr_data`). Here they also serve as the proof that
//!   FECS really saved this context at instruction level.
//! - The FECS "CILP save done" host interrupt (`HOST_INT_STATUS` 0x409c18 bit 1, cleared by
//!   writing bit 1 of 0x409c20) is raised only after the driver asked FECS for it (debugger
//!   path, `gr_gp10b_set_cilp_preempt_pending`); `gp10b_gr_intr_handle_fecs_error`
//!   (`hal/gr/intr/gr_intr_gp10b_fusa.c`) clears it. This runtime never asks; if it fires anyway
//!   it is cleared the same way and counted.
//!
//! Stock 580.178.04 GP100 verification (`[A]` static REA of `nv-kernel.o_binary`, SHA-256
//! `5269a23f...6f4b`): `_nv006052rm(architecture 0x13, implementation 0)` maps GP100 to chip
//! index `0x1d`. For that selector the Graphics binders `_nv005887rm` and `_nv005888rm` install:
//! - slot +0xe08 = `_nv033715rm`, which writes the per-context graphics and compute preemption
//!   modes to MAIN +0x80/+0x84 (`0x66d79a`/`0x66d7a1`) and rejects values above 2; `_nv005887rm`
//!   also installs slot +0xdf8 = `_nv033514rm`, the `0x20801210` body that calls +0xe08 under a
//!   group disable/preempt bracket;
//! - slot +0x10f0 = `_nv033192rm`, which zeroes MAIN +0xd0..=0xdc (`0x670c7f`..`0x670c9d`);
//! - slot +0x1120 = `_nv032894rm`, which reads MAIN +0xd0..=0xdc (`0x6711d5`..`0x6711f0`) and
//!   clears them on request (`0x671220`..`0x67123e`).
//!
//! The FECS offsets are also stock-verified on GP100 (`[A]`): `_nv032475rm` (Graphics slot
//! +0x1e0 for both GP100 and GV100) reads `0x409c18` (`0x66aab8`), tests bit `0x2` and clears it
//! by writing `0x2` to `0x409c20` (`0x66ab03`/`0x66ab23`), and clears bit `0x1` with `0x1`
//! (`0x66ac19`/`0x66ac31`). `_nv032696rm` reads `0x400100` and tests bit `0x80000` (`0x65c615`).
//! The bit names and positions are nvgpu's (`CTXSW_INTR1` = `1 << 1`,
//! `gr_fecs_host_int_status_r`/`gr_fecs_host_int_clear_r`).
//!
//! The clone path must still verify each write and read back, and fall back to a verified CTA if
//! CILP does not take.
//!
//! ## `0x84` and the cloned-context header
//!
//! `gr_golden::gp100::CLONED_CONTEXT_HEADER` carries `(0x84, 1)` (CTA) for a copied per-TSG MAIN
//! image. That header must not stay a second uncoordinated writer of the compute preemption word:
//! the clone path must write the effective mode from [`main_compute_mode`] (CILP only when
//! [`cilp_allowed`], else CTA) to `0x84` after the header, verify the readback, and fall back to
//! a verified CTA when CILP does not take.
//!
//! Everything here is pure; the kernel/engine hooks in later slices do the register accesses.

use crate::gpu::bar0_poll::is_pri_fault_word;
use crate::gpu::cilp_preempt::ComputePreemptMode;

/// MAIN image `compute_preemption_options` ([A] stock 580.178.04 `_nv033715rm` writes it at
/// `0x66d7a1`; nvgpu `hw_ctxsw_prog_gp10b.h`).
pub const MAIN_COMPUTE_PREEMPTION_OPTIONS: u64 = 0x84;
/// MAIN image `num_wfi_save_ops` ([A] stock 580.178.04 `_nv033192rm` zeroes it at `0x670c7f`).
pub const MAIN_NUM_WFI_SAVE_OPS: u64 = 0xd0;
/// MAIN image `num_cta_save_ops` ([A] stock 580.178.04 `_nv033192rm` zeroes it at `0x670c89`).
pub const MAIN_NUM_CTA_SAVE_OPS: u64 = 0xd4;
/// MAIN image `num_gfxp_save_ops` ([A] stock 580.178.04 `_nv033192rm` zeroes it at `0x670c93`).
pub const MAIN_NUM_GFXP_SAVE_OPS: u64 = 0xd8;
/// MAIN image `num_cilp_save_ops` ([A] stock 580.178.04 `_nv033192rm` zeroes it at `0x670c9d`).
pub const MAIN_NUM_CILP_SAVE_OPS: u64 = 0xdc;
/// The counters `gp10b_ctxsw_prog_init_ctxsw_hdr_data` zeroes, in that order; stock 580.178.04
/// `_nv033192rm` zeroes the same four on GP100, and `_nv032894rm` reads/clears them.
pub const MAIN_SAVE_OP_COUNTERS: [u64; 4] = [
    MAIN_NUM_WFI_SAVE_OPS,
    MAIN_NUM_CTA_SAVE_OPS,
    MAIN_NUM_GFXP_SAVE_OPS,
    MAIN_NUM_CILP_SAVE_OPS,
];

/// `NV_PGRAPH_INTR` (`0x40_0100`), the PGRAPH summary status and acknowledge word ([A] stock
/// 580.178.04 `_nv032696rm` reads it and tests bit `0x80000` at `0x65c615`).
pub const PGRAPH_INTR: u32 = 0x40_0100;
/// `NV_PGRAPH_PRI_FECS_HOST_INT_STATUS` ([A] stock 580.178.04 `_nv032475rm` reads it at
/// `0x66aab8`; nvgpu `gr_fecs_host_int_status_r`).
pub const FECS_HOST_INT_STATUS: u32 = 0x40_9c18;
/// `NV_PGRAPH_PRI_FECS_HOST_INT_CLEAR` ([A] stock 580.178.04 `_nv032475rm` writes it at
/// `0x66ab23` and `0x66ac31`; nvgpu `gr_fecs_host_int_clear_r`).
pub const FECS_HOST_INT_CLEAR: u32 = 0x40_9c20;
/// `CTXSW_INTR1`, "a CILP ctxsw save has finished" (status bit and clear bit alike; [A] stock
/// `_nv032475rm` clears status bit `0x2` by writing `0x2` to `FECS_HOST_INT_CLEAR`).
pub const FECS_HOST_INT_CTXSW_INTR1: u32 = 1 << 1;
/// `NV_PGRAPH_INTR_FECS_ERROR`, bit 19 of [`PGRAPH_INTR`], the PGRAPH summary bit of the FECS
/// host interrupts ([A] stock 580.178.04 `_nv032696rm` tests it as `0x80000`).
pub const PGRAPH_INTR_FECS_ERROR: u32 = 1 << 19;

/// Bring-up note: a context's MAIN save counters at teardown, `cilp << 16 | cta` (each
/// saturated to 16 bits).
pub const NOTE_CILP_SAVES: u32 = 0x4349_0010;
/// Bring-up note: the same context's `mode << 16 | wfi` (mode = the 0x84 word read back).
pub const NOTE_CILP_MODE_WFI: u32 = 0x4349_0011;
/// Bring-up note: writing CILP to a MAIN failed; the context runs CTA (value: what failed,
/// 1 = the CILP word, 2 = the CTA word after it too).
pub const NOTE_CILP_FALLBACK: u32 = 0x4349_0012;
/// Bring-up note: the save counters of a new context could not be zeroed (value: offset).
pub const NOTE_CILP_COUNTERS: u32 = 0x4349_0013;
/// Bring-up note: FECS raised CTXSW_INTR1 (CILP save done) and it was cleared (value: count).
pub const NOTE_CILP_FECS_INTR1: u32 = 0x4349_0014;
/// Teardown counter notes per engine activation; later contexts are counted only.
pub const NOTE_CILP_TEARDOWN_LIMIT: u32 = 32;

/// The compute mode a Pascal `SET_CTXSW_PREEMPTION_MODE` word asks for (`cilpPreemptMode`:
/// WFI 0, CTA 1, CILP 2; `ctrl2080gr.h`). The word is decoded and validated here; the CILP-to-CTA
/// fallback when `cilp_allowed` is false comes from [`main_compute_mode`]. `None`: not a compute
/// mode.
pub const fn requested_compute_mode(word: u32, cilp_allowed: bool) -> Option<ComputePreemptMode> {
    let mode = match word {
        0 => ComputePreemptMode::Wfi,
        1 => ComputePreemptMode::Cta,
        2 => ComputePreemptMode::Cilp,
        _ => return None,
    };
    Some(main_compute_mode(mode, cilp_allowed))
}

/// The mode a MAIN image gets for `mode`: CILP only when `cilp_allowed`, else CTA.
pub const fn main_compute_mode(mode: ComputePreemptMode, cilp_allowed: bool) -> ComputePreemptMode {
    match mode {
        ComputePreemptMode::Cilp if !cilp_allowed => ComputePreemptMode::Cta,
        other => other,
    }
}

/// Whether `gp100_cilp` turns CILP on for this engine: the parameter is non-zero, the chip is a
/// GP100 and the signed Pascal graphics owner runs it.
pub const fn cilp_allowed(param: u32, is_gp100: bool, pascal_graphics: bool) -> bool {
    param != 0 && is_gp100 && pascal_graphics
}

/// The two teardown note values: `(cilp << 16 | cta, mode << 16 | wfi)`, each field saturated to
/// 16 bits. `None` for a counter that could not be read gives 0xffff.
pub fn teardown_note_values(
    mode: Option<u32>,
    wfi: Option<u32>,
    cta: Option<u32>,
    cilp: Option<u32>,
) -> (u32, u32) {
    let field = |v: Option<u32>| v.map_or(0xffff, |v| v.min(0xffff));
    (
        (field(cilp) << 16) | field(cta),
        (field(mode) << 16) | field(wfi),
    )
}

/// What the GR interrupt service does for a `PGRAPH_INTR` value with CILP on: `Some(bits)` when
/// FECS_ERROR is set and the FECS host status shows CTXSW_INTR1; `bits` is the value to write to
/// `FECS_HOST_INT_CLEAR`. Anything else in the host status is left to the existing path. A failed
/// or PRI-faulted `gr_intr` or host-status read (see [`is_pri_fault_word`]) clears nothing.
pub const fn fecs_intr1_clear(gr_intr: u32, host_status: u32) -> Option<u32> {
    if !is_pri_fault_word(gr_intr)
        && !is_pri_fault_word(host_status)
        && gr_intr & PGRAPH_INTR_FECS_ERROR != 0
        && host_status & FECS_HOST_INT_CTXSW_INTR1 != 0
    {
        Some(FECS_HOST_INT_CTXSW_INTR1)
    } else {
        None
    }
}

/// The PGRAPH bits worth an error line once a CTXSW_INTR1 was cleared: FECS_ERROR is dropped
/// only when INTR1 was the only FECS host bit (`host_status` read before the clear) and neither
/// read is a PRI-fault word (see [`is_pri_fault_word`]). A failed read (`u32::MAX`), PRI-fault
/// word, zero or any other host bit keeps `gr_intr` unchanged.
pub const fn gr_bits_after_intr1(gr_intr: u32, host_status: u32) -> u32 {
    if !is_pri_fault_word(gr_intr)
        && !is_pri_fault_word(host_status)
        && host_status == FECS_HOST_INT_CTXSW_INTR1
    {
        gr_intr & !PGRAPH_INTR_FECS_ERROR
    } else {
        gr_intr
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ComputePreemptMode::{Cilp, Cta, Wfi};

    #[test]
    fn header_offsets_match_nvgpu_gp10b() {
        assert_eq!(MAIN_COMPUTE_PREEMPTION_OPTIONS, 0x84);
        assert_eq!(MAIN_SAVE_OP_COUNTERS, [0xd0, 0xd4, 0xd8, 0xdc]);
        // The save counters and the compute-mode word are distinct aligned words. The GP100
        // cloned header's `(0x84, 1)` word must be overwritten by the verified effective mode
        // (module docs), never left as a second uncoordinated writer.
        assert_eq!(MAIN_COMPUTE_PREEMPTION_OPTIONS & 3, 0);
        for off in MAIN_SAVE_OP_COUNTERS {
            assert_eq!(off & 3, 0);
            assert_ne!(off, MAIN_COMPUTE_PREEMPTION_OPTIONS);
        }
        assert_eq!(Wfi as u32, 0);
        assert_eq!(Cta as u32, 1);
        assert_eq!(Cilp as u32, 2);
        assert_eq!(PGRAPH_INTR, 0x400100);
        assert_eq!(PGRAPH_INTR_FECS_ERROR, 1 << 19);
        assert_eq!(FECS_HOST_INT_STATUS, 0x409c18);
        assert_eq!(FECS_HOST_INT_CLEAR, 0x409c20);
        assert_eq!(FECS_HOST_INT_CTXSW_INTR1, 0x2);
    }

    #[test]
    fn parameter_off_keeps_the_cta_fallback() {
        assert_eq!(requested_compute_mode(0, false), Some(Wfi));
        assert_eq!(requested_compute_mode(1, false), Some(Cta));
        assert_eq!(requested_compute_mode(2, false), Some(Cta));
        assert_eq!(requested_compute_mode(3, false), None);
        assert_eq!(requested_compute_mode(u32::MAX, false), None);
        assert_eq!(main_compute_mode(Cilp, false), Cta);
        assert_eq!(main_compute_mode(Cta, false), Cta);
        assert_eq!(main_compute_mode(Wfi, false), Wfi);
    }

    #[test]
    fn parameter_on_passes_cilp_through() {
        assert_eq!(requested_compute_mode(2, true), Some(Cilp));
        assert_eq!(requested_compute_mode(1, true), Some(Cta));
        assert_eq!(requested_compute_mode(0, true), Some(Wfi));
        assert_eq!(requested_compute_mode(7, true), None);
        assert_eq!(requested_compute_mode(u32::MAX, true), None);
        assert_eq!(main_compute_mode(Cilp, true), Cilp);
        assert_eq!(main_compute_mode(Cta, true), Cta);
        assert_eq!(main_compute_mode(Wfi, true), Wfi);
    }

    #[test]
    fn only_gp100_with_the_parameter_and_the_pascal_owner() {
        assert!(cilp_allowed(1, true, true));
        assert!(cilp_allowed(7, true, true));
        assert!(!cilp_allowed(0, true, true));
        assert!(!cilp_allowed(1, false, true));
        assert!(!cilp_allowed(1, true, false));
    }

    #[test]
    fn teardown_values_pack_and_saturate() {
        let (saves, mode_wfi) = teardown_note_values(Some(2), Some(1), Some(3), Some(40));
        assert_eq!(saves, 40 << 16 | 3);
        assert_eq!(mode_wfi, 2 << 16 | 1);
        let big = Some(0x1_0000);
        let (saves, mode_wfi) = teardown_note_values(Some(2), big, big, Some(5));
        assert_eq!(saves, 5 << 16 | 0xffff);
        assert_eq!(mode_wfi, 2 << 16 | 0xffff);
        let (saves, mode_wfi) = teardown_note_values(None, None, None, None);
        assert_eq!(saves, 0xffff_ffff);
        assert_eq!(mode_wfi, 0xffff_ffff);
    }

    #[test]
    fn fecs_intr1_is_cleared_only_when_it_is_there() {
        assert_eq!(fecs_intr1_clear(0x8_0000, 0x2), Some(0x2));
        assert_eq!(fecs_intr1_clear(0x8_0010, 0x3), Some(0x2));
        assert_eq!(fecs_intr1_clear(0x8_0000, 0x1), None);
        assert_eq!(fecs_intr1_clear(0x10, 0x2), None);
        assert_eq!(fecs_intr1_clear(0x8_0000, u32::MAX), None);
        assert_eq!(fecs_intr1_clear(0x8_0000, 0xbadf_ffff), None);
        assert_eq!(fecs_intr1_clear(0x8_0000, 0xbad0_0000), None);
        assert_eq!(fecs_intr1_clear(u32::MAX, 0x2), None);
        assert_eq!(fecs_intr1_clear(0xbadf_ffff, 0x2), None);
        assert_eq!(gr_bits_after_intr1(0x8_0010, 0x2), 0x10);
        assert_eq!(gr_bits_after_intr1(0x8_0010, 0x8_0002), 0x8_0010);
        assert_eq!(gr_bits_after_intr1(0x8_0010, 0), 0x8_0010);
        assert_eq!(gr_bits_after_intr1(0x8_0010, u32::MAX), 0x8_0010);
    }

    #[test]
    fn gr_bits_after_intr1_keeps_pri_fault_words() {
        assert_eq!(
            gr_bits_after_intr1(0xbadf_ffff, FECS_HOST_INT_CTXSW_INTR1),
            0xbadf_ffff
        );
        assert_eq!(
            gr_bits_after_intr1(u32::MAX, FECS_HOST_INT_CTXSW_INTR1),
            u32::MAX
        );
        assert_eq!(
            gr_bits_after_intr1(0xbad0_0000, FECS_HOST_INT_CTXSW_INTR1),
            0xbad0_0000
        );
        assert_eq!(gr_bits_after_intr1(0x8_0010, 0xbadf_ffff), 0x8_0010);
        assert_eq!(gr_bits_after_intr1(0x8_0010, u32::MAX), 0x8_0010);
    }
}
