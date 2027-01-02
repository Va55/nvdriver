//! GP102 (GTX 1080 Ti `10de:1b06` / Tesla P40 `10de:1b38`) post-GR BLCG/SLCG and PEX pad
//! clock-gating register tables (`gp102_clock_gating`).
//!
//! Register tables and an engine-gated dispatch helper for the stock 580.178.04 GP102
//! broadcast BLCG/SLCG writes. It is a module of the crate (it uses `crate::gpu::bar0_poll`)
//! with no runtime caller yet, so it can be checked by its unit tests ahead of Pascal runtime
//! integration.
//!
//! Evidence classes:
//! - Stock 580.178.04 GP102 Tesla P40 (`10de:1b38`, VBIOS `86.02.4E.00.01`) BAR0 trace
//!   (`p40-mclk-mmiotrace-20261227/mmiotrace.txt`, post-GR-init BLCG/SLCG writes) [O]:
//!   every register in [`GP102_BLCG_SLCG`] is a broadcast offset invariant across floorswept
//!   GP102 SKUs (GTX 1080 Ti 11-FBPA/28-SM and Tesla P40 12-FBPA/30-SM).
//! - Author-reported silicon observation, not reproduced by this change or its tests: the
//!   same tables ran on both GTX 1080 Ti (`10de:1b06`, two boards) and Tesla P40
//!   (`10de:1b38`) across Stage B v3.6-v3.6.8 (reduced P40 empty idle from ~23 W to ~18 W with
//!   0 Xid and stock-matching inference throughput).

/// PCI `(device << 16) | vendor` ID for Tesla P40 (`10de:1b38`).
pub const PCI_ID_TESLA_P40: u32 = 0x1b38_10de;

/// `NV_PMC_ENABLE` (`0x0000_0200`) bitmasks gating optional video-engine clock-gating tables.
pub const PMC_ENABLE_NVDEC: u32 = 1 << 15;
pub const PMC_ENABLE_NVENC0: u32 = 1 << 18;
pub const PMC_ENABLE_NVENC1: u32 = 1 << 19;

/// Stock 580.178.04 GP102 chip-wide broadcast BLCG + SLCG clock-gating register writes
/// across FB, FBPA, LTC, XBAR, PBUS, BifAux, XP, CE, PFIFO, GR, PMU, PTHERM, and PRIV_RING.
pub const GP102_BLCG_SLCG: &[(u32, u32)] = &[
    // FB / FBPA / LTC / XBAR BLCG + SLCG
    (0x0010_0d10, 0x0000_c242),
    (0x0010_0d30, 0x0000_c242),
    (0x0010_0d3c, 0x0000_0242),
    (0x0010_0d48, 0x0000_c242),
    (0x0010_0c98, 0x0000_4242),
    (0x009a_0000, 0x0000_0043),
    (0x0017_e030, 0x0000_0044),
    (0x0017_e040, 0x0000_0044),
    (0x0017_e3e0, 0x0000_0044),
    (0x0017_e3c8, 0x0000_0044),
    (0x0010_0d14, 0x0000_0000),
    (0x0010_0c9c, 0x0000_0000),
    (0x0017_e050, 0x0000_0000),
    (0x0017_e35c, 0x0000_0000),
    (0x009a_0280, 0x0000_0000),
    (0x0013_c820, 0x0001_004a),
    (0x0013_dc04, 0x0001_004a),
    (0x0013_c920, 0x0000_004a),
    (0x0013_cbe0, 0x0000_0042),
    (0x0013_c824, 0x0000_0000),
    (0x0013_dc08, 0x0000_0000),
    (0x0013_c924, 0x0000_0000),
    (0x0013_cbe4, 0x0000_0000),
    // PBUS / BifAux / XP / CE / PFIFO BLCG + SLCG
    (0x0008_e000, 0x0000_0049),
    (0x0008_c100, 0x002c_4818),
    (0x0000_1c00, 0x0000_0042),
    (0x0000_1c04, 0x0000_0000),
    (0x0010_4200, 0x0000_c242),
    (0x0010_4204, 0x0000_0040),
    (0x0000_26a4, 0x0000_c242),
    (0x0000_26ac, 0x0000_0040),
    // GR BLCG (post-GR / FECS / GPCCS init)
    (0x0040_41f0, 0x0000_c646),
    (0x0040_9890, 0x0000_007f),
    (0x0040_98b0, 0x0000_007f),
    (0x0040_7000, 0x4000_c242),
    (0x0040_5bf0, 0x0000_c444),
    (0x0040_78c0, 0x0000_4242),
    (0x0040_6000, 0x0000_c444),
    (0x0040_5860, 0x0000_c242),
    (0x0040_590c, 0x0000_c444),
    (0x0040_8040, 0x0000_0404),
    (0x0040_8810, 0x0000_c242),
    (0x0040_8a80, 0x0000_c242),
    (0x0040_89a8, 0x0000_c242),
    (0x0041_a890, 0x0000_427f),
    (0x0041_a8b0, 0x0000_007f),
    (0x0041_8c70, 0x0000_c444),
    (0x0041_8cf0, 0x0000_c444),
    (0x0041_9020, 0x0000_c242),
    (0x0041_9038, 0x0000_0042),
    (0x0041_8898, 0x0000_4242),
    (0x0041_9a40, 0x0000_c242),
    (0x0041_9a48, 0x0000_c242),
    (0x0041_9a50, 0x0000_c242),
    (0x0041_9a58, 0x0000_c242),
    (0x0041_9a60, 0x0000_c242),
    (0x0041_9a68, 0x0000_c242),
    (0x0041_9a70, 0x0000_c242),
    (0x0041_9a78, 0x0000_c242),
    (0x0041_9a80, 0x0000_c242),
    (0x0041_9cd4, 0x0000_0002),
    (0x0041_9cdc, 0x0000_0002),
    (0x0041_9c70, 0x0000_c444),
    (0x0041_9fd0, 0x0000_c044),
    (0x0041_9fd8, 0x0000_c046),
    (0x0041_9fe0, 0x0000_c044),
    (0x0041_9fe8, 0x0000_c042),
    (0x0041_9ff0, 0x0000_c045),
    (0x0041_9ff8, 0x0000_0002),
    (0x0041_9f90, 0x0000_0002),
    (0x0041_8500, 0x0000_c244),
    (0x0041_8608, 0x0000_c242),
    (0x0041_8688, 0x0000_c242),
    (0x0041_8718, 0x0000_0042),
    (0x0041_8828, 0x0000_8444),
    (0x0041_8bbc, 0x0000_c242),
    (0x0041_8970, 0x0000_c242),
    (0x0041_8d70, 0x0000_c444),
    (0x0041_8f0c, 0x0000_c444),
    (0x0041_8e0c, 0x0000_8444),
    (0x0041_9868, 0x0000_8242),
    (0x0041_be28, 0x0000_8242),
    (0x0041_bfe8, 0x0000_c444),
    (0x0041_bed0, 0x0000_c444),
    // GR SLCG (post-GR / FECS / GPCCS init)
    (0x0040_41f4, 0x0000_0000),
    (0x0040_917c, 0x0002_0008),
    (0x0040_9894, 0x0000_0040),
    (0x0040_7004, 0x0000_0000),
    (0x0040_78c4, 0x0000_0000),
    (0x0040_6004, 0x0000_0200),
    (0x0040_5864, 0x0000_0000),
    (0x0040_5910, 0xffff_fff0),
    (0x0040_8044, 0x0000_0000),
    (0x0040_8814, 0x0000_0000),
    (0x0040_8a84, 0x0000_0000),
    (0x0040_89ac, 0x0000_0000),
    (0x0040_8a24, 0x0000_0000),
    (0x0041_a17c, 0x0002_0008),
    (0x0041_a894, 0x0000_0040),
    (0x0041_8c74, 0xffff_ff80),
    (0x0041_8cf4, 0xffff_fff8),
    (0x0041_9024, 0x0000_01fe),
    (0x0041_889c, 0x0000_0000),
    (0x0041_9d24, 0x0000_0000),
    (0x0041_9a44, 0x0000_0000),
    (0x0041_9a4c, 0x0000_0000),
    (0x0041_9a54, 0x0000_0000),
    (0x0041_9a5c, 0x0000_0000),
    (0x0041_9a64, 0x0000_0000),
    (0x0041_9a6c, 0x0000_0000),
    (0x0041_9a74, 0x0000_0000),
    (0x0041_9a7c, 0x0000_0000),
    (0x0041_9a84, 0x0000_0000),
    (0x0041_9cd8, 0x0000_0000),
    (0x0041_9ce0, 0x0000_0000),
    (0x0041_9c74, 0x0000_001e),
    (0x0041_9fd4, 0x0000_0000),
    (0x0041_9fdc, 0xffed_ff00),
    (0x0041_9fe4, 0x0000_1b00),
    (0x0041_9ff4, 0x0000_0000),
    (0x0041_9ffc, 0x0000_0000),
    (0x0041_8504, 0x0000_0000),
    (0x0041_860c, 0x0000_0000),
    (0x0041_868c, 0x0000_0000),
    (0x0041_871c, 0x0000_0000),
    (0x0041_8388, 0x0000_0000),
    (0x0041_882c, 0x0000_0000),
    (0x0041_8bc0, 0x0000_0000),
    (0x0041_8974, 0x0000_0000),
    (0x0041_8d74, 0xffff_ffe0),
    (0x0041_8f10, 0xffff_ffe0),
    (0x0041_8e10, 0xffff_fffe),
    (0x0041_986c, 0x0000_0104),
    (0x0041_be2c, 0x0411_5fc0),
    (0x0041_bfec, 0xffff_fff0),
    (0x0041_bed4, 0xffff_fff8),
    (0x0010_e07c, 0x0000_0000),
    (0x0010_e17c, 0x0000_0000),
    (0x0012_00a8, 0x0000_0000),
    // PMU / PTHERM / BIF_XP / PRIV_RING+FBP SLCG+BLCG
    (0x0010_a134, 0x0002_0008),
    (0x0010_aa74, 0x0000_0000),
    (0x0010_ae74, 0x0000_0000),
    (0x0010_aa70, 0x0000_0045),
    (0x0002_06b8, 0x0000_0000),
    (0x0008_e008, 0x0000_0108),
    (0x001b_e018, 0x0000_01ff),
    (0x001b_c018, 0x0000_01ff),
    (0x001b_c218, 0x0000_01ff),
    (0x001b_c418, 0x0000_01ff),
    (0x001b_c618, 0x0000_01ff),
    (0x001b_c818, 0x0000_01ff),
    (0x001b_ca18, 0x0000_01ff),
    (0x001b_8018, 0x0000_01ff),
    (0x001b_8218, 0x0000_01ff),
    (0x001b_8418, 0x0000_01ff),
    (0x001b_8618, 0x0000_01ff),
    (0x001b_8818, 0x0000_01ff),
    (0x001b_8a18, 0x0000_01ff),
    (0x001b_4124, 0x0000_0001),
];

/// Stock 580.178.04 GP102 NVDEC clock-gating writes (applied only when `PMC_ENABLE_NVDEC` is set).
pub const GP102_NVDEC_CG: &[(u32, u32)] = &[
    (0x0008_5320, 0x0000_0042),
    (0x0008_4134, 0x0002_0008),
    (0x0008_5324, 0x0000_0000),
    (0x0008_5328, 0x0000_3fff),
    (0x0008_532c, 0x0080_0000),
    (0x0008_5330, 0xffff_000e),
    (0x0008_4674, 0x0000_0000),
];

/// Stock 580.178.04 GP102 NVENC0 clock-gating writes (applied only when `PMC_ENABLE_NVENC0` is set).
pub const GP102_NVENC0_CG: &[(u32, u32)] = &[
    (0x001c_8f20, 0x0000_c042),
    (0x001c_8134, 0x0002_0008),
    (0x001c_8874, 0x0000_0000),
    (0x001c_8f24, 0x0000_0000),
    (0x001c_9200, 0xffff_ffff),
    (0x001c_9204, 0xffff_ffff),
    (0x001c_9208, 0xffff_ffff),
];

/// Stock 580.178.04 GP102 NVENC1 clock-gating writes (applied only when `PMC_ENABLE_NVENC1` is set).
pub const GP102_NVENC1_CG: &[(u32, u32)] = &[
    (0x001c_cf20, 0x0000_c042),
    (0x001c_c134, 0x0002_0008),
    (0x001c_c874, 0x0000_0000),
    (0x001c_cf24, 0x0000_0000),
    (0x001c_d200, 0xffff_ffff),
    (0x001c_d204, 0xffff_ffff),
    (0x001c_d208, 0xffff_ffff),
];

/// Stock 580.178.04 Tesla P40 (`10de:1b38`) PEX pad power-management writes.
pub const P40_PEX_PAD_PM: &[(u32, u32)] = &[
    (0x0008_c300, 0x040a_00c0),
    (0x0008_b940, 0x00ef_80c2),
    (0x0008_c384, 0xe800_0005),
    (0x0008_d100, 0x0000_ffff),
    (0x0008_d324, 0x03d0_900e),
    (0x0008_d328, 0x0101_0000),
];

fn apply_table(table: &[(u32, u32)], write: &mut impl FnMut(u32, u32) -> bool) -> u32 {
    let mut written = 0u32;
    for &(reg, val) in table {
        if write(reg, val) {
            written = written.wrapping_add(1);
        }
    }
    written
}

/// Applies the GP102 broadcast BLCG/SLCG table, optional `NV_PMC_ENABLE`-gated video-engine
/// tables, and (for Tesla P40 `10de:1b38`) the PEX pad power-management table.
///
/// Returns the count of writes for which `write(reg, val)` returned `true`.
pub fn apply_gp102_clock_gating(
    pmc_enable: u32,
    pci_id: u32,
    mut write: impl FnMut(u32, u32) -> bool,
) -> u32 {
    if crate::gpu::bar0_poll::is_pri_fault_word(pmc_enable) {
        return 0;
    }
    let mut written = apply_table(GP102_BLCG_SLCG, &mut write);
    for (mask, table) in [
        (PMC_ENABLE_NVDEC, GP102_NVDEC_CG),
        (PMC_ENABLE_NVENC0, GP102_NVENC0_CG),
        (PMC_ENABLE_NVENC1, GP102_NVENC1_CG),
    ] {
        if pmc_enable & mask != 0 {
            written = written.wrapping_add(apply_table(table, &mut write));
        }
    }
    if pci_id == PCI_ID_TESLA_P40 {
        written = written.wrapping_add(apply_table(P40_PEX_PAD_PM, &mut write));
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_have_unique_aligned_registers_and_expected_counts() {
        assert_eq!(GP102_BLCG_SLCG.len(), 159);
        assert_eq!(GP102_NVDEC_CG.len(), 7);
        assert_eq!(GP102_NVENC0_CG.len(), 7);
        assert_eq!(GP102_NVENC1_CG.len(), 7);
        assert_eq!(P40_PEX_PAD_PM.len(), 6);

        let mut seen = [0u32; 186];
        let mut count = 0usize;
        for table in [
            GP102_BLCG_SLCG,
            GP102_NVDEC_CG,
            GP102_NVENC0_CG,
            GP102_NVENC1_CG,
            P40_PEX_PAD_PM,
        ] {
            for &(reg, _) in table {
                assert_eq!(reg & 3, 0, "unaligned register {reg:#x}");
                assert!(reg < 0x0100_0000, "register outside 16 MiB BAR0 {reg:#x}");
                assert!(!seen[..count].contains(&reg), "duplicate register {reg:#x}");
                seen[count] = reg;
                count += 1;
            }
        }
        assert_eq!(count, 186);
    }

    #[test]
    fn apply_respects_pmc_enable_gates_and_p40_pci_id() {
        let mut base = [(0u32, 0u32); 186];
        let mut base_len = 0usize;
        let n_base = apply_gp102_clock_gating(0, 0x1b06_10de, |r, v| {
            base[base_len] = (r, v);
            base_len += 1;
            true
        });
        assert_eq!(n_base, 159);
        assert_eq!(&base[..base_len], GP102_BLCG_SLCG);

        let all_video = PMC_ENABLE_NVDEC | PMC_ENABLE_NVENC0 | PMC_ENABLE_NVENC1;
        let mut p40 = [(0u32, 0u32); 186];
        let mut p40_len = 0usize;
        let n_p40 = apply_gp102_clock_gating(all_video, PCI_ID_TESLA_P40, |r, v| {
            p40[p40_len] = (r, v);
            p40_len += 1;
            true
        });
        assert_eq!(n_p40, 159 + 7 + 7 + 7 + 6);
        assert_eq!(p40_len, n_p40 as usize);
        assert_eq!(&p40[..159], GP102_BLCG_SLCG);
        assert_eq!(&p40[159..166], GP102_NVDEC_CG);
        assert_eq!(&p40[166..173], GP102_NVENC0_CG);
        assert_eq!(&p40[173..180], GP102_NVENC1_CG);
        assert_eq!(&p40[180..186], P40_PEX_PAD_PM);

        // Failed writes are excluded from the returned count.
        let n_half = apply_gp102_clock_gating(0, 0x1b06_10de, |r, _| r == GP102_BLCG_SLCG[0].0);
        assert_eq!(n_half, 1);
    }

    #[test]
    fn individual_video_gates_and_pri_fault_pmc_enable() {
        for (mask, extra) in [
            (PMC_ENABLE_NVDEC, GP102_NVDEC_CG.len()),
            (PMC_ENABLE_NVENC0, GP102_NVENC0_CG.len()),
            (PMC_ENABLE_NVENC1, GP102_NVENC1_CG.len()),
        ] {
            let mut calls = 0usize;
            let written = apply_gp102_clock_gating(mask, 0x1b06_10de, |_, _| {
                calls += 1;
                true
            });
            assert_eq!(calls, GP102_BLCG_SLCG.len() + extra);
            assert_eq!(written as usize, calls);
        }

        // PRI fault / bus-loss PMC_ENABLE words must fail closed with zero MMIO writes.
        for bad_pmc in [0xffff_ffffu32, 0xbadf_1100u32] {
            let mut calls = 0usize;
            let written = apply_gp102_clock_gating(bad_pmc, PCI_ID_TESLA_P40, |_, _| {
                calls += 1;
                true
            });
            assert_eq!(written, 0);
            assert_eq!(calls, 0);
        }
    }
}
