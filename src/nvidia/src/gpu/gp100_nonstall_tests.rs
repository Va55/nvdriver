extern crate std;

use super::*;
use std::collections::HashMap;
use std::vec::Vec;

const CHAIN: u32 = 0x8000_0000;

fn engine_type(kind: u32) -> u32 {
    kind << 2 | 3 | CHAIN
}
fn data(inst: u32) -> u32 {
    inst << 26 | 1 | CHAIN
}
fn enum_intr(intr: u32) -> u32 {
    intr << 15 | 8 | 2
}

/// Synthetic GP100-like table: GR on bit 12, LCE0..5 on bits 5, 6, 7, 10, 11, 13.
fn ptop() -> Vec<u32> {
    let mut t = std::vec![engine_type(0), data(0), enum_intr(12)];
    for (inst, intr) in [(0, 5), (1, 6), (2, 7), (3, 10), (4, 11), (5, 13)] {
        t.extend([engine_type(0x13), data(inst), enum_intr(intr)]);
    }
    // a non-engine record (type 0x0e, no interrupt) and padding
    t.extend([engine_type(0x0e), data(0), 2]);
    t.resize(64, 0);
    t
}

#[derive(Default)]
struct Mock {
    regs: HashMap<u32, u32>,
    writes: Vec<(u32, u32)>,
}

impl Mock {
    fn set(&mut self, a: u32, v: u32) {
        self.regs.insert(a, v);
    }
    fn wrote(&self, a: u32) -> Vec<u32> {
        self.writes
            .iter()
            .filter(|w| w.0 == a)
            .map(|w| w.1)
            .collect()
    }
}

impl Bar0 for Mock {
    fn rd(&mut self, a: u32) -> u32 {
        *self.regs.get(&a).unwrap_or(&0)
    }
    fn wr(&mut self, a: u32, v: u32) {
        self.writes.push((a, v));
        // write-1-to-clear sources
        if a == GR_NONSTALL_STATUS || (CE_INTR_STATUS..CE_INTR_STATUS + 9 * CE_STRIDE).contains(&a)
        {
            let cur = self.rd(a);
            self.regs.insert(a, cur & !v);
        }
    }
}

fn routing() -> Routing {
    let t = ptop();
    Routing::from_ptop(|i| Some(t[i as usize]), 0x07).expect("valid PTOP")
}

/// Registers with plain write semantics plus W1C on `NV_PFIFO_INTR_0` and the PBDMA status
/// words `0x40108`/`0x40148` (per PBDMA), as the hardware treats them.
struct FifoMock(HashMap<u32, u32>);
impl Bar0 for FifoMock {
    fn rd(&mut self, a: u32) -> u32 {
        *self.0.get(&a).unwrap_or(&0)
    }
    fn wr(&mut self, a: u32, v: u32) {
        let pbdma = (PBDMA_BASE..PBDMA_BASE + 14 * PBDMA_STRIDE).contains(&a);
        let pbdma_status = pbdma && matches!(a & (PBDMA_STRIDE - 1), 0x108 | 0x148);
        if a == PFIFO_INTR_0 || pbdma_status {
            let cur = self.rd(a);
            self.0.insert(a, cur & !v);
        } else {
            self.0.insert(a, v);
        }
    }
}

#[test]
fn enable_pfifo_interrupts_writes_the_fifo_load_enables() {
    let mut m = FifoMock(HashMap::new());
    assert_eq!(PFIFO_CFG0, 0x2004);
    // NV_PFIFO_CFG0 (0x2004) carries the PBDMA count; 0x204 is the separate PBDMA
    // enable-mask register and must not drive the count.
    m.0.insert(0x2004, 0x3);
    m.0.insert(0x204, 0x5);
    m.0.insert(PFIFO_INTR_0, 0x0000_0100);
    m.0.insert(PFIFO_INTR_EN_0, 0x1234_5678);
    m.0.insert(PFIFO_SCHEDULER_REG, 0x0000_00ff);
    for pbdma in 0..3u32 {
        let base = 0x40000 + pbdma * 0x2000;
        m.0.insert(base + 0x13c, 0xefff_feff);
        m.0.insert(base + 0x10c, 0x0000_0001);
        m.0.insert(base + 0x14c, 0x0000_0002);
        m.0.insert(base + 0x108, u32::MAX);
        m.0.insert(base + 0x148, u32::MAX);
    }
    let mut saved = PfifoInterrupts::zeroed();
    let (after, pbdma_before) = enable_pfifo_interrupts(&mut m, &mut saved);
    assert_eq!(after, PFIFO_INTR_ENABLE_MASK);
    assert_eq!(pbdma_before, 0x0000_0001);
    assert_eq!(m.rd(PFIFO_INTR_EN_0), PFIFO_INTR_ENABLE_MASK);
    assert_eq!(m.rd(PFIFO_SCHEDULER_REG), PFIFO_SCHEDULER_MASK);
    for pbdma in 0..3u32 {
        let base = 0x40000 + pbdma * 0x2000;
        assert_eq!(m.rd(base + 0x10c), 0xffff_f7ff);
        assert_eq!(m.rd(base + 0x13c), 0xefff_f6ff);
        assert_eq!(m.rd(base + 0x14c), u32::MAX);
        // Pending status is never written at start.
        assert_eq!(m.rd(base + 0x108), u32::MAX);
        assert_eq!(m.rd(base + 0x148), u32::MAX);
    }
    assert_eq!(m.rd(0x40000 + 3 * 0x2000 + 0x10c), 0, "PBDMA 3 left alone");
    assert_eq!(saved.pbdmas, 3);
    assert_eq!(saved.intr_en, 0x1234_5678);
    assert_eq!(saved.scheduler, 0x0000_00ff);
    assert_eq!(saved.pbdma_rmw[0], 0xefff_feff);
    assert_eq!(saved.pbdma_en0[0], 0x0000_0001);
    assert_eq!(saved.pbdma_en1[0], 0x0000_0002);
}

#[test]
fn enable_pfifo_interrupts_clamps_the_pbdma_count() {
    let mut m = FifoMock(HashMap::new());
    m.0.insert(0x2004, 0xff);
    m.0.insert(0x204, 0x1);
    let mut saved = PfifoInterrupts::zeroed();
    let _ = enable_pfifo_interrupts(&mut m, &mut saved);
    let last = 0x40000 + 13 * 0x2000;
    assert_eq!(saved.pbdmas, PFIFO_MAX_PBDMAS);
    assert_eq!(m.rd(last + 0x10c), 0xffff_f7ff, "PBDMA 13 enabled");
    assert_eq!(m.rd(last + 0x2000 + 0x10c), 0, "PBDMA 14 not touched");
    m.0.insert(0x2004, 0);
    let mut empty = FifoMock(HashMap::new());
    let mut saved0 = PfifoInterrupts::zeroed();
    let _ = enable_pfifo_interrupts(&mut empty, &mut saved0);
    assert_eq!(saved0.pbdmas, 0);
    assert_eq!(empty.rd(0x4010c), 0, "a count of 0 enables no PBDMA");
}

#[test]
fn enable_pfifo_interrupts_keeps_pending_fifo_and_pbdma_status() {
    let mut m = FifoMock(HashMap::new());
    m.0.insert(PFIFO_CFG0, 0x2);
    m.0.insert(PFIFO_INTR_0, 0x2000_0001);
    m.0.insert(0x40108, 0x0100_0000);
    m.0.insert(0x42148, 0x0000_0010);
    let mut saved = PfifoInterrupts::zeroed();
    let _ = enable_pfifo_interrupts(&mut m, &mut saved);
    assert_eq!(m.rd(PFIFO_INTR_0), 0x2000_0001, "pending PFIFO status kept");
    assert_eq!(m.rd(0x40108), 0x0100_0000, "pending PBDMA INTR_0 kept");
    assert_eq!(m.rd(0x42148), 0x0000_0010, "pending PBDMA INTR_1 kept");
    // The mock clears on any write to those W1C words, so non-zero read-back means no
    // write-1-to-clear status write happened at start.
}

#[test]
fn restore_pfifo_interrupts_returns_the_saved_configuration() {
    let mut m = FifoMock(HashMap::new());
    m.0.insert(PFIFO_CFG0, 0x2);
    m.0.insert(PFIFO_SCHEDULER_REG, 0x1111_2222);
    m.0.insert(PFIFO_INTR_EN_0, 0x3333_4444);
    m.0.insert(0x4013c, 0x5555_6666);
    m.0.insert(0x4010c, 0x7777_8888);
    m.0.insert(0x4014c, 0x9999_aaaa);
    m.0.insert(0x4213c, 0xbbbb_cccc);
    m.0.insert(0x4210c, 0xdddd_eeee);
    m.0.insert(0x4214c, 0x1111_1111);
    let mut saved = PfifoInterrupts::zeroed();
    let _ = enable_pfifo_interrupts(&mut m, &mut saved);
    restore_pfifo_interrupts(&mut m, &saved);
    assert_eq!(m.rd(PFIFO_SCHEDULER_REG), 0x1111_2222);
    assert_eq!(m.rd(PFIFO_INTR_EN_0), 0x3333_4444);
    assert_eq!(m.rd(0x4013c), 0x5555_6666);
    assert_eq!(m.rd(0x4010c), 0x7777_8888);
    assert_eq!(m.rd(0x4014c), 0x9999_aaaa);
    assert_eq!(m.rd(0x4213c), 0xbbbb_cccc);
    assert_eq!(m.rd(0x4210c), 0xdddd_eeee);
    assert_eq!(m.rd(0x4214c), 0x1111_1111);
    // PBDMA 2 was not visited by a count of 2 and stays untouched.
    assert_eq!(m.rd(0x4413c), 0);
}

#[test]
fn restore_pfifo_interrupts_restores_an_all_zero_saved_configuration() {
    // A zero PBDMA count with zero scheduler and PFIFO enable values is still a valid saved
    // configuration: enable_pfifo_interrupts wrote the scheduler and PFIFO enables, so restore
    // must write the saved zeros back.
    let mut m = FifoMock(HashMap::new());
    m.0.insert(PFIFO_CFG0, 0);
    m.0.insert(PFIFO_SCHEDULER_REG, 0);
    m.0.insert(PFIFO_INTR_EN_0, 0);
    let mut saved = PfifoInterrupts::zeroed();
    let _ = enable_pfifo_interrupts(&mut m, &mut saved);
    assert_eq!(m.rd(PFIFO_SCHEDULER_REG), PFIFO_SCHEDULER_MASK);
    assert_eq!(m.rd(PFIFO_INTR_EN_0), PFIFO_INTR_ENABLE_MASK);
    restore_pfifo_interrupts(&mut m, &saved);
    assert_eq!(m.rd(PFIFO_SCHEDULER_REG), 0);
    assert_eq!(m.rd(PFIFO_INTR_EN_0), 0);
    assert_eq!(m.rd(0x4010c), 0, "a zero PBDMA count visits no PBDMA");
}

#[test]
fn pci_present_mask_limits_lces_to_the_pcie_p100_only() {
    use crate::rmapi::providers::kernel_ce::GP100_PCIE_PRESENT;
    assert_eq!(GP100_PCIE_PRESENT, 0x07);
    assert_eq!(pci_present_mask(0x15f8_10de), GP100_PCIE_PRESENT);
    assert_eq!(pci_present_mask(0x15f9_10de), u32::MAX);
    assert_eq!(pci_present_mask(u32::MAX), u32::MAX);
    assert_eq!(pci_present_mask(0), u32::MAX);
    let t = ptop();
    let read = |i: u32| Some(t[i as usize]);
    let p100 = Routing::from_ptop(read, pci_present_mask(0x15f8_10de)).expect("valid PTOP");
    assert_eq!(&p100.ce_bit[..4], &[5, 6, 7, u32::MAX]);
    let other = Routing::from_ptop(read, pci_present_mask(0x15f9_10de)).expect("valid PTOP");
    assert_eq!(other.ce_bit[..6], [5, 6, 7, 10, 11, 13]);
    assert_eq!(other.ce_bit[6..], [u32::MAX, u32::MAX, u32::MAX]);
    assert_eq!(p100.gr_bit, other.gr_bit);
}

#[test]
fn ptop_decodes_gr_and_present_lces_only() {
    let r = routing();
    assert_eq!(r.gr_bit, 12);
    assert_eq!(&r.ce_bit[..4], &[5, 6, 7, u32::MAX]);
    assert!(r.ce_bit[3..].iter().all(|&b| b == u32::MAX));
    assert_eq!(r.nonstall_mask(), 1 << 12 | 1 << 5 | 1 << 6 | 1 << 7);
    assert_eq!(r.gr_stall_mask(), 1 << 12);
    assert_eq!(r.stall_mask(), 1 << 12 | PFIFO_STALL_BIT);
}

#[test]
fn ptop_all_ones_fails_closed_and_empty_table_decodes_nothing() {
    let r = Routing::from_ptop(|_| Some(u32::MAX), 0x07);
    assert_eq!(r, Err(PtopError::Bar0Failed));
    let r = Routing::from_ptop(|_| Some(0), 0x07).expect("empty table");
    assert_eq!(r, Routing::NONE);
}

#[test]
fn top_clears_gr_and_ce_sources_and_reports_slots() {
    let r = routing();
    let mut m = Mock::default();
    m.set(PMC_INTR_NONSTALL, 1 << 12 | 1 << 6);
    m.set(GR_NONSTALL_STATUS, 2);
    m.set(CE_INTR_STATUS + CE_STRIDE, 2 | 1);
    let t = top(&mut m, &r, r.nonstall_mask(), 0);
    assert!(t.claimed);
    assert_eq!(t.slots, 1 << SLOT_GR0 | 1 << slot_of_lce(1));
    assert_eq!(t.stuck, 0);
    assert_eq!(m.wrote(GR_NONSTALL_STATUS), [2]);
    // only the non-stall bit is cleared; the blocking-pipe bit belongs to the stall service
    assert_eq!(m.wrote(CE_INTR_STATUS + CE_STRIDE), [2]);
    assert_eq!(m.rd(CE_INTR_STATUS + CE_STRIDE), 1);
    assert!(m.wrote(PMC_INTR_EN_CLEAR_NONSTALL).is_empty());
    assert!(m.wrote(PMC_INTR_EN_CLEAR_STALL).is_empty());
    // the caller re-arms; top never does
    assert!(m.wrote(MSI_REARM).is_empty());
}

#[test]
fn top_masks_a_bit_whose_source_shows_nothing() {
    let r = routing();
    let mut m = Mock::default();
    m.set(PMC_INTR_NONSTALL, 1 << 7);
    let t = top(&mut m, &r, r.nonstall_mask(), 0);
    assert!(t.claimed);
    assert_eq!(t.slots, 0);
    assert_eq!(t.stuck, 1 << 7);
    assert_eq!(m.wrote(PMC_INTR_EN_CLEAR_NONSTALL), [1 << 7]);
}

#[test]
fn top_ignores_bits_outside_the_mask_and_unclaimed_interrupts() {
    let r = routing();
    let mut m = Mock::default();
    m.set(PMC_INTR_NONSTALL, 1 << 10 | 1 << 12);
    m.set(GR_NONSTALL_STATUS, 2);
    // GR was masked earlier (stuck): only LCE bits enabled
    let t = top(&mut m, &r, 1 << 5 | 1 << 6 | 1 << 7, 0);
    assert_eq!(t, Top::default());
    assert!(m.writes.is_empty());
}

#[test]
fn top_masks_our_stall_bits_for_the_thread_and_leaves_foreign_ones_enabled() {
    let r = routing();
    let mut m = Mock::default();
    m.set(PMC_INTR_STALL, 1 << 12 | PFIFO_STALL_BIT | 1 << 24);
    m.set(PMC_INTR_EN_STALL, 1 << 12 | PFIFO_STALL_BIT | 1 << 24);
    let t = top(&mut m, &r, r.nonstall_mask(), r.stall_mask());
    assert!(t.claimed && t.stall);
    assert_eq!(t.foreign, 1 << 24);
    assert_eq!(
        m.wrote(PMC_INTR_EN_CLEAR_STALL),
        [1 << 12 | PFIFO_STALL_BIT]
    );
}

#[test]
fn top_leaves_the_foreign_replayable_fault_stall_bit_enabled_without_stall_service() {
    // Pascal enables the replayable fault source (NV_PMC_INTR_0 bit 9, 0x200) independently;
    // with non-stall-only mode (zero stall service mask) the top half must neither mask it nor
    // claim the interrupt.
    let r = routing();
    let mut m = Mock::default();
    m.set(PMC_INTR_STALL, 0x200);
    m.set(PMC_INTR_EN_STALL, 0x200);
    let t = top(&mut m, &r, r.nonstall_mask(), 0);
    assert!(!t.claimed && !t.stall);
    assert_eq!(t.foreign, 0x200);
    assert!(m.writes.is_empty());
}

#[test]
fn top_services_a_pfifo_only_stall_without_pgraph() {
    let r = routing();
    let mut m = Mock::default();
    m.set(PMC_INTR_STALL, PFIFO_STALL_BIT);
    let t = top(&mut m, &r, 0, r.stall_mask());
    assert!(t.claimed && t.stall);
    assert_eq!(t.foreign, 0);
    assert_eq!(m.wrote(PMC_INTR_EN_CLEAR_STALL), [r.stall_mask()]);
}

#[test]
fn top_stall_bit_is_seen_even_when_the_enable_does_not_read_back() {
    let r = routing();
    let mut m = Mock::default();
    m.set(PMC_INTR_STALL, 1 << 12);
    let t = top(&mut m, &r, 0, r.gr_stall_mask());
    assert!(t.stall);
    assert_eq!(t.foreign, 0);
}

#[test]
fn top_without_stall_service_leaves_a_pending_disabled_stall_bit_alone() {
    let r = routing();
    let mut m = Mock::default();
    m.set(PMC_INTR_STALL, 1 << 12);
    let t = top(&mut m, &r, r.nonstall_mask(), 0);
    assert_eq!(t, Top::default());
    assert!(m.writes.is_empty());
}

#[test]
fn top_on_a_lost_gpu_does_nothing() {
    let r = routing();
    let mut m = Mock::default();
    m.set(PMC_INTR_STALL, u32::MAX);
    m.set(PMC_INTR_EN_STALL, u32::MAX);
    m.set(PMC_INTR_NONSTALL, u32::MAX);
    let t = top(&mut m, &r, r.nonstall_mask(), r.gr_stall_mask());
    assert_eq!(t, Top::default());
    assert!(m.writes.is_empty());
}

#[test]
fn storm_guard_trips_only_above_the_limit_inside_one_window() {
    let (mut s, mut c) = (0u64, 0u32);
    let t0 = 5_000_000_000u64;
    let mut tripped = false;
    for i in 0..STORM_LIMIT {
        let (ns, nc, trip) = storm_tick(s, c, t0 + u64::from(i));
        s = ns;
        c = nc;
        tripped |= trip;
    }
    assert!(!tripped);
    assert_eq!(c, STORM_LIMIT);
    let (_, _, trip) = storm_tick(s, c, t0 + STORM_WINDOW_NS - 1);
    assert!(trip);
    // a new window starts the count again
    let (ns, nc, trip) = storm_tick(s, c, t0 + STORM_WINDOW_NS);
    assert_eq!((ns, nc, trip), (t0 + STORM_WINDOW_NS, 1, false));
    // a clock going backwards never trips
    assert_eq!(storm_tick(t0, 10, t0 - 1), (t0 - 1, 1, false));
}

#[test]
fn stall_guard_has_its_own_lower_limit() {
    let (mut s, mut c) = (0u64, 0u32);
    let mut trips = 0;
    for i in 0..=STALL_LIMIT {
        let (ns, nc, trip) = stall_tick(s, c, 1_000 + u64::from(i));
        s = ns;
        c = nc;
        trips += u32::from(trip);
    }
    assert_eq!(trips, 1);
    const { assert!(STALL_LIMIT < STORM_LIMIT) };
}

#[test]
fn packing() {
    assert_eq!(pack_source_enables(2, [7, 0x1ff, 0]), 0x00ff_0702);
    assert_eq!(pack_seen(0b1011, 70_000), 0xffff_000b);
}

/// `NV_PMC_INTR(0)` reads come from a script (the last value repeats); writes are recorded.
struct Script {
    stall: Vec<u32>,
    reads: usize,
    writes: Vec<(u32, u32)>,
}

impl Script {
    fn new(stall: &[u32]) -> Self {
        Self {
            stall: stall.to_vec(),
            reads: 0,
            writes: Vec::new(),
        }
    }
    fn wrote(&self) -> Vec<(u32, u32)> {
        self.writes.clone()
    }
}

impl Bar0 for Script {
    fn rd(&mut self, a: u32) -> u32 {
        assert_eq!(a, PMC_INTR_STALL);
        let v = self.stall[self.reads.min(self.stall.len() - 1)];
        self.reads += 1;
        v
    }
    fn wr(&mut self, a: u32, v: u32) {
        self.writes.push((a, v));
    }
}

const GR: u32 = 1 << 12;

#[test]
fn rearm_enables_the_stall_bit_after_one_clean_service() {
    let mut io = Script::new(&[0, 0]);
    let mut n = 0;
    let r = service_and_rearm(&mut io, GR, STALL_REARM_ROUNDS, |_| n += 1);
    assert_eq!(
        r,
        Rearm {
            enabled: true,
            services: 1,
            races: 0,
            faulted: false,
        }
    );
    assert_eq!(n, 1);
    assert_eq!(io.wrote(), [(PMC_INTR_EN_SET_STALL, GR)]);
}

#[test]
fn rearm_services_a_trap_that_arrived_after_the_service_instead_of_parking_it() {
    // The latch of report 34: the next software-method trap is pending (masked) when the
    // thread looks. It must be serviced and the bit enabled, not left masked for good.
    let mut io = Script::new(&[GR, 0, 0]);
    let mut n = 0;
    let r = service_and_rearm(&mut io, GR, STALL_REARM_ROUNDS, |_| n += 1);
    assert_eq!(
        r,
        Rearm {
            enabled: true,
            services: 2,
            races: 1,
            faulted: false,
        }
    );
    assert_eq!(n, 2);
    assert_eq!(io.wrote(), [(PMC_INTR_EN_SET_STALL, GR)]);
}

#[test]
fn rearm_takes_back_a_trap_that_raced_the_enable() {
    let mut io = Script::new(&[0, GR, 0, 0]);
    let r = service_and_rearm(&mut io, GR, STALL_REARM_ROUNDS, |_| {});
    assert_eq!(
        r,
        Rearm {
            enabled: true,
            services: 2,
            races: 1,
            faulted: false,
        }
    );
    assert_eq!(
        io.wrote(),
        [
            (PMC_INTR_EN_SET_STALL, GR),
            (PMC_INTR_EN_CLEAR_STALL, GR),
            (PMC_INTR_EN_SET_STALL, GR),
        ]
    );
}

#[test]
fn rearm_gives_up_masked_after_the_round_limit() {
    let mut io = Script::new(&[GR]);
    let mut n = 0;
    let r = service_and_rearm(&mut io, GR, STALL_REARM_ROUNDS, |_| n += 1);
    assert!(!r.enabled);
    assert_eq!(r.services, STALL_REARM_ROUNDS);
    assert_eq!(r.races, STALL_REARM_ROUNDS);
    assert_eq!(n, STALL_REARM_ROUNDS);
    // the bit was never enabled while it was pending
    assert!(io.wrote().is_empty());
}

#[test]
fn rearm_ignores_other_pending_stall_bits() {
    let mut io = Script::new(&[1 << 5 | 1 << 30]);
    let r = service_and_rearm(&mut io, GR, STALL_REARM_ROUNDS, |_| {});
    assert!(r.enabled);
    assert_eq!((r.services, r.races), (1, 0));
}

#[test]
fn rearm_without_a_stall_bit_or_on_a_lost_gpu() {
    let mut io = Script::new(&[GR]);
    let mut n = 0;
    assert_eq!(
        service_and_rearm(&mut io, 0, 4, |_| n += 1),
        Rearm::default()
    );
    assert_eq!(n, 0);
    assert!(io.wrote().is_empty());
    let mut io = Script::new(&[u32::MAX]);
    let r = service_and_rearm(&mut io, GR, 4, |_| {});
    assert!(r.enabled);
    assert_eq!(r.services, 1);
}

#[test]
fn first_park_packing() {
    assert_eq!(pack_first_park(5, false), 5);
    assert_eq!(pack_first_park(0x1_2345, true), 0x1_ffff);
}

#[test]
fn parked_ms_from_the_park_to_the_kick() {
    let t0 = 7_000_000_000u64;
    assert_eq!(parked_ms(t0, t0 + 1_000_999_999), 1000);
    assert_eq!(parked_ms(t0, t0), 0);
    // no park time, a clock going backwards, a park older than u32 ms
    assert_eq!(parked_ms(0, t0), 0);
    assert_eq!(parked_ms(t0, t0 - 1), 0);
    assert_eq!(parked_ms(1, u64::MAX), u32::MAX);
}

#[test]
fn every_park_and_kick_note_stops_at_the_cap() {
    let mut taken = 0u32;
    let mut notes = 0;
    for _ in 0..EVERY_NOTE_CAP + 10 {
        if let Some(n) = note_take(taken) {
            taken = n;
            notes += 1;
        }
    }
    assert_eq!((notes, taken), (EVERY_NOTE_CAP, EVERY_NOTE_CAP));
    assert_eq!(note_take(u32::MAX), None);
    const { assert!(note::KICK != note::PARK && note::KICK > note::FIRST_PARK) };
}

#[test]
fn top_and_rearm_treat_pri_fault_words_as_faulted() {
    let mut routing = Routing {
        gr_bit: 12,
        ce_bit: [u32::MAX; MAX_LCE],
    };
    routing.ce_bit[0] = 5;
    let nonstall_mask = (1 << 12) | (1 << 5);
    let stall_mask = 1 << 12;

    // PRI fault on PMC_INTR_STALL or non-stall without stall pending: unclaimed, no writes.
    for (stall_word, raw_word) in [
        (0xbadf_5002, 0),
        (0, 0xbadf_5002),
        (0xbad0_1000, 0xbad0_1000),
    ] {
        let mut io = Mock::default();
        io.set(PMC_INTR_STALL, stall_word);
        io.set(PMC_INTR_EN_STALL, 1 << 8);
        io.set(PMC_INTR_NONSTALL, raw_word);
        let t = top(&mut io, &routing, nonstall_mask, stall_mask);
        assert_eq!(t, Top::default());
        assert!(io.writes.is_empty());
    }

    // Valid owned stall pending with a PRI-faulted PMC_INTR_NONSTALL still claims and masks stall.
    {
        let mut io = Mock::default();
        io.set(PMC_INTR_STALL, stall_mask);
        io.set(PMC_INTR_EN_STALL, stall_mask);
        io.set(PMC_INTR_NONSTALL, 0xbadf_5002);
        let t = top(&mut io, &routing, nonstall_mask, stall_mask);
        assert!(t.claimed && t.stall);
        assert_eq!(t.slots, 0);
        assert_eq!(t.stuck, 0);
        assert_eq!(
            io.writes.as_slice(),
            &[(PMC_INTR_EN_CLEAR_STALL, stall_mask)]
        );
    }

    // Valid non-stall pending with a non-0xffff_ffff PRI-faulted PMC_INTR_STALL still drains non-stall
    // without touching stall enable or synthesizing foreign stall bits.
    {
        let mut io = Mock::default();
        io.set(PMC_INTR_STALL, 0xbad0_0000 | stall_mask);
        io.set(PMC_INTR_EN_STALL, 1 << 8);
        io.set(PMC_INTR_NONSTALL, 1 << 12);
        io.set(GR_NONSTALL_STATUS, NONSTALL_BIT);
        let t = top(&mut io, &routing, nonstall_mask, stall_mask);
        assert!(t.claimed && !t.stall);
        assert_eq!(t.foreign, 0);
        assert_eq!(t.slots, 1 << SLOT_GR0);
        assert_eq!(t.stuck, 0);
        assert_eq!(io.writes.as_slice(), &[(GR_NONSTALL_STATUS, NONSTALL_BIT)]);
    }

    // PRI fault on PMC_INTR_EN_STALL: does not synthesize foreign stall bits.
    {
        let mut io = Mock::default();
        io.set(PMC_INTR_STALL, 1 << 3);
        io.set(PMC_INTR_EN_STALL, 0xbadf_5008);
        io.set(PMC_INTR_NONSTALL, 0);
        let t = top(&mut io, &routing, nonstall_mask, stall_mask);
        assert_eq!(t.foreign, 0);
        assert!(!t.claimed);
    }

    // PRI fault on GR_NONSTALL_STATUS and CE_INTR_STATUS with bit 1 set (0xbadf_5002):
    // must NOT write W1C or report event slots; masks both stuck bits instead.
    {
        let mut io = Mock::default();
        io.set(PMC_INTR_STALL, 0);
        io.set(PMC_INTR_EN_STALL, 0);
        io.set(PMC_INTR_NONSTALL, nonstall_mask);
        io.set(GR_NONSTALL_STATUS, 0xbadf_5002);
        io.set(CE_INTR_STATUS, 0xbad0_0002);
        let t = top(&mut io, &routing, nonstall_mask, stall_mask);
        assert!(t.claimed);
        assert_eq!(t.slots, 0);
        assert_eq!(t.stuck, nonstall_mask);
        assert_eq!(
            io.writes.as_slice(),
            &[(PMC_INTR_EN_CLEAR_NONSTALL, nonstall_mask)]
        );
    }

    // Non-u32::MAX PRI fault on first PMC_INTR_STALL read stops retrying after 1 service (no enable write, no fake races).
    let mut io = Script::new(&[0xbadf_5000 | GR]);
    let r = service_and_rearm(&mut io, GR, 4, |_| {});
    assert_eq!(
        r,
        Rearm {
            enabled: false,
            services: 1,
            races: 0,
            faulted: true,
        }
    );
    assert!(io.wrote().is_empty());

    // Clean first read followed by PRI-faulted post-enable read re-masks stall and stops retrying after 1 service.
    let mut io = Script::new(&[0, 0xbadf_5000]);
    let r = service_and_rearm(&mut io, GR, 4, |_| {});
    assert_eq!(
        r,
        Rearm {
            enabled: false,
            services: 1,
            races: 0,
            faulted: true,
        }
    );
    assert_eq!(
        io.wrote(),
        &[(PMC_INTR_EN_SET_STALL, GR), (PMC_INTR_EN_CLEAR_STALL, GR)]
    );
}
