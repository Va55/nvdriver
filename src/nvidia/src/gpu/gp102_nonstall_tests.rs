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

/// Synthetic GP102-like table: GR on bit 12, LCE0..4 on bits 5, 6, 7, 10, 11.
fn ptop() -> Vec<u32> {
    let mut t = std::vec![engine_type(0), data(0), enum_intr(12)];
    for (inst, intr) in [(0, 5), (1, 6), (2, 7), (3, 10), (4, 11)] {
        t.extend([engine_type(0x13), data(inst), enum_intr(intr)]);
    }
    t.extend([engine_type(0x0e), data(0), 2]);
    t.resize(64, 0);
    t
}

#[derive(Default)]
struct Mock {
    regs: HashMap<u32, u32>,
    reads: Vec<u32>,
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
        self.reads.push(a);
        *self.regs.get(&a).unwrap_or(&0)
    }
    fn wr(&mut self, a: u32, v: u32) {
        self.writes.push((a, v));
        if a == GR_NONSTALL_STATUS || (CE_INTR_STATUS..CE_INTR_STATUS + 9 * CE_STRIDE).contains(&a)
        {
            let cur = self.rd(a);
            self.regs.insert(a, cur & !v);
        } else if a == PMC_INTR_EN_SET_STALL {
            let cur = self.rd(PMC_INTR_EN_STALL);
            self.regs.insert(PMC_INTR_EN_STALL, cur | v);
        } else if a == PMC_INTR_EN_CLEAR_STALL {
            let cur = self.rd(PMC_INTR_EN_STALL);
            self.regs.insert(PMC_INTR_EN_STALL, cur & !v);
        } else if a == PMC_INTR_EN_SET_NONSTALL {
            let cur = self.rd(PMC_INTR_EN_NONSTALL);
            self.regs.insert(PMC_INTR_EN_NONSTALL, cur | v);
        } else if a == PMC_INTR_EN_CLEAR_NONSTALL {
            let cur = self.rd(PMC_INTR_EN_NONSTALL);
            self.regs.insert(PMC_INTR_EN_NONSTALL, cur & !v);
        }
    }
}

fn ptop_mock(table: &[u32]) -> Mock {
    let mut m = Mock::default();
    for (i, &w) in table.iter().enumerate() {
        m.set(PTOP_DEVICE_INFO + (i as u32) * 4, w);
    }
    m
}

fn failed_top() -> Top {
    Top {
        bar0_failed: true,
        ..Top::default()
    }
}

fn decode(io: &mut impl Bar0, present: u32) -> Result<Routing, PtopError> {
    Routing::from_ptop(|i| super::rd_checked(io, PTOP_DEVICE_INFO + i * 4), present)
}

fn routing() -> Routing {
    let mut m = ptop_mock(&ptop());
    decode(&mut m, GP102_CE_PRESENT).expect("valid synthetic PTOP fixture")
}

#[test]
fn ptop_decodes_gr_and_gp102_present_lces_only() {
    let r = routing();
    assert_eq!(r.gr_bit, 12);
    assert_eq!(&r.ce_bit[..5], &[5, 6, 7, 10, u32::MAX]);
    assert!(r.ce_bit[4..].iter().all(|&b| b == u32::MAX));
    assert_eq!(
        r.nonstall_mask(),
        1 << 12 | 1 << 5 | 1 << 6 | 1 << 7 | 1 << 10
    );
    assert_eq!(r.gr_stall_mask(), 1 << 12);
}

#[test]
fn ptop_all_ones_errors_and_empty_table_decodes_none() {
    let mut m_ones = ptop_mock(&[u32::MAX; 64]);
    assert_eq!(
        decode(&mut m_ones, GP102_CE_PRESENT),
        Err(PtopError::Bar0Failed)
    );
    let mut m_zero = Mock::default();
    let r = decode(&mut m_zero, GP102_CE_PRESENT).expect("all-zero table is valid");
    assert_eq!(r, Routing::NONE);
    assert_eq!(r.nonstall_mask(), 0);
    assert_eq!(r.gr_stall_mask(), 0);
}

#[test]
fn top_clears_gr_and_ce_sources_and_reports_slots() {
    let r = routing();
    let mut m = Mock::default();
    m.set(PMC_INTR_NONSTALL, 1 << 12 | 1 << 10);
    m.set(GR_NONSTALL_STATUS, 2);
    m.set(CE_INTR_STATUS + 3 * CE_STRIDE, 2 | 1);
    let t = top(&mut m, &r, r.nonstall_mask(), StallMasks::NONE);
    assert!(t.claimed);
    assert_eq!(t.slots, 1 << SLOT_GR0 | 1 << slot_of_lce(3));
    assert_eq!(t.stuck, 0);
    assert_eq!(m.wrote(GR_NONSTALL_STATUS), [2]);
    assert_eq!(m.wrote(CE_INTR_STATUS + 3 * CE_STRIDE), [2]);
    assert_eq!(m.rd(CE_INTR_STATUS + 3 * CE_STRIDE), 1);
    assert!(m.wrote(PMC_INTR_EN_CLEAR_NONSTALL).is_empty());
    assert!(m.wrote(PMC_INTR_EN_CLEAR_STALL).is_empty());
    assert!(m.wrote(MSI_REARM).is_empty());
}

#[test]
fn top_shared_gr_and_ce_bit_is_not_marked_stuck_when_one_clears() {
    let mut r = Routing::NONE;
    r.gr_bit = 12;
    r.ce_bit[0] = 12;
    let mut m = Mock::default();
    m.set(PMC_INTR_NONSTALL, 1 << 12);
    m.set(GR_NONSTALL_STATUS, 2);
    let t = top(&mut m, &r, r.nonstall_mask(), StallMasks::NONE);
    assert!(t.claimed);
    assert_eq!(t.slots, 1 << SLOT_GR0);
    assert_eq!(t.stuck, 0);
    assert!(m.wrote(PMC_INTR_EN_CLEAR_NONSTALL).is_empty());
}

#[test]
fn top_masks_a_bit_whose_source_shows_nothing() {
    let r = routing();
    let mut m = Mock::default();
    m.set(PMC_INTR_NONSTALL, 1 << 7);
    let t = top(&mut m, &r, r.nonstall_mask(), StallMasks::NONE);
    assert!(t.claimed);
    assert_eq!(t.slots, 0);
    assert_eq!(t.stuck, 1 << 7);
    assert_eq!(m.wrote(PMC_INTR_EN_CLEAR_NONSTALL), [1 << 7]);
}

#[test]
fn top_ignores_bits_outside_the_mask_and_unclaimed_interrupts() {
    let r = routing();
    let mut m = Mock::default();
    m.set(PMC_INTR_NONSTALL, 1 << 11 | 1 << 12);
    m.set(GR_NONSTALL_STATUS, 2);
    let t = top(
        &mut m,
        &r,
        1 << 5 | 1 << 6 | 1 << 7 | 1 << 10,
        StallMasks::NONE,
    );
    assert_eq!(t, Top::default());
    assert!(m.writes.is_empty());
}

#[test]
fn top_masks_our_stall_bit_for_the_thread_and_foreign_ones_for_good() {
    let r = routing();
    let mut m = Mock::default();
    m.set(PMC_INTR_STALL, 1 << 12 | 1 << 8 | 1 << 24);
    m.set(PMC_INTR_EN_STALL, 1 << 12 | 1 << 8);
    let t = top(
        &mut m,
        &r,
        r.nonstall_mask(),
        StallMasks::armed(r.gr_stall_mask()),
    );
    assert!(t.claimed && t.stall);
    assert_eq!(t.foreign, 1 << 8);
    assert_eq!(m.wrote(PMC_INTR_EN_CLEAR_STALL), [1 << 12, 1 << 8]);
}

#[test]
fn top_stall_bit_is_seen_even_when_the_enable_does_not_read_back() {
    let r = routing();
    let mut m = Mock::default();
    m.set(PMC_INTR_STALL, 1 << 12);
    let t = top(&mut m, &r, 0, StallMasks::armed(r.gr_stall_mask()));
    assert!(t.stall);
    assert_eq!(t.foreign, 0);
}

#[test]
fn top_without_stall_service_leaves_a_pending_disabled_stall_bit_alone() {
    let r = routing();
    let mut m = Mock::default();
    m.set(PMC_INTR_STALL, 1 << 12);
    let t = top(&mut m, &r, r.nonstall_mask(), StallMasks::NONE);
    assert_eq!(t, Top::default());
    assert!(m.writes.is_empty());
}

#[test]
fn top_rejects_pri_error_reads_without_writes() {
    let r = routing();
    for register in [
        PMC_INTR_STALL,
        PMC_INTR_EN_STALL,
        PMC_INTR_NONSTALL,
        GR_NONSTALL_STATUS,
        CE_INTR_STATUS + 3 * CE_STRIDE,
    ] {
        for error in [0xbadf_1100, u32::MAX] {
            let mut m = Mock::default();
            m.set(PMC_INTR_STALL, r.gr_stall_mask() | 1 << 8);
            m.set(PMC_INTR_EN_STALL, r.gr_stall_mask() | 1 << 8);
            m.set(PMC_INTR_NONSTALL, r.nonstall_mask());
            m.set(GR_NONSTALL_STATUS, NONSTALL_BIT);
            m.set(register, error);
            let t = top(
                &mut m,
                &r,
                r.nonstall_mask(),
                StallMasks::armed(r.gr_stall_mask()),
            );
            assert_eq!(t, failed_top(), "register {register:#x}, error {error:#x}");
            assert!(
                m.writes.is_empty(),
                "register {register:#x}, error {error:#x}"
            );
        }
    }
}

#[test]
fn top_on_a_lost_gpu_does_nothing() {
    let r = routing();
    let mut m = Mock::default();
    m.set(PMC_INTR_STALL, u32::MAX);
    m.set(PMC_INTR_EN_STALL, u32::MAX);
    m.set(PMC_INTR_NONSTALL, u32::MAX);
    let t = top(
        &mut m,
        &r,
        r.nonstall_mask(),
        StallMasks::armed(r.gr_stall_mask()),
    );
    assert_eq!(t, failed_top());
    assert!(m.writes.is_empty());
}

struct FailingBar0 {
    mock: Mock,
    fail_on_read: Option<u32>,
    fail_on_write: Option<u32>,
    failed: bool,
    attempted_reads: Vec<u32>,
    attempted_writes: Vec<(u32, u32)>,
}

impl FailingBar0 {
    fn from_mock(mock: Mock) -> Self {
        Self {
            mock,
            fail_on_read: None,
            fail_on_write: None,
            failed: false,
            attempted_reads: Vec::new(),
            attempted_writes: Vec::new(),
        }
    }
}

impl Bar0 for FailingBar0 {
    fn rd(&mut self, a: u32) -> u32 {
        self.attempted_reads.push(a);
        if self.failed || self.fail_on_read == Some(a) {
            self.failed = true;
            return u32::MAX;
        }
        self.mock.rd(a)
    }

    fn wr(&mut self, a: u32, v: u32) {
        self.attempted_writes.push((a, v));
        if self.failed || self.fail_on_write == Some(a) {
            self.failed = true;
            return;
        }
        self.mock.wr(a, v);
    }

    fn failed(&self) -> bool {
        self.failed
    }
}

#[test]
fn top_irq_returns_unclaimed_without_writes_when_bar0_read_fails() {
    let r = routing();
    for fail_reg in [
        PMC_INTR_STALL,
        PMC_INTR_EN_STALL,
        PMC_INTR_NONSTALL,
        GR_NONSTALL_STATUS,
        CE_INTR_STATUS + 3 * CE_STRIDE,
    ] {
        for log_trip in [false, true] {
            let mut m = Mock::default();
            m.set(PMC_INTR_STALL, r.gr_stall_mask() | 1 << 8);
            m.set(PMC_INTR_EN_STALL, r.gr_stall_mask() | 1 << 8);
            m.set(PMC_INTR_NONSTALL, r.nonstall_mask());
            m.set(GR_NONSTALL_STATUS, NONSTALL_BIT);
            m.set(CE_INTR_STATUS + 3 * CE_STRIDE, NONSTALL_BIT);
            let mut io = FailingBar0::from_mock(m);
            io.fail_on_read = Some(fail_reg);

            let (t, action) = top_irq(
                &mut io,
                &r,
                r.nonstall_mask(),
                StallMasks::armed(r.gr_stall_mask()),
                log_trip,
            );
            assert_eq!(
                (t, action),
                (failed_top(), IrqResult::None),
                "fail_reg {fail_reg:#x}, log_trip {log_trip}"
            );
            assert!(
                io.attempted_writes.is_empty(),
                "fail_reg {fail_reg:#x}, log_trip {log_trip}"
            );
        }
    }

    // Already-failed Io (e.g. storm-trip clear_owned hit frozen BAR0) does no reads or writes.
    let mut io = FailingBar0::from_mock(Mock::default());
    io.failed = true;
    let (t, action) = top_irq(
        &mut io,
        &r,
        r.nonstall_mask(),
        StallMasks::armed(r.gr_stall_mask()),
        true,
    );
    assert_eq!((t, action), (failed_top(), IrqResult::None));
    assert!(io.attempted_reads.is_empty());
    assert!(io.attempted_writes.is_empty());

    // PRI error readbacks skip MSI_REARM and report bar0_failed=true (unlike a healthy spurious IRQ).
    let mut m = Mock::default();
    m.set(PMC_INTR_STALL, 0xbadf_1100);
    let (t, action) = top_irq(
        &mut m,
        &r,
        r.nonstall_mask(),
        StallMasks::armed(r.gr_stall_mask()),
        true,
    );
    assert_eq!((t, action), (failed_top(), IrqResult::None));
    assert!(t.bar0_failed);
    assert!(m.writes.is_empty());
}

#[test]
fn top_irq_rearms_msi_and_classifies_live_interrupts() {
    let r = routing();

    // Live spurious interrupt: still re-arms MSI, returns None.
    let mut m = Mock::default();
    let (t, action) = top_irq(
        &mut m,
        &r,
        r.nonstall_mask(),
        StallMasks::armed(r.gr_stall_mask()),
        false,
    );
    assert_eq!((t, action), (Top::default(), IrqResult::None));
    assert_eq!(m.writes, [(MSI_REARM, 0)]);

    // Live foreign stall interrupt: clears foreign bit, re-arms MSI, returns Handled.
    let mut m = Mock::default();
    m.set(PMC_INTR_STALL, 1 << 8);
    m.set(PMC_INTR_EN_STALL, 1 << 8);
    let (t, action) = top_irq(
        &mut m,
        &r,
        r.nonstall_mask(),
        StallMasks::armed(r.gr_stall_mask()),
        false,
    );
    assert!(t.claimed && !t.stall && t.slots == 0 && t.foreign == 1 << 8);
    assert_eq!(action, IrqResult::Handled);
    assert_eq!(m.wrote(MSI_REARM), [0]);

    // Live non-stall event: clears source, re-arms MSI, returns WakeThread.
    let mut m = Mock::default();
    m.set(PMC_INTR_NONSTALL, 1 << 12);
    m.set(GR_NONSTALL_STATUS, NONSTALL_BIT);
    let (t, action) = top_irq(&mut m, &r, r.nonstall_mask(), StallMasks::NONE, false);
    assert_eq!(t.slots, 1 << SLOT_GR0);
    assert_eq!(action, IrqResult::WakeThread);
    assert_eq!(m.wrote(MSI_REARM), [0]);

    // Failed MSI_REARM write after hardware W1C preserves acknowledged slots and wakes thread.
    let mut m = Mock::default();
    m.set(PMC_INTR_NONSTALL, 1 << 12);
    m.set(GR_NONSTALL_STATUS, NONSTALL_BIT);
    let mut io = FailingBar0::from_mock(m);
    io.fail_on_write = Some(MSI_REARM);
    let (t, action) = top_irq(&mut io, &r, r.nonstall_mask(), StallMasks::NONE, false);
    assert_eq!(t.slots, 1 << SLOT_GR0);
    assert!(t.bar0_failed);
    assert_eq!(action, IrqResult::WakeThread);

    // Failed MSI_REARM write with no committed BAR0 acknowledgements/masks returns unclaimed
    // (even if log_trip is set).
    let mut io_empty = FailingBar0::from_mock(Mock::default());
    io_empty.fail_on_write = Some(MSI_REARM);
    let (t_empty, action_empty) =
        top_irq(&mut io_empty, &r, r.nonstall_mask(), StallMasks::NONE, true);
    assert_eq!((t_empty, action_empty), (failed_top(), IrqResult::None));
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
    let (ns, nc, trip) = storm_tick(s, c, t0 + STORM_WINDOW_NS);
    assert_eq!((ns, nc, trip), (t0 + STORM_WINDOW_NS, 1, false));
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
    assert_eq!(
        pack_source_enables(2, [7, 0x3f, 1, 0x15]),
        2 | (7 << 6) | (0x3f << 12) | (1 << 18) | (0x15 << 24)
    );
    assert_eq!(pack_seen(0b1011, 70_000), 0xffff_000b);
}

#[test]
fn parked_stall_bit_is_requeued_a_bounded_number_of_times() {
    let mut count = 0;
    let mut passes = 0;
    while let Some(next) = stall_requeue(count) {
        assert_eq!(next, count + 1);
        count = next;
        passes += 1;
        assert!(passes <= MAX_STALL_RETRIES, "unbounded requeue");
    }
    assert_eq!(passes, MAX_STALL_RETRIES);
    assert_eq!(stall_requeue(count), None);
    assert_eq!(stall_requeue(u32::MAX), None);
    // A re-enabled bit starts over.
    assert_eq!(stall_requeue(0), Some(1));
}

#[test]
fn rearm_stall_enables_when_clear_and_keeps_parked_when_pending_or_inactive() {
    let r = routing();
    let owned_stall = r.gr_stall_mask();
    let active = RearmState {
        on: true,
        tripped: false,
        lost: false,
    };

    // Clear source enables owned_stall and clears parked.
    let mut m = Mock::default();
    m.set(PMC_INTR_STALL, 0);
    let mut parked = true;
    assert_eq!(
        rearm_stall(&mut m, owned_stall, active, &mut parked),
        RearmOutcome::Rearmed
    );
    assert!(!parked);
    assert_eq!(m.rd(PMC_INTR_EN_STALL), owned_stall);
    assert!(m.wrote(PMC_INTR_EN_CLEAR_STALL).is_empty());
    assert!(m.wrote(PMC_INTR_EN_CLEAR_NONSTALL).is_empty());

    // Pending stall bit or PRI fault keeps parked=true without BAR0 writes.
    for pending in [owned_stall, 0xbadf_0000, u32::MAX] {
        let mut m = Mock::default();
        m.set(PMC_INTR_STALL, pending);
        let mut parked = true;
        assert_eq!(
            rearm_stall(&mut m, owned_stall, active, &mut parked),
            RearmOutcome::StillPending
        );
        assert!(parked);
        assert!(m.writes.is_empty());
    }

    // Inactive / tripped / lost / zero mask skips without BAR0 reads or writes.
    for (mask, st) in [
        (
            owned_stall,
            RearmState {
                on: false,
                tripped: false,
                lost: false,
            },
        ),
        (
            owned_stall,
            RearmState {
                on: true,
                tripped: true,
                lost: false,
            },
        ),
        (
            owned_stall,
            RearmState {
                on: true,
                tripped: false,
                lost: true,
            },
        ),
        (0, active),
    ] {
        let mut m = Mock::default();
        let mut parked = true;
        assert_eq!(
            rearm_stall(&mut m, mask, st, &mut parked),
            RearmOutcome::Skipped
        );
        assert!(parked);
        assert!(m.reads.is_empty());
        assert!(m.writes.is_empty());
    }

    // Active, clear-source call with parked=false must skip without BAR0 reads or writes.
    let mut m_unparked = Mock::default();
    m_unparked.set(PMC_INTR_STALL, 0);
    let mut parked = false;
    assert_eq!(
        rearm_stall(&mut m_unparked, owned_stall, active, &mut parked),
        RearmOutcome::Skipped
    );
    assert!(!parked);
    assert!(m_unparked.reads.is_empty());
    assert!(m_unparked.writes.is_empty());
}

#[test]
fn rearm_stall_and_recheck_keep_parked_on_bar0_transport_failure() {
    let r = routing();
    let owned_stall = r.gr_stall_mask();
    let active = RearmState {
        on: true,
        tripped: false,
        lost: false,
    };

    // 1. Already-failed BAR0 transport must keep GR stall parked without reads or writes.
    let mut failed_io = FailingBar0::from_mock(Mock::default());
    failed_io.failed = true;
    let mut parked = true;
    assert_eq!(
        rearm_stall(&mut failed_io, owned_stall, active, &mut parked),
        RearmOutcome::StillPending
    );
    assert!(parked);
    assert!(failed_io.attempted_reads.is_empty());
    assert!(failed_io.attempted_writes.is_empty());

    // 2. BAR0 write failure on PMC_INTR_EN_SET_STALL keeps parked=true and returns StillPending.
    let mut write_fail_mock = Mock::default();
    write_fail_mock.set(PMC_INTR_STALL, 0);
    write_fail_mock.set(PMC_INTR_EN_STALL, 0);
    let mut write_fail = FailingBar0::from_mock(write_fail_mock);
    write_fail.fail_on_write = Some(PMC_INTR_EN_SET_STALL);
    let mut parked = true;
    assert_eq!(
        rearm_stall(&mut write_fail, owned_stall, active, &mut parked),
        RearmOutcome::StillPending
    );
    assert!(
        parked,
        "failed PMC_INTR_EN_SET_STALL write must keep parked=true"
    );
    assert_eq!(write_fail.mock.rd(PMC_INTR_EN_STALL) & owned_stall, 0);

    // 3. recheck_parked_stall propagates StillPending and keeps parked=true on enable write failure.
    let mut rc_mock = Mock::default();
    rc_mock.set(PMC_INTR_STALL, 0);
    rc_mock.set(PMC_INTR_EN_STALL, 0);
    let mut rc_io = FailingBar0::from_mock(rc_mock);
    rc_io.fail_on_write = Some(PMC_INTR_EN_SET_STALL);
    let mut last_check = None;
    let mut state = parked_active();
    let outcome = recheck_parked_stall(
        &mut rc_io,
        owned_stall,
        &mut last_check,
        1_000_000_000,
        &mut state,
    );
    assert_eq!(outcome, ParkedRecheck::StillPending);
    assert!(state.parked);
    assert_eq!(rc_io.mock.rd(PMC_INTR_EN_STALL) & owned_stall, 0);
}

fn parked_active() -> ParkedStallState {
    ParkedStallState {
        rearm: RearmState {
            on: true,
            tripped: false,
            lost: false,
        },
        parked: true,
        deferred: false,
        pending: false,
        stall_off: false,
    }
}

#[test]
fn stall_recheck_due_honours_interval_and_initial_check() {
    assert!(stall_recheck_due(None, 0, STALL_RECHECK_INTERVAL_NS));
    assert!(!stall_recheck_due(Some(0), 0, STALL_RECHECK_INTERVAL_NS));
    assert!(!stall_recheck_due(
        Some(1_000),
        1_000 + STALL_RECHECK_INTERVAL_NS - 1,
        STALL_RECHECK_INTERVAL_NS,
    ));
    assert!(stall_recheck_due(
        Some(1_000),
        1_000 + STALL_RECHECK_INTERVAL_NS,
        STALL_RECHECK_INTERVAL_NS,
    ));
    assert!(stall_recheck_due(
        Some(1_000),
        999,
        STALL_RECHECK_INTERVAL_NS
    ));
}

#[test]
fn parked_stall_recheck_rearms_when_clear_and_rate_limits_when_pending() {
    let r = routing();
    let owned_stall = r.gr_stall_mask();
    let t0 = 10_000_000_000u64;

    let mut m = Mock::default();
    m.set(PMC_INTR_STALL, owned_stall);
    let mut last = None;
    let mut state = parked_active();
    assert_eq!(
        recheck_parked_stall(&mut m, owned_stall, &mut last, t0, &mut state),
        ParkedRecheck::StillPending,
    );
    assert!(state.parked);
    assert_eq!(last, Some(t0));
    assert!(m.writes.is_empty());

    // Source clears, but recheck is still inside the rate-limit interval: no BAR0 read or rearm.
    m.set(PMC_INTR_STALL, 0);
    m.reads.clear();
    assert_eq!(
        recheck_parked_stall(
            &mut m,
            owned_stall,
            &mut last,
            t0 + STALL_RECHECK_INTERVAL_NS - 1,
            &mut state,
        ),
        ParkedRecheck::RateLimited,
    );
    assert!(state.parked);
    assert_eq!(last, Some(t0));
    assert!(m.reads.is_empty());
    assert!(m.writes.is_empty());

    // Once the interval elapses, the clear source is re-armed and state.parked becomes false.
    let t1 = t0 + STALL_RECHECK_INTERVAL_NS;
    assert_eq!(
        recheck_parked_stall(&mut m, owned_stall, &mut last, t1, &mut state),
        ParkedRecheck::Rearmed,
    );
    assert!(!state.parked);
    assert_eq!(last, Some(t1));
    assert_eq!(m.rd(PMC_INTR_EN_STALL), owned_stall);
    assert!(m.wrote(PMC_INTR_EN_CLEAR_STALL).is_empty());
    assert!(m.wrote(PMC_INTR_EN_CLEAR_NONSTALL).is_empty());

    // PRI error / all-ones read stays parked without writing BAR0.
    let mut m2 = Mock::default();
    m2.set(PMC_INTR_STALL, u32::MAX);
    let mut last2 = None;
    let mut state2 = parked_active();
    assert_eq!(
        recheck_parked_stall(&mut m2, owned_stall, &mut last2, t0, &mut state2),
        ParkedRecheck::StillPending,
    );
    assert!(state2.parked);
    assert_eq!(last2, Some(t0));
    assert!(m2.writes.is_empty());
}

#[test]
fn parked_stall_recheck_honours_guards_and_in_flight_flags() {
    let r = routing();
    let owned_stall = r.gr_stall_mask();
    let base = parked_active();
    let cases = [
        (
            owned_stall,
            ParkedStallState {
                parked: false,
                ..base
            },
        ),
        (
            owned_stall,
            ParkedStallState {
                deferred: true,
                ..base
            },
        ),
        (
            owned_stall,
            ParkedStallState {
                pending: true,
                ..base
            },
        ),
        (
            owned_stall,
            ParkedStallState {
                stall_off: true,
                ..base
            },
        ),
        (
            owned_stall,
            ParkedStallState {
                rearm: RearmState {
                    on: false,
                    ..base.rearm
                },
                ..base
            },
        ),
        (
            owned_stall,
            ParkedStallState {
                rearm: RearmState {
                    tripped: true,
                    ..base.rearm
                },
                ..base
            },
        ),
        (
            owned_stall,
            ParkedStallState {
                rearm: RearmState {
                    lost: true,
                    ..base.rearm
                },
                ..base
            },
        ),
        (0, base),
    ];

    for (mask, mut state) in cases {
        let mut m = Mock::default();
        m.set(PMC_INTR_STALL, 0);
        let mut last = None;
        let orig_parked = state.parked;
        assert_eq!(
            recheck_parked_stall(&mut m, mask, &mut last, 5_000_000_000, &mut state),
            ParkedRecheck::Skipped,
            "state {state:?}, mask {mask:#x}"
        );
        assert_eq!(state.parked, orig_parked);
        assert_eq!(last, None);
        assert!(m.reads.is_empty());
        assert!(m.writes.is_empty());
    }
}

#[test]
fn top_inner_and_clear_owned_issue_no_writes_after_transport_failure() {
    let r = routing();
    let mut m = Mock::default();
    m.set(PMC_INTR_NONSTALL, (1 << 12) | (1 << 5));
    m.set(GR_NONSTALL_STATUS, 0);
    m.set(CE_INTR_STATUS, NONSTALL_BIT);
    let mut io = FailingBar0::from_mock(m);
    io.fail_on_write = Some(CE_INTR_STATUS);

    let (t, action) = top_irq(&mut io, &r, r.nonstall_mask(), StallMasks::NONE, false);
    assert_eq!((t, action), (failed_top(), IrqResult::None));
    assert_eq!(
        io.attempted_writes,
        std::vec![(CE_INTR_STATUS, NONSTALL_BIT)],
        "no follow-up PMC_INTR_EN_CLEAR_NONSTALL or MSI_REARM write may follow a failed BAR0 write"
    );

    let mut io2 = FailingBar0::from_mock(Mock::default());
    io2.fail_on_write = Some(PMC_INTR_EN_CLEAR_NONSTALL);
    clear_owned(&mut io2, r.nonstall_mask(), r.gr_stall_mask());
    assert_eq!(
        io2.attempted_writes,
        std::vec![(PMC_INTR_EN_CLEAR_NONSTALL, r.nonstall_mask())]
    );
}

#[test]
fn ptop_pri_fault_mid_descriptor_returns_bar0_failed() {
    let mut table = std::vec![engine_type(0), data(0), 0xbadf_110a];
    table.resize(64, 0);
    let mut m1 = ptop_mock(&table);
    assert_eq!(
        decode(&mut m1, GP102_CE_PRESENT),
        Err(PtopError::Bar0Failed)
    );

    let mut table2 = ptop();
    table2[3] = 0xbadf_1200;
    let mut m2 = ptop_mock(&table2);
    assert_eq!(
        decode(&mut m2, GP102_CE_PRESENT),
        Err(PtopError::Bar0Failed)
    );
}

#[test]
fn top_inner_stops_immediately_on_first_pmc_read_failure() {
    let r = routing();
    let mut io = FailingBar0::from_mock(Mock::default());
    io.fail_on_read = Some(PMC_INTR_STALL);
    let (t, action) = top_irq(
        &mut io,
        &r,
        r.nonstall_mask(),
        StallMasks::armed(r.gr_stall_mask()),
        false,
    );
    assert_eq!((t, action), (failed_top(), IrqResult::None));
    assert_eq!(
        io.attempted_reads,
        std::vec![PMC_INTR_STALL],
        "no follow-up PMC_INTR_EN_STALL or PMC_INTR_NONSTALL reads may run after PMC_INTR_STALL fails"
    );
    assert!(io.attempted_writes.is_empty());
}

#[test]
fn top_and_top_irq_preserve_committed_foreign_mask_on_later_bar0_failure() {
    let r = routing();
    let foreign_bit = 1u32 << 20;

    // 1. Foreign stall clear succeeds, then GR_NONSTALL_STATUS W1C write fails:
    //    top() must keep foreign+claimed+bar0_failed, and top_irq() must return (t, Handled) without MSI_REARM.
    let make_foreign_then_gr_fail = || {
        let mut m = Mock::default();
        m.set(PMC_INTR_STALL, foreign_bit);
        m.set(PMC_INTR_EN_STALL, foreign_bit);
        m.set(PMC_INTR_NONSTALL, 1 << 12);
        m.set(GR_NONSTALL_STATUS, NONSTALL_BIT);
        let mut io = FailingBar0::from_mock(m);
        io.fail_on_write = Some(GR_NONSTALL_STATUS);
        io
    };

    let mut io1 = make_foreign_then_gr_fail();
    let t1 = top(
        &mut io1,
        &r,
        r.nonstall_mask(),
        StallMasks::armed(r.gr_stall_mask()),
    );
    assert_eq!(t1.foreign, foreign_bit);
    assert!(t1.claimed);
    assert!(t1.bar0_failed);
    assert_eq!(t1.slots, 0);
    assert!(!t1.stall);

    let mut io2 = make_foreign_then_gr_fail();
    let (t2, act2) = top_irq(
        &mut io2,
        &r,
        r.nonstall_mask(),
        StallMasks::armed(r.gr_stall_mask()),
        false,
    );
    assert_eq!(act2, IrqResult::Handled);
    assert_eq!(t2.foreign, foreign_bit);
    assert!(t2.claimed);
    assert!(t2.bar0_failed);
    assert!(
        io2.attempted_writes.iter().all(|&(a, _)| a != MSI_REARM),
        "failed BAR0 write inside top_inner must suppress MSI_REARM"
    );

    // 2. Foreign stall clear succeeds and top_inner succeeds, then MSI_REARM write fails:
    //    top_irq() must still preserve (t, Handled) with foreign and bar0_failed recorded.
    let mut m3 = Mock::default();
    m3.set(PMC_INTR_STALL, foreign_bit);
    m3.set(PMC_INTR_EN_STALL, foreign_bit);
    let mut io3 = FailingBar0::from_mock(m3);
    io3.fail_on_write = Some(MSI_REARM);

    let (t3, act3) = top_irq(
        &mut io3,
        &r,
        r.nonstall_mask(),
        StallMasks::armed(r.gr_stall_mask()),
        false,
    );
    assert_eq!(act3, IrqResult::Handled);
    assert_eq!(t3.foreign, foreign_bit);
    assert!(t3.claimed);
    assert!(t3.bar0_failed);
}

#[test]
fn top_irq_preserves_partial_gr_ack_when_subsequent_ce_w1c_fails() {
    let r = routing();
    let mut m = Mock::default();
    m.set(PMC_INTR_NONSTALL, (1 << 12) | (1 << 5));
    m.set(GR_NONSTALL_STATUS, NONSTALL_BIT);
    m.set(CE_INTR_STATUS, NONSTALL_BIT);

    let mut io = FailingBar0::from_mock(m);
    io.fail_on_write = Some(CE_INTR_STATUS);

    let (t, act) = top_irq(
        &mut io,
        &r,
        r.nonstall_mask(),
        StallMasks::armed(r.gr_stall_mask()),
        false,
    );
    assert_eq!(act, IrqResult::WakeThread);
    assert!(t.bar0_failed);
    assert_eq!(
        t.slots,
        1 << SLOT_GR0,
        "GR slot acknowledged before failure must survive while failed CE0 slot is absent"
    );
    assert_eq!(t.stuck, 0);
    assert_eq!(
        io.attempted_writes,
        std::vec![
            (GR_NONSTALL_STATUS, NONSTALL_BIT),
            (CE_INTR_STATUS, NONSTALL_BIT),
        ],
        "no further BAR0 writes (including MSI_REARM) may occur after CE W1C fails"
    );
}

#[test]
fn ptop_rejects_incomplete_lce_descriptor_and_out_of_range_instance() {
    // Valid CE0 (intr 5), followed by an incomplete LCE descriptor missing a DATA word (intr 7)
    // and an out-of-range LCE instance (inst = MAX_LCE, intr 9). Neither may overwrite CE0 or
    // populate any LCE slot.
    let mut table = std::vec![
        engine_type(0x13),
        data(0),
        enum_intr(5),
        engine_type(0x13),
        enum_intr(7),
        engine_type(0x13),
        data(MAX_LCE as u32),
        enum_intr(9),
    ];
    table.resize(64, 0);
    let mut m = ptop_mock(&table);
    let r = decode(&mut m, 0xffff).expect("valid descriptors");
    assert_eq!(
        r.ce_bit[0], 5,
        "incomplete LCE descriptor must not overwrite CE0"
    );
    assert_eq!(r.ce_bit[1], u32::MAX);
    assert_eq!(r.ce_bit[2], u32::MAX);
    assert_eq!(r.ce_bit[3], u32::MAX);
}

#[test]
fn top_irq_rejects_transport_read_failure_even_with_non_pri_value() {
    struct NonPriFailBar0 {
        reads: Vec<u32>,
        writes: Vec<(u32, u32)>,
        failed: bool,
    }
    impl Bar0 for NonPriFailBar0 {
        fn rd(&mut self, a: u32) -> u32 {
            self.reads.push(a);
            self.failed = true;
            // Return a valid non-PRI value (0) so rejection depends strictly on io.failed().
            0
        }
        fn wr(&mut self, a: u32, v: u32) {
            self.writes.push((a, v));
        }
        fn failed(&self) -> bool {
            self.failed
        }
    }

    let r = routing();
    let mut io = NonPriFailBar0 {
        reads: Vec::new(),
        writes: Vec::new(),
        failed: false,
    };
    let (t, action) = top_irq(
        &mut io,
        &r,
        r.nonstall_mask(),
        StallMasks::armed(r.gr_stall_mask()),
        false,
    );
    assert_eq!((t, action), (failed_top(), IrqResult::None));
    assert_eq!(
        io.reads,
        std::vec![PMC_INTR_STALL],
        "non-PRI transport read failure must still short-circuit immediately via io.failed()"
    );
    assert!(io.writes.is_empty());
}

#[test]
fn ptop_returns_none_on_bar0_transport_failure_returning_zero() {
    struct ZeroFailAt {
        mock: Mock,
        fail_reg: u32,
        reads: Vec<u32>,
        failed: bool,
    }
    impl Bar0 for ZeroFailAt {
        fn rd(&mut self, a: u32) -> u32 {
            self.reads.push(a);
            if a == self.fail_reg {
                self.failed = true;
                return 0;
            }
            self.mock.rd(a)
        }
        fn wr(&mut self, a: u32, v: u32) {
            self.mock.wr(a, v);
        }
        fn failed(&self) -> bool {
            self.failed
        }
    }

    // Valid GR descriptor occupies indices 0..3; inject a transport failure returning 0 at index 3.
    let mut io = ZeroFailAt {
        mock: ptop_mock(&ptop()),
        fail_reg: PTOP_DEVICE_INFO + 3 * 4,
        reads: Vec::new(),
        failed: false,
    };
    let r = decode(&mut io, GP102_CE_PRESENT);
    assert_eq!(
        r,
        Err(PtopError::Bar0Failed),
        "BAR0 transport failure returning 0 mid-table must return Err(PtopError::Bar0Failed)"
    );
    assert_eq!(
        io.reads.len(),
        4,
        "discovery must stop immediately on transport failure without reading remaining entries"
    );
}

#[test]
fn top_irq_preserves_owned_stall_on_failed_foreign_mask_and_stuck_on_failed_msi() {
    let r = routing();
    let stall_bit = r.gr_stall_mask();
    let foreign_bit = 1u32 << 20;

    // 1. Owned GR stall mask succeeds, then foreign stall mask write fails:
    //    must preserve stall=true, foreign=0, bar0_failed=true, and WakeThread without MSI_REARM.
    struct FailSecondClear {
        mock: Mock,
        clear_calls: u32,
        failed: bool,
    }
    impl Bar0 for FailSecondClear {
        fn rd(&mut self, a: u32) -> u32 {
            self.mock.rd(a)
        }
        fn wr(&mut self, a: u32, v: u32) {
            if a == PMC_INTR_EN_CLEAR_STALL {
                self.clear_calls += 1;
                if self.clear_calls == 2 {
                    self.failed = true;
                    return;
                }
            }
            self.mock.wr(a, v);
        }
        fn failed(&self) -> bool {
            self.failed
        }
    }
    let mut m1 = Mock::default();
    m1.set(PMC_INTR_STALL, stall_bit | foreign_bit);
    m1.set(PMC_INTR_EN_STALL, stall_bit | foreign_bit);
    let mut io1 = FailSecondClear {
        mock: m1,
        clear_calls: 0,
        failed: false,
    };
    let (t1, act1) = top_irq(
        &mut io1,
        &r,
        r.nonstall_mask(),
        StallMasks::armed(stall_bit),
        false,
    );
    assert_eq!(act1, IrqResult::WakeThread);
    assert!(t1.stall);
    assert_eq!(t1.foreign, 0);
    assert!(t1.bar0_failed);
    assert!(io1.mock.wrote(MSI_REARM).is_empty());

    // 2. Stuck non-stall source mask succeeds, then MSI_REARM write fails:
    //    must preserve stuck bit, bar0_failed=true, and Handled.
    let mut m2 = Mock::default();
    m2.set(PMC_INTR_NONSTALL, 1 << 12);
    m2.set(GR_NONSTALL_STATUS, 0);
    let mut io2 = FailingBar0::from_mock(m2);
    io2.fail_on_write = Some(MSI_REARM);
    let (t2, act2) = top_irq(&mut io2, &r, r.nonstall_mask(), StallMasks::NONE, false);
    assert_eq!(act2, IrqResult::Handled);
    assert_eq!(t2.stuck, 1 << 12);
    assert!(t2.bar0_failed);
}

#[test]
fn top_irq_ignores_unrouted_bits_in_caller_nonstall_mask() {
    // Caller supplies a nonstall_mask bit absent from Routing::NONE: top_inner must not claim
    // or re-arm an unrouted bit as Handled without acknowledging or masking its source.
    let mut m = Mock::default();
    m.set(PMC_INTR_NONSTALL, 1 << 5);
    let (t, action) = top_irq(&mut m, &Routing::NONE, 1 << 5, StallMasks::NONE, false);
    assert_eq!((t, action), (Top::default(), IrqResult::None));
    assert_eq!(m.writes, [(MSI_REARM, 0)]);

    // Partial routing table (GR only, no CEs): an unrouted CE bit in caller mask is ignored.
    let mut partial = Routing::NONE;
    partial.gr_bit = 12;
    let mut m2 = Mock::default();
    m2.set(PMC_INTR_NONSTALL, 1 << 5);
    let (t2, action2) = top_irq(
        &mut m2,
        &partial,
        (1 << 12) | (1 << 5),
        StallMasks::NONE,
        false,
    );
    assert_eq!((t2, action2), (Top::default(), IrqResult::None));
    assert_eq!(m2.writes, [(MSI_REARM, 0)]);
}

#[test]
fn ptop_decodes_raw_nouveau_hex_descriptors_independently_of_helpers() {
    // Raw 32-bit NV_PTOP_DEVICE_INFO words encoded from Nouveau gk104_top_oneinit bit fields:
    // - GR (type=0, chain=1): 0x8000_0003;
    //   chain-continued entry-0 word (0x8000_0000) skipped without breaking the chain;
    //   DATA (DATA_TYPE=0, inst=0, chain=1): 0x8000_0001;
    //   ENUM (intr_valid=bit3, intr=12 at bits 19:15, chain=0): 0x0006_000a.
    // - LCE0 (type=0x13, chain=1): 0x8000_004f; DATA (inst=0, chain=1): 0x8000_0001;
    //   ENUM (intr=5): 0x0002_800a.
    // - LCE with non-instance DATA_TYPE=1 (bit 30 set, bits 29:26 = 0): 0xc000_0001 -> must NOT
    //   overwrite CE0.
    // - LCE3 (type=0x13, chain=1): 0x8000_004f; DATA (inst=3, chain=1): 0x8c00_0001;
    //   ENUM (intr=10): 0x0005_000a.
    // - Trailing DATA+ENUM without a TYPE word (after empty 0x0000_0000) must not emit a route.
    let raw: [u32; 16] = [
        0x8000_0003,
        0x8000_0000,
        0x8000_0001,
        0x0006_000a,
        0x8000_004f,
        0x8000_0001,
        0x0002_800a,
        0x8000_004f,
        0xc000_0001,
        0x0003_800a,
        0x8000_004f,
        0x8c00_0001,
        0x0005_000a,
        0x0000_0000,
        0x8400_0001,
        0x0004_800a,
    ];
    let mut m = ptop_mock(&raw);
    let r = decode(&mut m, GP102_CE_PRESENT).expect("valid raw PTOP fixture");
    assert_eq!(r.gr_bit, 12);
    assert_eq!(
        r.ce_bit[0], 5,
        "non-instance DATA_TYPE=1 must not overwrite CE0"
    );
    assert_eq!(
        r.ce_bit[1],
        u32::MAX,
        "orphan DATA+ENUM without TYPE must not emit CE1"
    );
    assert_eq!(r.ce_bit[3], 10);
    assert_eq!(r.nonstall_mask(), (1 << 12) | (1 << 5) | (1 << 10));

    // Incomplete trailing chain (both with zero padding and directly at the 64-entry boundary
    // index 63) returns Err(PtopError::IncompleteChain) rather than Ok(Routing::NONE).
    let mut m_trunc = ptop_mock(&[0x8000_0003, 0x8000_0001, 0x0006_000a, 0x8000_004f]);
    assert_eq!(
        decode(&mut m_trunc, GP102_CE_PRESENT),
        Err(PtopError::IncompleteChain)
    );
    let mut boundary = [0u32; 64];
    boundary[0] = 0x8000_0003;
    boundary[1] = 0x8000_0001;
    boundary[2] = 0x0006_000a;
    boundary[63] = 0x8000_004f;
    let mut m_boundary = ptop_mock(&boundary);
    assert_eq!(
        decode(&mut m_boundary, GP102_CE_PRESENT),
        Err(PtopError::IncompleteChain)
    );
}

#[test]
fn top_irq_preserves_gr_slot_when_subsequent_stuck_mask_write_fails() {
    let r = routing();
    let mut m = Mock::default();
    // GR (bit 12) has NONSTALL_BIT set and W1C succeeds; CE0 (bit 5) has status 0 (stuck),
    // and the subsequent PMC_INTR_EN_CLEAR_NONSTALL write fails.
    m.set(PMC_INTR_NONSTALL, (1 << 12) | (1 << 5));
    m.set(GR_NONSTALL_STATUS, NONSTALL_BIT);
    m.set(CE_INTR_STATUS, 0);
    let mut io = FailingBar0::from_mock(m);
    io.fail_on_write = Some(PMC_INTR_EN_CLEAR_NONSTALL);

    let (t, act) = top_irq(&mut io, &r, r.nonstall_mask(), StallMasks::NONE, false);
    assert_eq!(act, IrqResult::WakeThread);
    assert_eq!(
        t.slots,
        1 << SLOT_GR0,
        "already-acknowledged GR slot must survive"
    );
    assert_eq!(
        t.stuck, 0,
        "failed stuck-mask write must not be reported as committed"
    );
    assert!(t.bar0_failed);
    assert!(io.attempted_writes.iter().all(|&(a, _)| a != MSI_REARM));
}

#[test]
fn top_irq_wakes_thread_on_healthy_spurious_irq_when_log_trip_is_set() {
    let r = routing();
    let mut m = Mock::default();
    let (t, action) = top_irq(
        &mut m,
        &r,
        r.nonstall_mask(),
        StallMasks::armed(r.gr_stall_mask()),
        true,
    );
    assert_eq!(action, IrqResult::WakeThread);
    assert_eq!(t, Top::default());
    assert!(!t.bar0_failed);
    assert_eq!(m.writes, [(MSI_REARM, 0)]);
}

#[test]
fn rate_tick_with_zero_limit_trips_on_first_event() {
    assert_eq!(rate_tick(0, 0, 1_000, STORM_WINDOW_NS, 0), (1_000, 1, true));
    assert_eq!(
        rate_tick(1_000, 1, 1_000 + STORM_WINDOW_NS, STORM_WINDOW_NS, 0),
        (1_000 + STORM_WINDOW_NS, 1, true)
    );
}

#[test]
fn consecutive_ce_interrupts_while_gr_is_parked_do_not_redispatch_stall() {
    let r = routing();
    let owned_nonstall = r.nonstall_mask();
    let owned_stall = r.gr_stall_mask();
    let parked = parked_active();
    assert_eq!(
        parked.stall_masks(owned_stall),
        StallMasks {
            owned: owned_stall,
            active: 0,
        },
        "parked GR stall must keep owned_stall owned while passing active=0 to top_irq"
    );

    let armed = ParkedStallState {
        parked: false,
        ..parked
    };
    assert_eq!(
        armed.stall_masks(owned_stall),
        StallMasks::armed(owned_stall)
    );

    // Persist one Mock across consecutive CE0 interrupts, even when PMC_INTR_EN_STALL reads
    // back the owned GR bit while parked or in flight: owned GR must neither re-dispatch as
    // `stall` nor be misclassified as `foreign`.
    let mut m = Mock::default();
    m.set(PMC_INTR_STALL, owned_stall);
    m.set(PMC_INTR_EN_STALL, owned_stall);
    for iter in 1..=3 {
        m.set(PMC_INTR_NONSTALL, 1 << 5);
        m.set(CE_INTR_STATUS, NONSTALL_BIT);
        let (t, act) = top_irq(
            &mut m,
            &r,
            owned_nonstall,
            parked.stall_masks(owned_stall),
            false,
        );
        assert_eq!(act, IrqResult::WakeThread);
        assert_eq!(t.slots, 1 << slot_of_lce(0));
        assert!(!t.stall, "parked GR stall must not re-dispatch on CE IRQ");
        assert_eq!(
            t.foreign, 0,
            "owned GR bit must not be misclassified as foreign while parked/in-flight"
        );
        assert!(m.wrote(PMC_INTR_EN_CLEAR_STALL).is_empty());
        assert_eq!(m.wrote(MSI_REARM).len(), iter);
    }
}

#[test]
fn top_irq_preserves_owned_stall_when_subsequent_ce_w1c_fails() {
    let r = routing();
    let owned_stall = r.gr_stall_mask();
    let mut m = Mock::default();
    m.set(PMC_INTR_STALL, owned_stall);
    m.set(PMC_INTR_EN_STALL, owned_stall);
    m.set(PMC_INTR_NONSTALL, 1 << 5);
    m.set(CE_INTR_STATUS, NONSTALL_BIT);
    let mut io = FailingBar0::from_mock(m);
    io.fail_on_write = Some(CE_INTR_STATUS);

    let (t, act) = top_irq(
        &mut io,
        &r,
        r.nonstall_mask(),
        StallMasks::armed(owned_stall),
        false,
    );
    assert_eq!(act, IrqResult::WakeThread);
    assert!(
        t.stall,
        "committed owned GR stall mask must survive later CE W1C failure"
    );
    assert_eq!(t.slots, 0);
    assert!(t.bar0_failed);
    assert!(io.attempted_writes.iter().all(|&(a, _)| a != MSI_REARM));
}

#[test]
fn top_shared_gr_and_ce_bit_when_ce_clears_and_gr_is_empty_does_not_mask_bit() {
    let mut r = routing();
    r.ce_bit[0] = r.gr_bit;
    let mut m = Mock::default();
    m.set(PMC_INTR_NONSTALL, 1 << r.gr_bit);
    m.set(GR_NONSTALL_STATUS, 0);
    m.set(CE_INTR_STATUS, NONSTALL_BIT);
    let t = top(&mut m, &r, r.nonstall_mask(), StallMasks::NONE);
    assert_eq!(t.slots, 1 << slot_of_lce(0));
    assert_eq!(t.stuck, 0);
    assert!(m.wrote(PMC_INTR_EN_CLEAR_NONSTALL).is_empty());
}

#[test]
fn top_sparse_ce_present_mask_addresses_hardware_instance_id_not_packed_index() {
    // Only CE0 and CE2 present (CE1 absent): ce_bit[1] stays u32::MAX and CE2 must read/W1C
    // CE_INTR_STATUS + 2 * CE_STRIDE and report slot_of_lce(2), never touching CE1 (+ CE_STRIDE).
    let mut ptop_io = ptop_mock(&ptop());
    let r = decode(&mut ptop_io, (1 << 0) | (1 << 2)).expect("valid PTOP");
    assert_eq!(r.ce_bit[0], 5);
    assert_eq!(r.ce_bit[1], u32::MAX);
    assert_eq!(r.ce_bit[2], 7);
    assert_eq!(r.ce_bit[3], u32::MAX);

    let mut m = Mock::default();
    m.set(PMC_INTR_NONSTALL, 1 << 7);
    m.set(CE_INTR_STATUS + 2 * CE_STRIDE, NONSTALL_BIT);
    let (t, act) = top_irq(&mut m, &r, r.nonstall_mask(), StallMasks::NONE, false);
    assert_eq!(act, IrqResult::WakeThread);
    assert_eq!(t.slots, 1 << slot_of_lce(2));
    assert_eq!(t.stuck, 0);
    assert_eq!(m.wrote(CE_INTR_STATUS + 2 * CE_STRIDE), [NONSTALL_BIT]);
    assert!(m.wrote(CE_INTR_STATUS + CE_STRIDE).is_empty());
    assert!(!m.reads.contains(&(CE_INTR_STATUS + CE_STRIDE)));
}

#[test]
fn rate_tick_fixed_window_resets_at_boundary_even_across_adjacent_bursts() {
    let t0 = 1_000_000_000u64;
    let (mut start, mut count) = (0u64, 0u32);
    // 1 event at t0 + 499 events at t0 + 99 ms: fills the fixed 100 ms bucket without tripping.
    let (s, c, tripped) = rate_tick(start, count, t0, STORM_WINDOW_NS, STALL_LIMIT);
    assert!(!tripped);
    start = s;
    count = c;
    for _ in 1..STALL_LIMIT {
        let (s, c, tripped) = rate_tick(
            start,
            count,
            t0 + STORM_WINDOW_NS - 1_000_000,
            STORM_WINDOW_NS,
            STALL_LIMIT,
        );
        assert!(!tripped);
        start = s;
        count = c;
    }
    assert_eq!(count, STALL_LIMIT);
    // At t0 + 100 ms the fixed window resets cleanly and permits a new bucket of STALL_LIMIT events.
    let (s, c, tripped) = rate_tick(
        start,
        count,
        t0 + STORM_WINDOW_NS,
        STORM_WINDOW_NS,
        STALL_LIMIT,
    );
    assert!(!tripped);
    assert_eq!((s, c), (t0 + STORM_WINDOW_NS, 1));
    // One more event above STALL_LIMIT in the new bucket trips immediately.
    start = s;
    count = c;
    for _ in 1..STALL_LIMIT {
        let (s, c, tripped) = rate_tick(
            start,
            count,
            t0 + STORM_WINDOW_NS + 1,
            STORM_WINDOW_NS,
            STALL_LIMIT,
        );
        assert!(!tripped);
        start = s;
        count = c;
    }
    let (_, _, tripped) = rate_tick(
        start,
        count,
        t0 + STORM_WINDOW_NS + 2,
        STORM_WINDOW_NS,
        STALL_LIMIT,
    );
    assert!(tripped);
}

#[test]
fn top_irq_masks_enabled_gr_stall_as_foreign_when_gr_stall_is_unowned() {
    let r = routing();
    let gr_bit = r.gr_stall_mask();
    let mut m = Mock::default();
    m.set(PMC_INTR_STALL, gr_bit);
    m.set(PMC_INTR_EN_STALL, gr_bit);

    let (t, act) = top_irq(&mut m, &r, r.nonstall_mask(), StallMasks::NONE, false);
    assert_eq!(act, IrqResult::Handled);
    assert!(!t.stall);
    assert_eq!(t.foreign, gr_bit);
    assert_eq!(m.wrote(PMC_INTR_EN_CLEAR_STALL), [gr_bit]);
    assert_eq!(m.wrote(MSI_REARM), [0]);
}

#[test]
fn rate_tick_trips_when_event_exceeds_u32_max_limit_in_same_window() {
    let t0 = 5_000_000_000u64;
    let (s, c, tripped) = rate_tick(t0, u32::MAX - 1, t0 + 1, STORM_WINDOW_NS, u32::MAX);
    assert_eq!((s, c, tripped), (t0, u32::MAX, false));

    let (s2, c2, tripped2) = rate_tick(s, c, t0 + 2, STORM_WINDOW_NS, u32::MAX);
    assert_eq!((s2, c2, tripped2), (t0, u32::MAX, true));
}

#[test]
fn top_irq_uses_verified_raw_gp10x_bar0_addresses_directly() {
    let r = routing();
    let mut m = Mock::default();
    // Program raw stock GP10x BAR0 addresses directly (not via module constants):
    // NV_PMC_INTR(0)=0x100 (GR bit 12 + foreign PFIFO bit 8), NV_PMC_INTR_EN(0)=0x140,
    // NV_PMC_INTR(1)=0x104 (GR bit 12 + CE3 bit 10), GR_NONSTALL_STATUS=0x400120,
    // CE3_INTR_STATUS=0x104410 + 3*0x80 = 0x104590.
    m.set(0x0000_0100, (1 << 12) | (1 << 8));
    m.set(0x0000_0140, (1 << 12) | (1 << 8));
    m.set(0x0000_0104, (1 << 12) | (1 << 10));
    m.set(0x0040_0120, 0x2);
    m.set(0x0010_4590, 0x2);

    let (t, act) = top_irq(
        &mut m,
        &r,
        r.nonstall_mask(),
        StallMasks::armed(r.gr_stall_mask()),
        false,
    );
    assert_eq!(act, IrqResult::WakeThread);
    assert!(t.stall);
    assert_eq!(t.foreign, 1 << 8);
    assert_eq!(t.slots, (1 << SLOT_GR0) | (1 << slot_of_lce(3)));
    assert_eq!(
        m.writes,
        [
            (0x0000_0180, 1 << 12), // NV_PMC_INTR_EN_CLEAR(0) owned GR stall
            (0x0000_0180, 1 << 8),  // NV_PMC_INTR_EN_CLEAR(0) foreign PFIFO stall
            (0x0040_0120, 0x2),     // GR non-stall W1C
            (0x0010_4590, 0x2),     // CE3 non-stall W1C (0x104410 + 3*0x80)
            (0x0008_8704, 0x0),     // NV_XVE MSI EOI re-arm
        ]
    );
}

#[test]
fn ptop_rejects_gr_descriptor_without_data_and_preserves_prior_gr_route() {
    // Valid GR0 chain (intr 12) followed by a malformed GR chain missing DATA (intr 5):
    // the second chain must be rejected so gr_bit stays 12.
    let raw = [
        0x8000_0003,
        0x8000_0001,
        0x0006_000a,
        0x8000_0003,
        0x0002_800a,
    ];
    let mut m = ptop_mock(&raw);
    let r = decode(&mut m, GP102_CE_PRESENT).expect("valid chains");
    assert_eq!(
        r.gr_bit, 12,
        "GR descriptor without DATA must not overwrite valid gr_bit"
    );
}
