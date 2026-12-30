//! Opt-in clean-room GM107 (Maxwell 1, HAL `0x18`) BLCG and SLCG clock gating.
//!
//! Register tables match stock `580.178.04` `_nv005982rm` (`0xc193ce`):
//! - `GPU+0x740` (BLCG): `_nv030416rm` (`0x6313c0`), 17 descriptors / 82 rows
//!   at `.data+0x64ca0`.
//! - `GPU+0x748` (SLCG): `_nv030721rm` (`0x631440`), 20 descriptors / 85 rows
//!   at `.data+0x66100`.
//!
//! Pure `#![no_std]`, zero `unsafe`, zero internal allocation: callers supply a
//! pre-allocated `(reg, orig)` save buffer of up to [`MAX_GM107_CG_REGS`] slots.
//! Every non-faulting baseline is recorded before writing, and teardown restores
//! all saved registers in reverse order.

use crate::gpu::hbm_clock::is_bus_error;
use crate::gpu::registers::RegisterIo;

/// Maximum number of saved `(reg, orig)` entries across all GM107 BLCG + SLCG rows.
pub const MAX_GM107_CG_REGS: usize = 167;

/// Opt-in GM107 BLCG/SLCG operating mode (`gm107_cg` module parameter).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gm107CgMode {
    /// Disabled (default): zero register reads or writes.
    Off,
    /// BLCG only (17 tables / 82 rows).
    BlcgOnly,
    /// Active core compute/memory/bus BLCG + SLCG (skips NVDEC, NVENC, HDA/aux, PMU).
    ActiveCore,
    /// All powered GM107 BLCG + SLCG tables (PRI-faulting engines are skipped safely).
    AllPowered,
}

impl Gm107CgMode {
    pub const fn from_param(value: u32) -> Option<Self> {
        match value {
            0 => Some(Self::Off),
            1 => Some(Self::BlcgOnly),
            2 => Some(Self::ActiveCore),
            3 => Some(Self::AllPowered),
            _ => None,
        }
    }

    pub const fn includes_slcg(self) -> bool {
        matches!(self, Self::ActiveCore | Self::AllPowered)
    }

    pub const fn writes_hardware(self) -> bool {
        !matches!(self, Self::Off)
    }
}

/// Summary of applied and skipped GM107 BLCG/SLCG writes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Gm107CgSummary {
    pub blcg_applied: u16,
    pub slcg_applied: u16,
    pub skipped: u16,
    pub saved_len: usize,
}

/// Returns `false` for auxiliary engines that may be unpowered or idle-gated
/// independently of core compute/memory operation (NVDEC, NVENC, HDA/aux, PMU).
pub const fn is_active_core_ident(ident: u32) -> bool {
    !matches!(ident, 0x0008_4000 | 0x001c_8000 | 0x001b_0000 | 0x0010_a000)
}

/// Exact GM107 (HAL `0x18`) BLCG descriptors from `580.178.04` `_nv030416rm`
/// (`.data+0x64ca0`, 17 descriptors / 82 `(reg, prod)` pairs).
pub const GM107_BLCG: &[(u32, &[(u32, u32)])] = &[
    (0x0000_1000, &[(0x0000_1c00, 0x0000_0042)]),
    (0x0010_4000, &[(0x0010_4f24, 0x0000_0042)]),
    (0x0010_6000, &[(0x0010_6f24, 0x0000_0042)]),
    (
        0x0010_0000,
        &[
            (0x0010_0d10, 0x0000_c242),
            (0x0010_0d30, 0x0000_c242),
            (0x0010_0d3c, 0x0000_0242),
            (0x0010_0d48, 0x0000_c242),
            (0x0010_0c98, 0x0000_0242),
        ],
    ),
    (0x0010_f000, &[(0x0010_f000, 0x0000_0043)]),
    (0x0000_2000, &[(0x0000_26a4, 0x0000_c242)]),
    (
        0x0040_0002,
        &[
            (0x0041_a890, 0x0000_0042),
            (0x0041_a8b0, 0x0000_007f),
            (0x0041_8c70, 0x0000_4044),
            (0x0041_8cf0, 0x0000_4044),
            (0x0041_9020, 0x0000_4042),
            (0x0041_9038, 0x0000_0042),
            (0x0041_8898, 0x0000_0042),
            (0x0041_9a40, 0x0000_4042),
            (0x0041_9a48, 0x0000_4042),
            (0x0041_9a50, 0x0000_4042),
            (0x0041_9a58, 0x0000_4042),
            (0x0041_9a60, 0x0000_4042),
            (0x0041_9a68, 0x0000_4042),
            (0x0041_9a70, 0x0000_4042),
            (0x0041_9a78, 0x0000_4042),
            (0x0041_9a80, 0x0000_4042),
            (0x0041_9cd4, 0x0000_0002),
            (0x0041_9cdc, 0x0000_0002),
            (0x0041_9c70, 0x0000_4045),
            (0x0041_9fd0, 0x0000_0044),
            (0x0041_9fd8, 0x0000_0045),
            (0x0041_9fe0, 0x0000_0044),
            (0x0041_9fe8, 0x0000_0042),
            (0x0041_9ff0, 0x0000_0045),
            (0x0041_9ff8, 0x0000_0002),
            (0x0041_9f90, 0x0000_0002),
        ],
    ),
    (
        0x0040_0003,
        &[
            (0x0041_8500, 0x0000_4044),
            (0x0041_8608, 0x0000_4042),
            (0x0041_8688, 0x0000_4042),
            (0x0041_8718, 0x0000_0042),
            (0x0041_8828, 0x0000_0044),
            (0x0041_8bbc, 0x0000_4042),
            (0x0041_8970, 0x0000_4042),
            (0x0041_8d70, 0x0000_4044),
            (0x0041_8f0c, 0x0000_4044),
            (0x0041_8e0c, 0x0000_4044),
            (0x0041_9868, 0x0000_0042),
            (0x0041_be28, 0x0000_0042),
            (0x0041_bfe8, 0x0000_4044),
            (0x0041_bed0, 0x0000_4044),
        ],
    ),
    (
        0x0040_0001,
        &[
            (0x0040_78c0, 0x0000_0042),
            (0x0040_6000, 0x0000_4044),
            (0x0040_5860, 0x0000_4042),
            (0x0040_590c, 0x0000_4044),
            (0x0040_8040, 0x0000_4044),
            (0x0040_8810, 0x0000_4042),
            (0x0040_8818, 0x0000_4042),
            (0x0040_8a80, 0x0000_4042),
            (0x0040_8a88, 0x0000_4042),
            (0x0040_8a90, 0x0000_4042),
            (0x0040_8a98, 0x0000_4042),
            (0x0040_8aa0, 0x0000_4042),
            (0x0040_8aa8, 0x0000_4042),
            (0x0040_89a8, 0x0000_4042),
            (0x0040_89b0, 0x0000_0042),
            (0x0040_89b8, 0x0000_4042),
        ],
    ),
    (
        0x0040_0000,
        &[
            (0x0040_41f0, 0x0000_4046),
            (0x0040_9890, 0x0000_0045),
            (0x0040_98b0, 0x0000_007f),
            (0x0040_7000, 0x0000_4041),
            (0x0040_5bf0, 0x0000_4044),
        ],
    ),
    (
        0x0014_0000,
        &[
            (0x0017_e030, 0x0000_0044),
            (0x0017_e040, 0x0000_0044),
            (0x0017_e3e0, 0x0000_0044),
            (0x0017_e3c8, 0x0000_0044),
        ],
    ),
    (0x0008_b000, &[(0x0008_e000, 0x0000_004f)]),
    (0x0000_0000, &[(0x0008_84e8, 0x0000_0044)]),
    (0x0008_4000, &[(0x0008_4660, 0x0000_0042)]),
    (0x001c_8000, &[(0x001c_8f20, 0x0000_4042)]),
    (0x0010_a000, &[(0x0010_aa70, 0x0000_0002)]),
    (
        0x0013_b000,
        &[(0x0013_c820, 0x0001_007f), (0x0013_cbe0, 0x0000_0042)],
    ),
];

/// Exact GM107 (HAL `0x18`) SLCG descriptors from `580.178.04` `_nv030721rm`
/// (`.data+0x66100`, 20 descriptors / 85 `(reg, prod, disabled)` triples).
pub const GM107_SLCG: &[(u32, &[(u32, u32, u32)])] = &[
    (0x0000_1000, &[(0x0000_1c04, 0x0000_0000, 0x0000_01fe)]),
    (0x0010_4000, &[(0x0010_4f28, 0x0000_0040, 0x0000_07fe)]),
    (0x0010_6000, &[(0x0010_6f28, 0x0000_0040, 0x0000_07fe)]),
    (
        0x0010_c000,
        &[
            (0x0010_e07c, 0x0000_0000, 0x0000_0007),
            (0x0010_e17c, 0x0000_0000, 0x0000_0007),
        ],
    ),
    (
        0x0010_0000,
        &[
            (0x0010_0d14, 0x0000_0000, 0x001f_fffe),
            (0x0010_0c9c, 0x0000_0000, 0x0000_01fe),
        ],
    ),
    (0x0010_f000, &[(0x0010_f280, 0x0000_0000, 0x0000_00ff)]),
    (0x0000_2000, &[(0x0000_26ac, 0x0000_0100, 0x0001_fffe)]),
    (
        0x0040_0002,
        &[
            (0x0041_a894, 0x0000_0000, 0x0003_fffe),
            (0x0041_8c74, 0xffff_ffc0, 0xffff_fffe),
            (0x0041_8cf4, 0xffff_fffe, 0xffff_fffe),
            (0x0041_9024, 0x0000_01fe, 0x0000_01fe),
            (0x0041_889c, 0x0000_0000, 0x0000_01fe),
            (0x0041_9d64, 0x0000_0000, 0x0000_01ff),
            (0x0041_9a44, 0x0000_0000, 0x0000_000e),
            (0x0041_9a4c, 0x0000_0000, 0x0000_01fe),
            (0x0041_9a54, 0x0000_0000, 0x0000_003e),
            (0x0041_9a5c, 0x0000_0000, 0x0000_000e),
            (0x0041_9a64, 0x0000_0000, 0x0000_01fe),
            (0x0041_9a6c, 0x0000_0000, 0x0000_000e),
            (0x0041_9a74, 0x0000_0000, 0x0000_000e),
            (0x0041_9a7c, 0x0000_0000, 0x0000_003e),
            (0x0041_9a84, 0x0000_0000, 0x0000_000e),
            (0x0041_9cd8, 0x0000_0000, 0x001f_fffe),
            (0x0041_9ce0, 0x0000_0000, 0x001f_fffe),
            (0x0041_9c74, 0x0000_001e, 0x0000_001e),
            (0x0041_9fd4, 0x0000_0000, 0x0003_fffe),
            (0x0041_9fdc, 0x0000_0000, 0xffff_fffe),
            (0x0041_9fe4, 0x0000_0000, 0x0000_000e),
            (0x0041_9ff4, 0x0000_0000, 0x0000_3ffe),
            (0x0041_9ffc, 0x0000_0000, 0x0001_fffe),
        ],
    ),
    (
        0x0040_0003,
        &[
            (0x0041_8504, 0x0001_fffe, 0x0001_fffe),
            (0x0041_860c, 0x0000_0000, 0x0000_01fe),
            (0x0041_868c, 0x0000_0000, 0x0000_001e),
            (0x0041_871c, 0x0000_0000, 0x0000_003e),
            (0x0041_8388, 0x0000_0000, 0x0000_0001),
            (0x0041_882c, 0x0000_0000, 0x0001_fffe),
            (0x0041_8bc0, 0x0000_0004, 0x0000_01fe),
            (0x0041_8974, 0x0000_0028, 0x0001_fffe),
            (0x0041_8d74, 0xffff_ffe0, 0xffff_fffe),
            (0x0041_8f10, 0xffff_ffe0, 0xffff_fffe),
            (0x0041_8e10, 0xffff_fffe, 0xffff_fffe),
            (0x0041_986c, 0x0000_1fc4, 0x00ff_fffe),
            (0x0041_be2c, 0x0413_5fc0, 0xffff_fffe),
            (0x0041_bfec, 0xffff_fff0, 0xffff_fffe),
            (0x0041_bed4, 0xffff_fffe, 0xffff_fffe),
        ],
    ),
    (
        0x0040_0001,
        &[
            (0x0040_78c4, 0x0000_0000, 0x0000_01fe),
            (0x0040_6004, 0x0000_0000, 0x0001_fffe),
            (0x0040_5864, 0x0000_0000, 0x0000_01fe),
            (0x0040_5910, 0xffff_fff0, 0xffff_fffe),
            (0x0040_8044, 0x0000_0000, 0x0000_07fe),
            (0x0040_8814, 0x0000_0000, 0x0001_fffe),
            (0x0040_881c, 0x0000_0000, 0x0001_fffe),
            (0x0040_8a84, 0x0000_0000, 0x0001_fffe),
            (0x0040_8a8c, 0x0000_0000, 0x0001_fffe),
            (0x0040_8a94, 0x0000_0000, 0x0001_fffe),
            (0x0040_8a9c, 0x0000_0000, 0x0001_fffe),
            (0x0040_8aa4, 0x0000_0000, 0x0001_fffe),
            (0x0040_8aac, 0x0000_0000, 0x0001_fffe),
            (0x0040_89ac, 0x0000_0000, 0x0001_fffe),
            (0x0040_8a24, 0x0000_0000, 0x0000_01ff),
        ],
    ),
    (
        0x0040_0000,
        &[
            (0x0040_41f4, 0x0000_0002, 0x03ff_fffe),
            (0x0040_9894, 0x0000_0000, 0x0003_fffe),
            (0x0040_7004, 0x0000_0000, 0x0000_007e),
        ],
    ),
    (
        0x0014_0000,
        &[
            (0x0017_e050, 0x0000_0000, 0xffff_fffe),
            (0x0017_e35c, 0x0000_0000, 0xffff_fffe),
        ],
    ),
    (0x0000_0000, &[(0x0008_84ec, 0x0000_0000, 0x0003_fffe)]),
    (
        0x0008_4000,
        &[
            (0x0008_4664, 0x0000_0000, 0x0000_0002),
            (0x0008_4668, 0x0000_3fff, 0xffff_ffff),
            (0x0008_466c, 0x0080_0000, 0xffff_ffff),
        ],
    ),
    (
        0x001c_8000,
        &[
            (0x001c_8f24, 0x0000_0000, 0x0000_1ffe),
            (0x001c_9200, 0xffff_ffff, 0xffff_ffff),
            (0x001c_9204, 0xffff_ffff, 0xffff_ffff),
            (0x001c_9208, 0xffff_ffff, 0xffff_ffff),
        ],
    ),
    (
        0x001b_0000,
        &[
            (0x001b_e018, 0x0000_01ff, 0x0000_0000),
            (0x001b_c018, 0x0000_01ff, 0x0000_0000),
            (0x001b_c218, 0x0000_01ff, 0x0000_0000),
            (0x001b_8018, 0x0000_01ff, 0x0000_0000),
            (0x001b_4124, 0x0000_0001, 0x0000_0000),
        ],
    ),
    (0x0012_0000, &[(0x0012_00a8, 0x0000_0000, 0x0000_0001)]),
    (0x0010_a000, &[(0x0010_aa74, 0x0000_0a42, 0x0000_7ffe)]),
    (0x0002_0000, &[(0x0002_06b8, 0x0000_0000, 0x0000_000f)]),
    (
        0x0013_b000,
        &[
            (0x0013_c824, 0x0000_0000, 0x7fff_fffe),
            (0x0013_cbe4, 0x0000_0000, 0x1fff_fffe),
        ],
    ),
];

fn apply_entry<I: RegisterIo>(
    io: &mut I,
    reg: u32,
    prod: u32,
    saved_buf: &mut [(u32, u32)],
    saved_len: &mut usize,
    applied: &mut u16,
    skipped: &mut u16,
) {
    if *saved_len >= saved_buf.len() {
        *skipped = skipped.saturating_add(1);
        return;
    }
    let Ok(orig) = io.read32(reg) else {
        *skipped = skipped.saturating_add(1);
        return;
    };
    if is_bus_error(orig) {
        *skipped = skipped.saturating_add(1);
        return;
    }
    if io.write32(reg, prod).is_ok() {
        saved_buf[*saved_len] = (reg, orig);
        *saved_len += 1;
        *applied = applied.saturating_add(1);
    } else {
        *skipped = skipped.saturating_add(1);
    }
}

/// Applies GM107 BLCG and (when requested) SLCG tables, recording every
/// non-faulting original register value into `saved_buf` before writing.
pub fn apply_gm107_cg<I: RegisterIo>(
    io: &mut I,
    mode: Gm107CgMode,
    saved_buf: &mut [(u32, u32)],
) -> Gm107CgSummary {
    let mut summary = Gm107CgSummary::default();
    if !mode.writes_hardware() {
        return summary;
    }
    let core_only = mode == Gm107CgMode::ActiveCore;
    for &(ident, rows) in GM107_BLCG {
        if core_only && !is_active_core_ident(ident) {
            continue;
        }
        for &(reg, prod) in rows {
            apply_entry(
                io,
                reg,
                prod,
                saved_buf,
                &mut summary.saved_len,
                &mut summary.blcg_applied,
                &mut summary.skipped,
            );
        }
    }
    if mode.includes_slcg() {
        for &(ident, rows) in GM107_SLCG {
            if core_only && !is_active_core_ident(ident) {
                continue;
            }
            for &(reg, prod, _disabled) in rows {
                apply_entry(
                    io,
                    reg,
                    prod,
                    saved_buf,
                    &mut summary.saved_len,
                    &mut summary.slcg_applied,
                    &mut summary.skipped,
                );
            }
        }
    }
    summary
}

/// Restores all saved `(reg, orig)` values in exact reverse order and verifies
/// each register reads back `orig`.
/// Returns `(verified_restores, had_failure)`.
pub fn restore_gm107_cg<I: RegisterIo>(io: &mut I, saved: &[(u32, u32)]) -> (u32, bool) {
    let mut restored = 0u32;
    let mut failed = false;
    for &(reg, orig) in saved.iter().rev() {
        if io.write32(reg, orig).is_ok() && io.read32(reg) == Ok(orig) {
            restored = restored.saturating_add(1);
        } else {
            failed = true;
        }
    }
    (restored, failed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nv_rs_abi::NvStatus;

    struct MockCg {
        reads: usize,
        writes: [(u32, u32); MAX_GM107_CG_REGS],
        write_count: usize,
        regs: [(u32, u32); MAX_GM107_CG_REGS],
        reg_count: usize,
        fault_reg: Option<u32>,
        fail_write_reg: Option<u32>,
        mismatch_readback_reg: Option<u32>,
    }

    impl MockCg {
        fn new() -> Self {
            Self {
                reads: 0,
                writes: [(0, 0); MAX_GM107_CG_REGS],
                write_count: 0,
                regs: [(0, 0); MAX_GM107_CG_REGS],
                reg_count: 0,
                fault_reg: None,
                fail_write_reg: None,
                mismatch_readback_reg: None,
            }
        }
    }

    impl RegisterIo for MockCg {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            self.reads += 1;
            if self.fault_reg == Some(offset) {
                return Ok(0xbadf_5040);
            }
            if self.mismatch_readback_reg == Some(offset) {
                return Ok(0xdead_beef);
            }
            for &(reg, val) in &self.regs[..self.reg_count] {
                if reg == offset {
                    return Ok(val);
                }
            }
            Ok(0xa500_0000 ^ offset)
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            if self.fail_write_reg == Some(offset) {
                return Err(NvStatus(0x40));
            }
            if self.write_count < self.writes.len() {
                self.writes[self.write_count] = (offset, value);
            }
            self.write_count += 1;
            for entry in &mut self.regs[..self.reg_count] {
                if entry.0 == offset {
                    entry.1 = value;
                    return Ok(());
                }
            }
            if self.reg_count < self.regs.len() {
                self.regs[self.reg_count] = (offset, value);
                self.reg_count += 1;
            }
            Ok(())
        }
    }

    #[test]
    fn table_counts_and_forbidden_registers() {
        assert_eq!(GM107_BLCG.len(), 17);
        assert_eq!(GM107_SLCG.len(), 20);
        let blcg_rows: usize = GM107_BLCG.iter().map(|(_, rows)| rows.len()).sum();
        let slcg_rows: usize = GM107_SLCG.iter().map(|(_, rows)| rows.len()).sum();
        assert_eq!(blcg_rows, 82);
        assert_eq!(slcg_rows, 85);
        assert!(blcg_rows + slcg_rows <= MAX_GM107_CG_REGS);

        let forbidden = [0x1620u32, 0x26f0, 0x10a7e0, 0x10a7e4];
        for &(_, rows) in GM107_BLCG {
            for &(reg, _) in rows {
                assert!(!forbidden.contains(&reg), "forbidden BLCG reg {reg:#x}");
            }
        }
        for &(_, rows) in GM107_SLCG {
            for &(reg, _, _) in rows {
                assert!(!forbidden.contains(&reg), "forbidden SLCG reg {reg:#x}");
            }
        }
    }

    #[test]
    fn off_mode_and_param_decoding() {
        assert_eq!(Gm107CgMode::from_param(0), Some(Gm107CgMode::Off));
        assert_eq!(Gm107CgMode::from_param(1), Some(Gm107CgMode::BlcgOnly));
        assert_eq!(Gm107CgMode::from_param(2), Some(Gm107CgMode::ActiveCore));
        assert_eq!(Gm107CgMode::from_param(3), Some(Gm107CgMode::AllPowered));
        assert_eq!(Gm107CgMode::from_param(4), None);

        let mut io = MockCg::new();
        let mut saved = [(0u32, 0u32); MAX_GM107_CG_REGS];
        let summary = apply_gm107_cg(&mut io, Gm107CgMode::Off, &mut saved);
        assert_eq!(summary, Gm107CgSummary::default());
        assert_eq!(io.reads, 0);
        assert_eq!(io.write_count, 0);
    }

    #[test]
    fn blcg_only_and_active_core_filter_aux_engines() {
        let mut io = MockCg::new();
        let mut saved = [(0u32, 0u32); MAX_GM107_CG_REGS];
        let blcg = apply_gm107_cg(&mut io, Gm107CgMode::BlcgOnly, &mut saved);
        assert_eq!(blcg.blcg_applied, 82);
        assert_eq!(blcg.slcg_applied, 0);
        assert_eq!(blcg.skipped, 0);
        assert_eq!(blcg.saved_len, 82);

        let mut io2 = MockCg::new();
        let core = apply_gm107_cg(&mut io2, Gm107CgMode::ActiveCore, &mut saved);
        // Excluded BLCG: 0x84000(1) + 0x1c8000(1) + 0x10a000(1) = 3 -> 79.
        assert_eq!(core.blcg_applied, 79);
        // Excluded SLCG: 0x84000(3) + 0x1c8000(4) + 0x1b0000(5) + 0x10a000(1) = 13 -> 72.
        assert_eq!(core.slcg_applied, 72);
        assert_eq!(core.saved_len, 151);
        for &(reg, _) in &saved[..core.saved_len] {
            assert_ne!(reg, 0x0008_4660);
            assert_ne!(reg, 0x001c_8f20);
            assert_ne!(reg, 0x0010_aa70);
            assert_ne!(reg, 0x001b_e018);
        }
    }

    #[test]
    fn skips_pri_fault_and_restores_in_reverse_order() {
        let mut io = MockCg::new();
        io.fault_reg = Some(0x0010_0d10);
        let mut saved = [(0u32, 0u32); MAX_GM107_CG_REGS];
        let summary = apply_gm107_cg(&mut io, Gm107CgMode::AllPowered, &mut saved);
        assert_eq!(summary.blcg_applied, 81);
        assert_eq!(summary.slcg_applied, 85);
        assert_eq!(summary.skipped, 1);
        assert_eq!(summary.saved_len, 166);
        assert!(saved[..summary.saved_len]
            .iter()
            .all(|&(reg, _)| reg != 0x0010_0d10));

        io.write_count = 0;
        io.fail_write_reg = Some(0x0000_1c00);
        let (restored, failed) = restore_gm107_cg(&mut io, &saved[..summary.saved_len]);
        assert!(failed);
        assert_eq!(restored, 165);
        // First restored write must be the last saved register (0x0013_cbe4).
        assert_eq!(io.writes[0].0, 0x0013_cbe4);
        assert_eq!(io.writes[0].1, 0xa500_0000 ^ 0x0013_cbe4);
    }

    #[test]
    fn restore_detects_readback_mismatch() {
        let mut io = MockCg::new();
        let mut saved = [(0u32, 0u32); MAX_GM107_CG_REGS];
        let summary = apply_gm107_cg(&mut io, Gm107CgMode::BlcgOnly, &mut saved);
        assert_eq!(summary.saved_len, 82);

        io.mismatch_readback_reg = Some(0x0010_0d30);
        let (restored, failed) = restore_gm107_cg(&mut io, &saved[..summary.saved_len]);
        assert!(failed);
        assert_eq!(restored, 81);
    }
}
