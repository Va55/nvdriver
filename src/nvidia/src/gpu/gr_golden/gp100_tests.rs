use super::*;
extern crate std;
use std::collections::BTreeMap;
use std::vec::Vec;

/// PES masks of two Tesla P100, as in `pascal_sm_order`.
const P100_A: [[u8; 2]; 6] = [
    [0x05, 0x0a],
    [0x0d, 0x02],
    [0x15, 0x0a],
    [0x15, 0x0a],
    [0x15, 0x0a],
    [0x15, 0x0a],
];
const P100_B: [[u8; 2]; 6] = [
    [0x15, 0x0a],
    [0x05, 0x0a],
    [0x05, 0x0a],
    [0x15, 0x0a],
    [0x15, 0x0a],
    [0x15, 0x0a],
];

const CONTEXT_BUFFERS: GlobalCtxBuffers = GlobalCtxBuffers {
    bundle_cb_va: 0x1_0040_0000,
    bundle_cb_size: BUNDLE_CB_BYTES,
    pagepool_va: 0x1_0040_3000,
    attrib_cb_va: 0x1_0042_3000,
    attrib_cb_size: 0x5e_d000,
};

struct Lists {
    ctx: Vec<u8>,
    bundles: Vec<u8>,
    methods: Vec<u8>,
}

fn bytes(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|word| word.to_le_bytes()).collect()
}

fn lists() -> Lists {
    Lists {
        ctx: bytes(&[0x40_415c, 0, 0x11, 0x41_8380, 0, 0x55]),
        bundles: bytes(&[0x7006, 3, 0xe100, 1]),
        methods: bytes(&[0x0800_c097, 1, 0x0100_902d, 7, 0x0200_c0c0, 9]),
    }
}

fn card<'a>(masks: &[[u8; 2]], lists: &'a Lists) -> (GoldenRegions<'a>, PascalTopology) {
    let mut regions = GoldenRegions {
        sw_ctx_load: &lists.ctx,
        sw_bundle_init: &lists.bundles,
        sw_method_init: &lists.methods,
        gpc_count: masks.len() as u8,
        ..GoldenRegions::default()
    };
    let mut pascal = PascalTopology {
        ppc_tpc_counts: [[0; 3]; 6],
        ppc_tpc_masks: [[0; 3]; 6],
        ppc_masks: [0; 6],
        max_tpc_per_ppc: 0,
        min_tpc_per_ppc: u8::MAX,
        gpc_max: 6,
        tpc_max: 5,
    };
    for (gpc, ppcs) in masks.iter().enumerate() {
        for (ppc, &mask) in ppcs.iter().enumerate() {
            let tpcs = mask.count_ones() as u8;
            pascal.ppc_tpc_masks[gpc][ppc] = mask;
            pascal.ppc_tpc_counts[gpc][ppc] = tpcs;
            pascal.ppc_masks[gpc] |= 1 << ppc;
            pascal.max_tpc_per_ppc = pascal.max_tpc_per_ppc.max(tpcs);
            pascal.min_tpc_per_ppc = pascal.min_tpc_per_ppc.min(tpcs);
            regions.gpc_tpc_counts[gpc] += tpcs;
            regions.tpc_count += tpcs;
        }
    }
    (regions, pascal)
}

/// Registers that keep what is written, with FECS answering each method.
#[derive(Default)]
struct Gr {
    writes: Vec<(u32, u32)>,
    registers: BTreeMap<u32, u32>,
    accesses: usize,
    drops_writes: bool,
    /// Microseconds spent in delays, in all and when the last FECS method came.
    clock: u32,
    asked: u32,
    /// Microseconds FECS takes to answer `slow_method`.
    slow_method: u32,
    answer_takes: u32,
}

impl Gr {
    fn last(&self, register: u32) -> Option<u32> {
        let mut writes = self.writes.iter().rev();
        writes
            .find(|write| write.0 == register)
            .map(|write| write.1)
    }
    fn position(&self, write: (u32, u32)) -> usize {
        self.writes.iter().position(|&seen| seen == write).unwrap()
    }
}

impl Io for Gr {
    fn read32(&mut self, offset: u32) -> u32 {
        self.accesses += 1;
        match offset {
            PMC_ENABLE => PMC_ENABLE_GR,
            GR_STATUS | GR_ACTIVITY_PENDING | FE_CTXSW_USER_STATE => 0,
            FECS_MAILBOX0 => match self.last(FECS_METHOD_PUSH) {
                Some(method)
                    if method == self.slow_method
                        && self.clock - self.asked < self.answer_takes =>
                {
                    0
                }
                Some(FECS_METHOD_BIND) => 0x10,
                Some(_) => 1,
                None => 0,
            },
            _ => self.registers.get(&offset).copied().unwrap_or(0),
        }
    }
    fn write32(&mut self, offset: u32, value: u32) {
        self.accesses += 1;
        self.writes.push((offset, value));
        if offset == FECS_METHOD_PUSH {
            self.asked = self.clock;
        }
        if !self.drops_writes {
            self.registers.insert(offset, value);
        }
    }
    fn delay_us(&mut self, us: u32) {
        self.clock += us;
    }
}

fn create(masks: &[[u8; 2]]) -> Gr {
    let lists = lists();
    let (regions, pascal) = card(masks, &lists);
    let mut gr = Gr::default();
    gr.registers.insert(FE_CTXSW_HALT_REG, 0x1800);
    gr.registers.insert(0x41_9a3c, 0x17);
    let outcome = create_golden_diag(&mut gr, 0x10_0000, &regions, &pascal, &CONTEXT_BUFFERS);
    assert_eq!(
        (outcome.status, outcome.unload_failed),
        (NvStatus::OK, false)
    );
    gr
}

#[test]
fn attribute_buffer_covers_every_tpc() {
    assert_eq!(attrib_cb_bytes(28, 6, 3), 0x46_b080);
    assert_eq!(attrib_cb_bytes(30, 6, 3), 0x49_b080);
}

#[test]
fn context_buffers_follow_ctxgp100() {
    let gr = create(&P100_A);
    for (register, value) in [
        (0x40_8004, 0x0100_4000),
        (0x40_8008, 0x8000_0030),
        (0x40_64c8, 0x0180_1080),
        (0x41_8810, 0x8010_0423),
        (0x41_9848, 0x1010_0423),
        (0x41_9c2c, 0x1010_0423),
        (0x41_9b00, 0x0010_0423),
        (0x41_9b04, 0x8000_8d61),
        (0x40_5830, 0x440),
        (0x40_585c, 0x800),
        (0x40_64c4, 0x0200_ffff),
        (0x41_8eec, 0),
        (0x41_befc, 0),
        // GPC 1 has three TPCs in PPC 0 and one in PPC 1.
        (0x50_b0c0, 0xcc0),
        (0x50_b0f4, 0x1_5000 + 2 * 0x1320),
        (0x50_b0f0, 0xcc0),
        (0x50_b0e4, 0x1800),
        (0x50_b0f8, 4 * 0xc00),
        (0x41_8ea8, 0xcc0),
        (0x50_b2c0, 0xcc0),
        (0x50_b2f4, 0x1_5000 + 3 * 0x1320),
        (0x50_b2e4, 0x800),
        (0x50_b2f8, 7 * 0xc00),
        (0x41_8eac, 0xcc0),
        (0x41_8ecc, 0xcc0),
    ] {
        assert_eq!(gr.last(register), Some(value), "{register:#x}");
    }
    // Registers of the GP102..GP108 sequence that GP100 does not take.
    for register in [0x41_9e00, 0x41_9e04, 0x41_81e4, 0x50_0c44, GR_CLK_GATE_CTRL] {
        assert_eq!(gr.last(register), None, "{register:#x}");
    }
}

#[test]
fn sm_ids_and_distributor_tables_are_those_of_stock() {
    let cards: [(_, [u32; 7], [u32; 7], [u32; 2], u32); 2] = [
        (
            &P100_A,
            [
                0x5040_3020,
                0x3121_1000,
                0x1201_5141,
                0x5242_3222,
                0x3323_1102,
                0x1303_5343,
                0x5444_3424,
            ],
            [4, 0x10, 0x0a, 0x16, 5, 0x0b, 0x17],
            [0x0707_0503, 0x0000_0707],
            0x3fff_fdef,
        ),
        (
            &P100_B,
            [
                0x5040_3000,
                0x3101_2010,
                0x2111_5141,
                0x5242_3202,
                0x3303_2212,
                0x1304_5343,
                0x5444_3423,
            ],
            [0, 0x0c, 0x16, 6, 0x12, 4, 0x10],
            [0x0100_0001, 0x0000_0101],
            0x3fff_bdff,
        ),
    ];
    for (masks, tables, ids, skip, tpc_mask) in cards {
        let gr = create(masks);
        for (index, value) in tables.into_iter().enumerate() {
            assert_eq!(gr.last(0x40_5b60 + index as u32 * 4), Some(value));
        }
        let mut ids = ids.into_iter();
        for (gpc, ppcs) in masks.iter().enumerate().take(2) {
            let base = 0x50_0000 + gpc as u32 * 0x8000;
            for tpc in 0..(ppcs[0] | ppcs[1]).count_ones() {
                let Some(id) = ids.next() else { break };
                assert_eq!(gr.last(base + 0x4698 + tpc * 0x800), Some(id));
                assert_eq!(gr.last(base + 0x4088 + tpc * 0x800), Some(id));
                assert_eq!(gr.last(base + 0xc10 + tpc * 4), Some(id));
            }
        }
        // The other TPCs carry the ids of `pascal_sm_order`, and every SM is named once.
        let lists = lists();
        let (regions, pascal) = card(masks, &lists);
        let pes = pes_masks(regions.gpc_count, &pascal).unwrap();
        let all = pes.reg_sm_ids(&pes.sm_order().unwrap()).unwrap();
        let mut named = 0u32;
        for (gpc, ppcs) in masks.iter().enumerate() {
            let base = 0x50_0000 + gpc as u32 * 0x8000;
            for tpc in 0..(ppcs[0] | ppcs[1]).count_ones() {
                let id = u32::from(all[gpc][tpc as usize]);
                assert_eq!(gr.last(base + 0x4698 + tpc * 0x800), Some(id));
                assert_eq!(gr.last(base + 0x4088 + tpc * 0x800), Some(id));
                assert_eq!(gr.last(base + 0xc10 + tpc * 4), Some(id));
                assert_eq!(named >> id & 1, 0, "SM {id} twice");
                named |= 1 << id;
            }
        }
        assert_eq!(named, (1 << 28) - 1);
        assert_eq!(gr.last(0x40_64d0), Some(skip[0]));
        assert_eq!(gr.last(0x40_64d4), Some(skip[1]));
        assert_eq!(gr.last(0x40_41c4), Some(tpc_mask));
    }
}

#[test]
fn replay_keeps_the_order_the_context_controllers_need() {
    let gr = create(&P100_A);
    let order = [
        gr.position((SCC_CTXSW_INIT, 1)),
        gr.position((FECS_METHOD_PUSH, FECS_METHOD_BIND)),
        gr.position((FIFO_ACCESS, FIFO_ACCESS_ENABLE)),
        gr.position((0x40_415c, 0x11)),
        gr.position((FE_CTXSW_HALT_REG, 0)),
        gr.position((0x40_8008, 0x8000_0030)),
        gr.position((FE_BUNDLE_CONFIG, 0x8000_0000)),
        gr.position((FE_BUNDLE_CONFIG, 0)),
        gr.position((FE_CTXSW_HALT_REG, 0x1800)),
        gr.position((0x41_9a3c, 0x03)),
        gr.position((FECS_METHOD_PUSH, FECS_METHOD_GOLDEN_SAVE)),
    ];
    assert!(order.is_sorted(), "{order:?}");
    // The ctxsw reset touches no clock override.
    let forced = [FECS_FORCE_CLK, GPCCS_FORCE_CLK, BE_FORCE_CLK];
    assert!(gr.writes.iter().all(|(reg, _)| !forced.contains(reg)));
}

#[test]
fn fecs_has_two_seconds_to_answer() {
    let lists = lists();
    let (regions, pascal) = card(&P100_A, &lists);
    for (method, step) in [(FECS_METHOD_BIND, 3), (FECS_METHOD_GOLDEN_SAVE, 5)] {
        for (answer_takes, status) in [(1_900_000, NvStatus::OK), (u32::MAX, TIMEOUT)] {
            let mut gr = Gr {
                slow_method: method,
                answer_takes,
                ..Gr::default()
            };
            let outcome =
                create_golden_diag(&mut gr, 0x10_0000, &regions, &pascal, &CONTEXT_BUFFERS);
            assert_eq!(outcome.status, status);
            if status == TIMEOUT {
                assert_eq!(outcome.step, step);
                // One wait of 2 s for the bind or the save, and short ones.
                assert!((2_000_000..2_001_000).contains(&gr.clock), "{}", gr.clock);
            }
        }
    }
}

#[test]
fn dropped_register_writes_do_not_save_an_image() {
    let lists = lists();
    let (regions, pascal) = card(&P100_A, &lists);
    let mut gr = Gr {
        drops_writes: true,
        ..Gr::default()
    };
    let outcome = create_golden_diag(&mut gr, 0x10_0000, &regions, &pascal, &CONTEXT_BUFFERS);
    assert_eq!(outcome.status, GENERIC);
    let save = (FECS_METHOD_PUSH, FECS_METHOD_GOLDEN_SAVE);
    assert!(!gr.writes.contains(&save));
}

#[test]
fn bad_inputs_are_refused_before_any_register_access() {
    let good = lists();
    let check = |lists: &Lists, masks: &[[u8; 2]], cb: &GlobalCtxBuffers| {
        let (regions, pascal) = card(masks, lists);
        let mut gr = Gr::default();
        let outcome = create_golden_diag(&mut gr, 0x10_0000, &regions, &pascal, cb);
        assert_ne!(outcome.status, NvStatus::OK);
        assert_eq!((outcome.step, gr.accesses), (0, 0));
    };
    for ctx in [
        bytes(&[]),
        bytes(&[0x40_415c, 0]),
        bytes(&[0x10_0cb8, 0, 1]),
        bytes(&[0x42_0000, 0, 1]),
        bytes(&[0x40_415e, 0, 1]),
        bytes(&[0x40_415c, 1, 1]),
        bytes(&[0x40_415c, 0, 1, FIFO_ACCESS, 0, 0]),
    ] {
        check(&Lists { ctx, ..lists() }, &P100_A, &CONTEXT_BUFFERS);
    }
    for bundles in [bytes(&[]), bytes(&[0x2_0000, 1]), bytes(&[0x7006])] {
        check(&Lists { bundles, ..lists() }, &P100_A, &CONTEXT_BUFFERS);
    }
    for methods in [
        bytes(&[]),
        bytes(&[0x0800_c197, 1]),
        bytes(&[0x1800_c097, 1]),
    ] {
        check(&Lists { methods, ..lists() }, &P100_A, &CONTEXT_BUFFERS);
    }
    let mut small = CONTEXT_BUFFERS;
    small.attrib_cb_size = attrib_cb_bytes(28, 6, 3) - 1;
    check(&good, &P100_A, &small);
    let mut bundle = CONTEXT_BUFFERS;
    bundle.bundle_cb_size = 0x1000;
    check(&good, &P100_A, &bundle);
    check(&good, &P100_A, &GlobalCtxBuffers::default());
    // Both PPCs claim TPC 0.
    check(&good, &[[0x05, 0x0b]], &CONTEXT_BUFFERS);

    let (regions, mut pascal) = card(&P100_A, &good);
    let veid = GoldenRegions {
        sw_veid_bundle_init: &good.bundles,
        ..regions
    };
    assert!(validate(&veid, &pascal, &CONTEXT_BUFFERS).is_err());
    assert!(validate(&regions, &pascal, &CONTEXT_BUFFERS).is_ok());
    // A mask in a PPC that is not active.
    pascal.ppc_tpc_masks[5][2] = 0x10;
    assert!(validate(&regions, &pascal, &CONTEXT_BUFFERS).is_err());

    // One TPC of GPC 5 moved to an active PPC 2: the shared check takes it, but a GP100 has no
    // such PPC.
    let (regions, mut pascal) = card(&P100_A, &good);
    let from = usize::from(pascal.ppc_tpc_counts[5][1] > pascal.ppc_tpc_counts[5][0]);
    let moved = 1 << pascal.ppc_tpc_masks[5][from].trailing_zeros();
    pascal.ppc_tpc_masks[5][from] &= !moved;
    pascal.ppc_tpc_counts[5][from] -= 1;
    pascal.ppc_tpc_masks[5][2] = moved;
    pascal.ppc_tpc_counts[5][2] = 1;
    pascal.ppc_masks[5] = 7;
    pascal.min_tpc_per_ppc = 1;
    assert!(super::super::validate_pascal_topology(&regions, &pascal).is_ok());
    assert!(validate(&regions, &pascal, &CONTEXT_BUFFERS).is_err());
}

#[test]
fn cloned_context_header_has_unique_aligned_words() {
    for (index, &(offset, _)) in CLONED_CONTEXT_HEADER.iter().enumerate() {
        assert_eq!(offset & 3, 0);
        assert!(CLONED_CONTEXT_HEADER[..index]
            .iter()
            .all(|&(previous, _)| previous != offset));
    }
    assert!(CLONED_CONTEXT_HEADER
        .iter()
        .any(|&(offset, value)| offset == 0x84 && value == 1));
    assert!(CLONED_CONTEXT_HEADER
        .iter()
        .any(|&(offset, value)| offset == 0x1c && value == 1));
    for offset in [0xa4, 0xa8, 0xf4, 0xf8] {
        assert!(CLONED_CONTEXT_HEADER
            .iter()
            .any(|&(at, value)| at == offset && value == 0));
    }
}
