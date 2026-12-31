use super::*;
extern crate std;
use std::collections::BTreeMap;
use std::vec::Vec;

/// PES masks of a Tesla P100, as in `pascal_sm_order`.
const P100_A: [[u8; 2]; 6] = [
    [0x05, 0x0a],
    [0x0d, 0x02],
    [0x15, 0x0a],
    [0x15, 0x0a],
    [0x15, 0x0a],
    [0x15, 0x0a],
];

#[derive(Default)]
struct Gr {
    writes: Vec<(u32, u32)>,
    registers: BTreeMap<u32, u32>,
}

impl Gr {
    fn new(masks: &[[u8; 2]]) -> Self {
        let mut registers = BTreeMap::from([
            (GR_CONFIG, 0x0008_0000 | masks.len() as u32),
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
        for (gpc, ppcs) in masks.iter().enumerate() {
            let base = 0x50_0000 + gpc as u32 * 0x8000;
            registers.insert(base + 0x2608, (ppcs[0] | ppcs[1]).count_ones());
            registers.insert(base + 0xc30, u32::from(ppcs[0]));
            registers.insert(base + 0xc34, u32::from(ppcs[1]));
        }
        Self {
            writes: Vec::new(),
            registers,
        }
    }
    fn last(&self, register: u32) -> Option<u32> {
        let mut writes = self.writes.iter().rev();
        writes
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
    fn delay_us(&mut self, _us: u32) {}
}

fn sw_nonctx(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|word| word.to_le_bytes()).collect()
}

#[test]
fn topology_is_read_from_the_active_units() {
    let topology = read_topology(&mut Gr::new(&P100_A)).unwrap();
    assert_eq!((topology.gpc_count, topology.tpc_count), (6, 28));
    assert_eq!(topology.rop_count, 16);
    assert_eq!(topology.tpcs, [4, 4, 5, 5, 5, 5]);
    let pascal = topology.pascal;
    assert_eq!(pascal.ppc_tpc_masks[1], [0x0d, 0x02, 0]);
    assert_eq!(pascal.ppc_tpc_counts[1], [3, 1, 0]);
    assert_eq!(pascal.ppc_masks, [3; 6]);
    assert_eq!((pascal.max_tpc_per_ppc, pascal.min_tpc_per_ppc), (3, 1));
    let regions = topology.regions();
    assert_eq!((regions.gpc_count, regions.tpc_count), (6, 28));
    assert_eq!(regions.gpc_tpc_counts[..7], [4, 4, 5, 5, 5, 5, 0]);
    let pes = topology.pes_masks().unwrap();
    assert_eq!((pes.gpcs, pes.ppc_nr), (6, 2));
    assert_eq!(pes.masks, pascal.ppc_tpc_masks);
    assert_eq!(pes.sm_order().unwrap().len(), 28);
}

#[test]
fn implausible_units_are_refused() {
    for (register, value) in [
        (GR_CONFIG, 0),
        (GR_CONFIG, 7),
        (ROP_COUNT, 0),
        (ROP_COUNT, 17),
        (0x50_2608, 0),
        (0x50_2608, 6),
        // A TPC in both PPCs, one in neither, and one past the fifth.
        (0x50_0c34, 0x0b),
        (0x50_0c34, 0x02),
        (0x50_0c34, 0x2a),
    ] {
        let mut gr = Gr::new(&P100_A);
        gr.registers.insert(register, value);
        assert_eq!(read_topology(&mut gr), Err(GENERIC), "{register:#x}");
        assert!(gr.writes.is_empty());
    }
    let mut gr = Gr::new(&P100_A);
    gr.registers.insert(0x50_0c30, 0xbadf_1100);
    assert_eq!(read_topology(&mut gr), Err(TIMEOUT));
}

#[test]
fn init_programs_the_active_units() {
    let mut gr = Gr::new(&P100_A);
    let topology = init(&mut gr, &sw_nonctx(&[0x40_80a0, 7, 0x41_8000, 9])).unwrap();
    assert_eq!(topology.tpc_count, 28);
    assert_eq!(gr.writes[0], (FIFO_ACCESS, 0));
    for (register, value) in [
        (0x41_8880, 0xf000_0567),
        (0x41_88b4, 0x11),
        (0x41_88b8, 0x22),
        (0x41_88b0, 0x33),
        (0x40_80a0, 7),
        (0x41_8000, 9),
        (0x50_3018, 1),
        (0x50_0910, 0x0004_001c),
        (0x50_0918, 0x0004_924a),
        (0x41_bfd4, 0x0004_924a),
        (0x41_88ac, 0x08),
        (0x41_833c, 0x04),
        (0x40_8850, 0x1230),
        (0x40_8958, 0x5670),
        (FIFO_ACCESS, 0x0001_0001),
        // The last TPC of GPC 0 and GPC 5 with the ESR report masks stock 580.178.04 leaves
        // on a Tesla P100, the last PPC, and the last ROP.
        (0x50_5e44, 0x00d3_eff2),
        (0x52_e64c, 0x17f),
        (0x52_b238, 0xc000_0000),
        (0x41_3e08, u32::MAX),
        (0x40_0134, u32::MAX),
    ] {
        assert_eq!(gr.last(register), Some(value), "{register:#x}");
    }
    assert_eq!(gr.last(0x50_0914).unwrap() & 0xff, 4);
    assert_eq!(gr.last(0x51_0914).unwrap() & 0xff, 5);
    // GPC 0 has four TPCs, there are 16 ROPs, and the zcull map has four words.
    for register in [0x50_6644, 0x41_4144, 0x41_8990] {
        assert_eq!(gr.last(register), None, "{register:#x}");
    }
    for (register, _) in &gr.writes {
        assert!((0x40_0000..0x53_0000).contains(register), "{register:#x}");
    }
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
        let mut gr = Gr::new(&P100_A);
        let result = init(&mut gr, &sw_nonctx(words));
        assert_eq!(result, Err(NvStatus::INVALID_ARGUMENT), "{words:x?}");
        assert!(gr.writes.is_empty());
    }
}

#[test]
fn a_failed_init_restores_fifo_access() {
    let mut gr = Gr::new(&P100_A);
    gr.registers.insert(FIFO_ACCESS, 0x0101_0101);
    gr.registers.insert(ROP_COUNT, 0);
    assert_eq!(init(&mut gr, &sw_nonctx(&[0x40_80a0, 7])), Err(GENERIC));
    assert_eq!(gr.writes[0], (FIFO_ACCESS, 0x0100_0100));
    assert_eq!(gr.last(FIFO_ACCESS), Some(0x0101_0101));
}
