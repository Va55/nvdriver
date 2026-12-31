use super::super::gr_golden::{MAX_POLLS, TIMEOUT};
use super::*;
extern crate std;
use std::collections::BTreeMap;
use std::vec::Vec;

/// PES masks of a Tesla P100, as in `gp100_gr_init_tests`.
const P100_A: [[u8; 2]; 6] = [
    [0x05, 0x0a],
    [0x0d, 0x02],
    [0x15, 0x0a],
    [0x15, 0x0a],
    [0x15, 0x0a],
    [0x15, 0x0a],
];

const GR_BIT: u32 = 1 << 12;
/// `NV_PMC_ENABLE` with GR, PFIFO and PMU enabled plus bit 0.
const PMC_INITIAL: u32 = 0x3101;
const GR_CFG: u32 = gp100_gr_init::GR_CONFIG;
const FIFO_ACCESS: u32 = 0x40_0500;
const ROP_COUNT: u32 = 0x12_006c;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Read(u32),
    Write(u32, u32),
    Delay(u32),
}

struct Fake {
    registers: BTreeMap<u32, u32>,
    ops: Vec<Op>,
    faults: BTreeMap<u32, u32>,
    fault_at: Option<(u32, usize, u32)>,
    read_counts: BTreeMap<u32, usize>,
    fb_busy_reads: usize,
    fb_stuck: bool,
    hold_gr_clear: bool,
    pgraph_intr_on_cur_ctx: Option<u32>,
}

impl Fake {
    fn new(masks: &[[u8; 2]]) -> Self {
        let mut registers = BTreeMap::from([
            (GR_CFG, 0x0008_0000 | masks.len() as u32),
            (ROP_COUNT, 0x10),
            (FIFO_ACCESS, 0x0001_0001),
            (PMC_ENABLE, PMC_INITIAL),
            (FECS_DMACTL, 0),
            (GPCCS_DMACTL, 0),
            (GR_CUR_CTX, 0x8000_1234),
            (PGRAPH_INTR, 0),
            (MMU_FAULT_STATUS, 0x8000_0002),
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
            registers,
            ops: Vec::new(),
            faults: BTreeMap::new(),
            fault_at: None,
            read_counts: BTreeMap::new(),
            fb_busy_reads: 0,
            fb_stuck: false,
            hold_gr_clear: false,
            pgraph_intr_on_cur_ctx: None,
        }
    }

    fn writes(&self) -> impl DoubleEndedIterator<Item = (usize, u32, u32)> + '_ {
        self.ops
            .iter()
            .enumerate()
            .filter_map(|(index, op)| match op {
                Op::Write(register, value) => Some((index, *register, *value)),
                _ => None,
            })
    }

    fn write_count(&self, register: u32) -> usize {
        self.writes().filter(|(_, reg, _)| *reg == register).count()
    }

    fn last_write(&self, register: u32, value: Option<u32>) -> Option<usize> {
        self.writes().rev().find_map(|(index, reg, val)| {
            (reg == register && value.is_none_or(|wanted| wanted == val)).then_some(index)
        })
    }

    fn read_count(&self, register: u32) -> usize {
        self.ops
            .iter()
            .filter(|op| matches!(op, Op::Read(reg) if *reg == register))
            .count()
    }

    fn delays(&self) -> usize {
        self.ops
            .iter()
            .filter(|op| matches!(op, Op::Delay(_)))
            .count()
    }
}

impl Io for Fake {
    fn read32(&mut self, offset: u32) -> u32 {
        let count = self.read_counts.entry(offset).or_insert(0);
        *count += 1;
        let nth = *count;
        self.ops.push(Op::Read(offset));
        if let Some((register, read_nth, word)) = self.fault_at
            && offset == register
            && nth == read_nth
        {
            return word;
        }
        if let Some(&word) = self.faults.get(&offset) {
            return word;
        }
        if offset == FB_FLUSH {
            if self.fb_stuck {
                return FB_FLUSH_BUSY;
            }
            if self.fb_busy_reads > 0 {
                self.fb_busy_reads -= 1;
                return FB_FLUSH_BUSY;
            }
            return 0;
        }
        self.registers.get(&offset).copied().unwrap_or(0)
    }

    fn write32(&mut self, offset: u32, value: u32) {
        self.ops.push(Op::Write(offset, value));
        if offset == PMC_ENABLE && self.hold_gr_clear && value & GR_BIT == 0 {
            // A reset bit that does not read back clear.
            return;
        }
        if offset == PGRAPH_INTR {
            // W1C: writing 1 clears the observed pending bits.
            let old = self.registers.get(&offset).copied().unwrap_or(0);
            self.registers.insert(offset, old & !value);
            return;
        }
        self.registers.insert(offset, value);
        if offset == GR_CUR_CTX
            && let Some(pending) = self.pgraph_intr_on_cur_ctx
        {
            // A PGRAPH interrupt raised after the reset's exception mask setup.
            let old = self.registers.get(&PGRAPH_INTR).copied().unwrap_or(0);
            self.registers.insert(PGRAPH_INTR, old | pending);
        }
    }

    fn delay_us(&mut self, microseconds: u32) {
        self.ops.push(Op::Delay(microseconds));
    }
}

fn sw_nonctx(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|word| word.to_le_bytes()).collect()
}

fn run(
    fake: &mut Fake,
    gr_pmc_bit: u32,
    list: &[u8],
    clear_engine_faults: bool,
) -> Result<Topology, NvStatus> {
    reset_and_reinit(
        fake,
        &ResetInputs {
            gr_pmc_bit,
            sw_nonctx: list,
            clear_engine_faults,
        },
    )
}

#[test]
fn reset_and_reinit_cycles_only_gr_bit_and_programs_topology() {
    let mut fake = Fake::new(&P100_A);
    fake.fb_busy_reads = 1;
    fake.pgraph_intr_on_cur_ctx = Some(0x0020_0000);
    let list = sw_nonctx(&[0x40_80a0, 7, 0x41_8000, 9]);
    let topology = run(&mut fake, GR_BIT, &list, true).unwrap();
    assert_eq!((topology.gpc_count, topology.tpc_count), (6, 28));
    assert_eq!(topology.rop_count, 16);

    // Exact PMC cycle: read, clear GR, read, settle, set GR, read, settle, poll.
    assert_eq!(
        fake.ops[..10],
        [
            Op::Read(PMC_ENABLE),
            Op::Write(PMC_ENABLE, 0x2101),
            Op::Read(PMC_ENABLE),
            Op::Delay(2),
            Op::Write(PMC_ENABLE, 0x3101),
            Op::Read(PMC_ENABLE),
            Op::Delay(2),
            Op::Read(PMC_ENABLE),
            Op::Read(FECS_DMACTL),
            Op::Read(GPCCS_DMACTL),
        ]
    );
    // GR alone changes; PFIFO bit 8 and PMU bit 13 stay untouched.
    let pmc_writes: Vec<_> = fake
        .writes()
        .filter(|(_, register, _)| *register == PMC_ENABLE)
        .map(|(_, _, value)| value)
        .collect();
    assert_eq!(pmc_writes, [0x2101, 0x3101]);
    for value in pmc_writes {
        assert_eq!(value & PFIFO_PMC_BIT, PFIFO_PMC_BIT);
        assert_eq!(value & NV_PMC_ENABLE_PMU_BIT, NV_PMC_ENABLE_PMU_BIT);
        assert_eq!(value & 1, 1);
    }

    // Scrub polling separates the PMC cycle from PGRAPH init.
    let first_pgraph_write = fake
        .writes()
        .find(|(_, register, _)| (0x40_0000..0x42_0000).contains(register))
        .unwrap()
        .0;
    assert!(first_pgraph_write > 9);
    assert_eq!(fake.ops[first_pgraph_write], Op::Write(FIFO_ACCESS, 0));

    // gp100_gr_init::init effects.
    assert!(fake.last_write(FIFO_ACCESS, Some(0x0001_0001)).is_some());
    assert!(fake.last_write(0x40_0124, Some(2)).is_some());
    assert!(fake.last_write(0x40_9c24, Some(0x000e_0002)).is_some());
    assert!(fake.last_write(0x40_80a0, Some(7)).is_some());
    assert!(fake.last_write(0x41_8000, Some(9)).is_some());

    // Post-init cleanup order: 0x409b00, 0x400100, 0x100e60, 0x2a30, 0x262c, FB flush.
    let init_fifo = fake.last_write(FIFO_ACCESS, Some(0x0001_0001)).unwrap();
    let cur_ctx = fake.last_write(GR_CUR_CTX, Some(0x1234)).unwrap();
    let intr = fake.last_write(PGRAPH_INTR, Some(0x0020_0000)).unwrap();
    let mmu = fake
        .last_write(MMU_FAULT_STATUS, Some(0x8000_0000))
        .unwrap();
    let eng = fake.last_write(0x2a30, Some(0)).unwrap();
    let sched = fake.last_write(0x262c, Some(1)).unwrap();
    let flush = fake.last_write(FB_FLUSH, Some(1)).unwrap();
    assert!(init_fifo < cur_ctx);
    assert!(cur_ctx < intr);
    assert!(intr < mmu);
    assert!(mmu < eng);
    assert!(eng < sched);
    assert!(sched < flush);
    assert_eq!(fake.write_count(GR_CUR_CTX), 1);
    assert_eq!(fake.write_count(MMU_FAULT_STATUS), 1);
    assert_eq!(fake.write_count(0x2a30), 1);
    assert_eq!(fake.write_count(0x262c), 1);
    assert_eq!(fake.write_count(FB_FLUSH), 1);
    // The busy poll is bounded and reads until clear.
    assert_eq!(fake.read_count(FB_FLUSH), 2);
    assert!(flush < fake.ops.len() - 1);

    // No clock overrides, HV/ctxsw reset or GV100 HUB replay-cancel writes.
    for forbidden in [
        0x40_988c, 0x41_a88c, 0x40_8a14, 0x40_9614, 0x40_802c, 0x10_0cbc,
    ] {
        assert_eq!(fake.write_count(forbidden), 0, "{forbidden:#x}");
    }
}

#[test]
fn gr_pmc_bit_and_sw_nonctx_are_validated_before_mmio() {
    let good = sw_nonctx(&[0x40_80a0, 7]);
    for bit in [
        0,
        PFIFO_PMC_BIT,
        NV_PMC_ENABLE_PMU_BIT,
        GR_BIT | 1,
        GR_BIT | PFIFO_PMC_BIT,
    ] {
        let mut fake = Fake::new(&P100_A);
        assert_eq!(
            run(&mut fake, bit, &good, true),
            Err(NvStatus::INVALID_ARGUMENT),
            "{bit:#x}"
        );
        assert!(fake.ops.is_empty(), "{bit:#x}");
    }
    let bad_lists: [Vec<u8>; 6] = [
        Vec::new(),
        [0x40, 0x80, 0xa0, 0].to_vec(),
        sw_nonctx(&[0x40_80a2, 0]),
        sw_nonctx(&[0x10_0c80, 0]),
        sw_nonctx(&[0x42_0000, 0]),
        sw_nonctx(&[FIFO_ACCESS, 1]),
    ];
    for bad in bad_lists {
        let mut fake = Fake::new(&P100_A);
        assert_eq!(
            run(&mut fake, GR_BIT, &bad, true),
            Err(NvStatus::INVALID_ARGUMENT),
            "{bad:x?}"
        );
        assert!(fake.ops.is_empty(), "{bad:x?}");
    }
}

#[test]
fn scrub_timeout_is_bounded_and_leaves_post_init_untouched() {
    for stuck in [FECS_DMACTL, GPCCS_DMACTL] {
        let mut fake = Fake::new(&P100_A);
        fake.registers.insert(stuck, 6);
        let list = sw_nonctx(&[0x40_80a0, 7]);
        assert_eq!(run(&mut fake, GR_BIT, &list, true), Err(TIMEOUT));
        assert_eq!(fake.write_count(PMC_ENABLE), 2);
        // No PGRAPH init, engine-fault clear or FB flush write.
        assert_eq!(
            fake.writes()
                .filter(|(_, register, _)| !matches!(*register, PMC_ENABLE))
                .count(),
            0
        );
        assert_eq!(fake.read_count(FECS_DMACTL), MAX_POLLS as usize);
        assert_eq!(fake.read_count(GPCCS_DMACTL), MAX_POLLS as usize);
        // Two settle delays, and one between each two reads.
        assert_eq!(fake.delays(), MAX_POLLS as usize + 1);
    }
}

#[test]
fn pmc_enable_read_and_write_faults_are_refused() {
    let list = sw_nonctx(&[0x40_80a0, 7]);
    for word in [u32::MAX, 0xbad0_0000, 0xbadf_1100] {
        let mut fake = Fake::new(&P100_A);
        fake.faults.insert(PMC_ENABLE, word);
        assert_eq!(run(&mut fake, GR_BIT, &list, true), Err(TIMEOUT));
        assert_eq!(fake.writes().count(), 0);
    }

    // Readback after the clear write returns a PRI fault word: no set write follows.
    let mut fake = Fake::new(&P100_A);
    fake.fault_at = Some((PMC_ENABLE, 2, 0xbadf_1100));
    assert_eq!(run(&mut fake, GR_BIT, &list, true), Err(TIMEOUT));
    assert_eq!(
        fake.writes().map(|(_, r, v)| (r, v)).collect::<Vec<_>>(),
        [(PMC_ENABLE, 0x2101)]
    );

    // Readback after the set write, then the first poll, reject PRI fault words.
    for nth in [3, 4] {
        let mut fake = Fake::new(&P100_A);
        fake.fault_at = Some((PMC_ENABLE, nth, 0xbadf_1100));
        assert_eq!(run(&mut fake, GR_BIT, &list, true), Err(TIMEOUT));
        let writes: Vec<_> = fake
            .writes()
            .map(|(_, register, value)| (register, value))
            .collect();
        assert_eq!(
            writes,
            [(PMC_ENABLE, 0x2101), (PMC_ENABLE, 0x3101)],
            "nth={nth}"
        );
    }

    // A GR bit that does not read back clear is refused before any further write.
    let mut fake = Fake::new(&P100_A);
    fake.hold_gr_clear = true;
    assert_eq!(run(&mut fake, GR_BIT, &list, true), Err(GENERIC));
    assert_eq!(
        fake.ops,
        [
            Op::Read(PMC_ENABLE),
            Op::Write(PMC_ENABLE, 0x2101),
            Op::Read(PMC_ENABLE),
        ]
    );
}

#[test]
fn pri_faults_on_later_reads_are_refused_before_later_writes() {
    let list = sw_nonctx(&[0x40_80a0, 7]);

    for register in [FECS_DMACTL, GPCCS_DMACTL] {
        let mut fake = Fake::new(&P100_A);
        fake.faults.insert(register, 0xbadf_1100);
        assert_eq!(run(&mut fake, GR_BIT, &list, true), Err(TIMEOUT));
        assert_eq!(fake.ops.last(), Some(&Op::Read(register)));
        assert_eq!(
            fake.writes().filter(|(_, r, _)| *r != PMC_ENABLE).count(),
            0
        );
    }

    // Topology read failure propagates from init and leaves FIFO access restored.
    let mut fake = Fake::new(&P100_A);
    fake.faults.insert(GR_CFG, 0xbadf_0400);
    assert_eq!(run(&mut fake, GR_BIT, &list, true), Err(TIMEOUT));
    for register in [
        GR_CUR_CTX,
        PGRAPH_INTR,
        MMU_FAULT_STATUS,
        0x2a30,
        0x262c,
        FB_FLUSH,
    ] {
        assert_eq!(fake.write_count(register), 0, "{register:#x}");
    }
    assert_eq!(fake.ops.last(), Some(&Op::Write(FIFO_ACCESS, 0x0001_0001)));

    // 0x409b00 read failure stops before its write or any engine-fault clear.
    let mut fake = Fake::new(&P100_A);
    fake.faults.insert(GR_CUR_CTX, 0xbadf_1100);
    assert_eq!(run(&mut fake, GR_BIT, &list, true), Err(TIMEOUT));
    assert_eq!(fake.ops.last(), Some(&Op::Read(GR_CUR_CTX)));
    assert_eq!(fake.write_count(GR_CUR_CTX), 0);
    for register in [MMU_FAULT_STATUS, 0x2a30, 0x262c, FB_FLUSH] {
        assert_eq!(fake.write_count(register), 0, "{register:#x}");
    }

    // 0x400100 read failure stops after the 0x409b00 clear and before engine-fault clears.
    let mut fake = Fake::new(&P100_A);
    fake.faults.insert(PGRAPH_INTR, 0xbadf_1100);
    assert_eq!(run(&mut fake, GR_BIT, &list, true), Err(TIMEOUT));
    assert_eq!(fake.ops.last(), Some(&Op::Read(PGRAPH_INTR)));
    assert_eq!(fake.write_count(GR_CUR_CTX), 1);
    for register in [MMU_FAULT_STATUS, 0x2a30, 0x262c, FB_FLUSH] {
        assert_eq!(fake.write_count(register), 0, "{register:#x}");
    }

    // 0x100e60 read failure stops before its W1C and the PFIFO/flush steps.
    let mut fake = Fake::new(&P100_A);
    fake.faults.insert(MMU_FAULT_STATUS, u32::MAX);
    assert_eq!(run(&mut fake, GR_BIT, &list, true), Err(TIMEOUT));
    assert_eq!(fake.ops.last(), Some(&Op::Read(MMU_FAULT_STATUS)));
    assert_eq!(fake.write_count(MMU_FAULT_STATUS), 0);
    for register in [0x2a30, 0x262c, FB_FLUSH] {
        assert_eq!(fake.write_count(register), 0, "{register:#x}");
    }

    // FB flush readback PRI failure is refused instead of treated as done.
    let mut fake = Fake::new(&P100_A);
    fake.faults.insert(FB_FLUSH, 0xbadf_0400);
    assert_eq!(run(&mut fake, GR_BIT, &list, true), Err(TIMEOUT));
    assert_eq!(fake.ops.last(), Some(&Op::Read(FB_FLUSH)));
    assert_eq!(fake.write_count(FB_FLUSH), 1);
    assert!(fake.last_write(FB_FLUSH, Some(1)).unwrap() < fake.ops.len() - 1);
}

#[test]
fn clear_engine_faults_false_skips_pfifo_and_mmu_latches() {
    let mut fake = Fake::new(&P100_A);
    fake.pgraph_intr_on_cur_ctx = Some(0x0020_0000);
    let list = sw_nonctx(&[0x40_80a0, 7]);
    assert!(run(&mut fake, GR_BIT, &list, false).is_ok());
    assert_eq!(fake.write_count(GR_CUR_CTX), 1);
    assert_eq!(fake.write_count(FB_FLUSH), 1);
    assert!(
        fake.last_write(PGRAPH_INTR, Some(0x0020_0000)).unwrap()
            > fake.last_write(GR_CUR_CTX, Some(0x1234)).unwrap()
    );
    assert_eq!(fake.read_count(MMU_FAULT_STATUS), 0);
    for register in [MMU_FAULT_STATUS, 0x2a30, 0x262c] {
        assert_eq!(fake.write_count(register), 0, "{register:#x}");
    }
}

#[test]
fn clear_engine_faults_true_clears_latches_and_skips_zero_status() {
    let list = sw_nonctx(&[0x40_80a0, 7]);
    let mut fake = Fake::new(&P100_A);
    fake.pgraph_intr_on_cur_ctx = Some(0x0020_0000);
    assert!(run(&mut fake, GR_BIT, &list, true).is_ok());
    assert_eq!(fake.write_count(MMU_FAULT_STATUS), 1);
    assert_eq!(fake.write_count(0x2a30), 1);
    assert_eq!(fake.write_count(0x262c), 1);
    assert_eq!(fake.write_count(PGRAPH_INTR), 2);
    assert!(fake.last_write(PGRAPH_INTR, Some(0x0020_0000)).is_some());

    // A zero 0x100e60 status word is read but not written.
    let mut fake = Fake::new(&P100_A);
    fake.registers.insert(MMU_FAULT_STATUS, 0);
    assert!(run(&mut fake, GR_BIT, &list, true).is_ok());
    assert_eq!(fake.read_count(MMU_FAULT_STATUS), 1);
    assert_eq!(fake.write_count(MMU_FAULT_STATUS), 0);
    assert_eq!(fake.write_count(0x2a30), 1);
    assert_eq!(fake.write_count(0x262c), 1);

    // A zero NV_PGRAPH_INTR skips the post-init W1C write.
    let mut fake = Fake::new(&P100_A);
    assert!(run(&mut fake, GR_BIT, &list, true).is_ok());
    assert_eq!(fake.write_count(PGRAPH_INTR), 1); // only init's W1C-all
    let cur_ctx = fake.last_write(GR_CUR_CTX, Some(0x1234)).unwrap();
    assert!(fake
        .ops
        .iter()
        .enumerate()
        .any(|(i, op)| i > cur_ctx && *op == Op::Read(PGRAPH_INTR)));
}

#[test]
fn init_failure_propagates_without_post_init_clears() {
    let list = sw_nonctx(&[0x40_80a0, 7]);
    for (register, value) in [
        (GR_CFG, 0),
        (GR_CFG, 7),
        (ROP_COUNT, 0),
        (ROP_COUNT, 17),
        (0x50_2608, 0),
        (0x50_0c34, 0x0b),
    ] {
        let mut fake = Fake::new(&P100_A);
        fake.registers.insert(register, value);
        assert_eq!(
            run(&mut fake, GR_BIT, &list, true),
            Err(GENERIC),
            "{register:#x}"
        );
        assert_eq!(fake.write_count(PMC_ENABLE), 2);
        assert_eq!(fake.read_count(FECS_DMACTL), 1);
        assert_eq!(fake.read_count(GPCCS_DMACTL), 1);
        // init restores FIFO access on failure.
        assert!(fake.last_write(FIFO_ACCESS, Some(0x0001_0001)).is_some());
        for cleared in [GR_CUR_CTX, MMU_FAULT_STATUS, 0x2a30, 0x262c, FB_FLUSH] {
            assert_eq!(fake.write_count(cleared), 0, "{register:#x} {cleared:#x}");
        }
        assert_eq!(fake.write_count(PGRAPH_INTR), 0, "{register:#x}");
    }
}

#[test]
fn fb_flush_timeout_is_bounded() {
    let mut fake = Fake::new(&P100_A);
    fake.fb_stuck = true;
    let list = sw_nonctx(&[0x40_80a0, 7]);
    assert_eq!(run(&mut fake, GR_BIT, &list, true), Err(TIMEOUT));
    assert_eq!(fake.write_count(FB_FLUSH), 1);
    assert_eq!(fake.read_count(FB_FLUSH), MAX_POLLS as usize);
    // Two settle delays, and one between each two reads.
    assert_eq!(fake.delays(), MAX_POLLS as usize + 1);
}
