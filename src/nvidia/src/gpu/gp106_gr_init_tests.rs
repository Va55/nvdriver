use super::super::gr_golden::TIMEOUT;
use super::*;
extern crate std;
use std::collections::BTreeMap;
use std::vec::Vec;

/// GP106 fixture: two GPCs with five TPCs each. GPC 0 uses two PPCs (3 + 2 TPCs);
/// GPC 1 uses all three (2 + 2 + 1) to cover the third PPC slot.
#[derive(Default)]
struct Gr {
    writes: Vec<(u32, u32)>,
    registers: BTreeMap<u32, u32>,
}

impl Gr {
    fn new() -> Self {
        let mut registers = BTreeMap::from([
            (GR_CONFIG, 0x0008_0000 | 2),
            (ROP_COUNT, 0x10),
            (FIFO_ACCESS, 0x0001_0001),
            (0x10_0c80, 0xf123_4567),
            (0x10_0cc8, 0x11),
            (0x10_0ccc, 0x22),
            (0x10_0cc4, 0x33),
            (0x10_0800, 0x08),
            (0x10_0804, 0x04),
            (0x40_8850, 0x0000_1234),
            (0x40_8958, 0x0000_5678),
        ]);
        for gpc in 0..2u32 {
            let base = 0x50_0000 + gpc * 0x8000;
            registers.insert(base + 0x2608, 5);
            let masks: [u32; 3] = if gpc == 0 {
                [0x07, 0x18, 0x00]
            } else {
                [0x09, 0x12, 0x04]
            };
            for (ppc, mask) in masks.into_iter().enumerate() {
                registers.insert(base + 0xc30 + ppc as u32 * 4, mask);
            }
            registers.insert(base + 0xc50, if gpc == 0 { 0x3 } else { 0x7 });
        }
        Self {
            writes: Vec::new(),
            registers,
        }
    }
    fn last(&self, register: u32) -> Option<u32> {
        self.writes
            .iter()
            .rev()
            .find(|write| write.0 == register)
            .map(|write| write.1)
    }
}

impl Io for Gr {
    fn read32(&mut self, offset: u32) -> u32 {
        self.registers.get(&offset).copied().unwrap_or(0)
    }
    fn write32(&mut self, offset: u32, value: u32) {
        self.writes.push((offset, value));
        self.registers.insert(offset, value);
    }
    fn delay_us(&mut self, _microseconds: u32) {}
}

fn sw_nonctx(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|word| word.to_le_bytes()).collect()
}

#[test]
fn gp106_topology_reads_three_ppcs_and_five_tpcs() {
    let topology = read_topology(&mut Gr::new()).unwrap();
    assert_eq!((topology.gpc_count, topology.tpc_count), (2, 10));
    assert_eq!(topology.rop_count, 16);
    assert_eq!(topology.tpcs, [5, 5, 0, 0, 0, 0]);
    let pascal = topology.pascal;
    assert_eq!(pascal.ppc_tpc_masks[0], [0x07, 0x18, 0x00]);
    assert_eq!(pascal.ppc_tpc_counts[0], [3, 2, 0]);
    assert_eq!(pascal.ppc_masks[0], 0b011);
    assert_eq!(pascal.ppc_tpc_masks[1], [0x09, 0x12, 0x04]);
    assert_eq!(pascal.ppc_tpc_counts[1], [2, 2, 1]);
    assert_eq!(pascal.ppc_masks[1], 0b111);
    assert_eq!((pascal.max_tpc_per_ppc, pascal.min_tpc_per_ppc), (3, 1));
    assert_eq!((pascal.gpc_max, pascal.tpc_max), (6, 5));
    let regions = topology.regions();
    assert_eq!((regions.gpc_count, regions.tpc_count), (2, 10));
    assert_eq!(regions.gpc_tpc_counts[..3], [5, 5, 0]);
}

#[test]
fn implausible_gp106_units_are_refused() {
    for (register, value) in [
        (GR_CONFIG, 0),
        (GR_CONFIG, 7),
        (ROP_COUNT, 0),
        (ROP_COUNT, 17),
        (0x50_2608, 0),
        (0x50_2608, 6),
        // A TPC in two PPCs, one in no PPC, and one past the fifth TPC bit.
        (0x50_0c34, 0x0b),
        (0x50_0c34, 0x02),
        (0x50_0c38, 0x20),
        // A third PPC that reuses a TPC already owned by PPC 0.
        (0x50_8c38, 0x01),
    ] {
        let mut gr = Gr::new();
        gr.registers.insert(register, value);
        assert_eq!(read_topology(&mut gr), Err(GENERIC), "{register:#x}");
        assert!(gr.writes.is_empty());
    }
    let mut gr = Gr::new();
    gr.registers.insert(0x50_0c30, 0xbadf_1100);
    assert_eq!(read_topology(&mut gr), Err(TIMEOUT));
}

#[test]
fn init_programs_the_active_units() {
    let mut gr = Gr::new();
    let topology = init(&mut gr, &sw_nonctx(&[0x40_80a0, 7, 0x41_8000, 9])).unwrap();
    assert_eq!(topology.tpc_count, 10);
    assert_eq!(gr.writes[0], (FIFO_ACCESS, 0));
    for (register, value) in [
        (0x41_8880, 0xf000_0567),
        (0x41_8890, 0),
        (0x41_8894, 0),
        (0x41_88b4, 0x11),
        (0x41_88b8, 0x22),
        (0x41_88b0, 0x33),
        (0x40_80a0, 7),
        (0x41_8000, 9),
        (0x50_3018, 1),
        // GPC 0 and GPC 1 each own five of the ten TPCs; the tile map alternates them.
        (0x50_0914, 0x0605),
        (0x50_8914, 0x0605),
        (0x50_0910, 0x0004_000a),
        (0x50_8910, 0x0004_000a),
        (0x50_0918, crstr_share(10)),
        (0x50_8918, crstr_share(10)),
        (0x41_8980, 0x3322_1100),
        (0x41_8984, 0x0000_0044),
        (0x41_8988, 0),
        (0x41_898c, 0),
        (0x41_bfd4, crstr_share(10)),
        (0x41_88ac, 0x08),
        (0x41_833c, 0x04),
        (0x40_8850, 0x1230),
        (0x40_8958, 0x5670),
        // GPC 0 has PPCs 0 and 1 (0b011), GPC 1 all three (0b111).
        (0x41_81d0, 0x0073),
        (FIFO_ACCESS, 0x0001_0001),
        // The last TPC of GPC 1, its third PPC, and the last LTC/ROP unit.
        (0x50_e644, 0x00df_fffe),
        (0x50_e64c, 0x105),
        (0x50_b438, 0xc000_0000),
        (0x41_3e08, u32::MAX),
        (0x40_0134, u32::MAX),
    ] {
        assert_eq!(gr.last(register), Some(value), "{register:#x}");
    }
    // GPC 0 has no PPC 2 and neither GPC has a sixth TPC.
    for register in [0x50_3438, 0x50_6800, 0x50_e800] {
        assert_eq!(gr.last(register), None, "{register:#x}");
    }
    // `gp100_gr_init_419c9c` belongs to GP100 only; the GP10x tables do not select it.
    assert_eq!(gr.last(0x41_9c9c), None);
    for (register, _) in &gr.writes {
        assert!((0x40_0000..0x53_0000).contains(register), "{register:#x}");
    }
}

#[test]
fn rop_count_fills_the_low_nibble() {
    let mut gr = Gr::new();
    gr.registers.insert(ROP_COUNT, 4);
    let topology = init(&mut gr, &sw_nonctx(&[0x40_80a0, 7])).unwrap();
    assert_eq!(topology.rop_count, 4);
    assert_eq!(gr.last(0x40_8850), Some(0x1234));
    assert_eq!(gr.last(0x40_8958), Some(0x5674));
    assert_eq!(gr.last(0x41_0e08), Some(u32::MAX));
    assert_eq!(gr.last(0x41_1208), None);
}

#[test]
fn sw_nonctx_reaches_pgraph_only() {
    for words in [
        &[][..],
        &[0x40_80a0],
        &[0x10_0c80, 0],
        &[0x42_0000, 0],
        &[0x40_80a2, 0],
        &[0x40_80a0, 1, 0x13_7000, 1],
        &[0x40_80a0, 1, FIFO_ACCESS, 0x0001_0001],
    ] {
        let mut gr = Gr::new();
        let result = init(&mut gr, &sw_nonctx(words));
        assert_eq!(result, Err(NvStatus::INVALID_ARGUMENT), "{words:x?}");
        assert!(gr.writes.is_empty());
    }
}

#[test]
fn a_failed_init_restores_fifo_access() {
    let mut gr = Gr::new();
    gr.registers.insert(FIFO_ACCESS, 0x0101_0101);
    gr.registers.insert(ROP_COUNT, 0);
    assert_eq!(init(&mut gr, &sw_nonctx(&[0x40_80a0, 7])), Err(GENERIC));
    assert_eq!(gr.writes[0], (FIFO_ACCESS, 0x0100_0100));
    assert_eq!(gr.last(FIFO_ACCESS), Some(0x0101_0101));
}

#[test]
fn topology_regions_validate_for_the_gp10x_golden_context() {
    use super::super::gr_golden::validate_regions_gp10x;

    let mut ctx_load = [0u8; 12];
    ctx_load[0..4].copy_from_slice(&0x40_4000u32.to_le_bytes());
    ctx_load[8..12].copy_from_slice(&0x1234_5678u32.to_le_bytes());
    let mut bundle = [0u8; 8];
    bundle[0..4].copy_from_slice(&0x0000_0004u32.to_le_bytes());
    bundle[4..8].copy_from_slice(&0xdead_beefu32.to_le_bytes());
    let mut method = [0u8; 8];
    method[0..4].copy_from_slice(&0x0000_0010u32.to_le_bytes());
    method[4..8].copy_from_slice(&0xcafe_babeu32.to_le_bytes());

    let topology = read_topology(&mut Gr::new()).unwrap();
    let mut regions = topology.regions();
    regions.sw_ctx_load = &ctx_load;
    regions.sw_bundle_init = &bundle;
    regions.sw_method_init = &method;
    assert_eq!(validate_regions_gp10x(&regions, &topology.pascal), Ok(()));
}
