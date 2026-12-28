extern crate std;
use super::*;
use crate::{fifo::load::SCHEDULING_DISABLE, gpu::hbm_clock::tests::PTOP_GV100};
use nv_rs_abi::NvStatus;
use std::vec::Vec;

const PTOP: u32 = 0x2_2700;

/// Register model of a GV100 whose graphics engine runs while runlist 0 is scheduled or unpreempted.
struct Card {
    disabled: u32,
    running: bool,
    leaves_after: Option<u32>,
    leaving: Option<u32>,
    table_lost: bool,
    fail_preempt: Option<u32>,
    status_override: Option<Result<u32, NvStatus>>,
    writes: Vec<(u32, u32)>,
    reject_release_readback: bool,
    refuse_remasks: u32,
}

impl Card {
    fn new(leaves_after: Option<u32>) -> Self {
        Self {
            disabled: 0,
            running: true,
            leaves_after,
            leaving: None,
            table_lost: false,
            fail_preempt: None,
            status_override: None,
            writes: Vec::new(),
            reject_release_readback: false,
            refuse_remasks: 0,
        }
    }
}

impl RegisterIo for Card {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        if offset == NV_PGRAPH_STATUS {
            if let Some(res) = self.status_override {
                return res;
            }
            match self.leaving {
                Some(0) => {
                    self.leaving = None;
                    self.running = self.disabled & 1 == 0;
                }
                Some(ref mut looks) => *looks -= 1,
                None => {}
            }
            return Ok(u32::from(self.running));
        }
        Ok(match offset {
            SCHEDULING_DISABLE if self.reject_release_readback && self.disabled == 2 => {
                return Err(NvStatus(0x1f));
            }
            SCHEDULING_DISABLE => self.disabled,
            _ if self.table_lost => u32::MAX,
            _ => PTOP_GV100
                .get((offset - PTOP) as usize / 4)
                .copied()
                .unwrap_or(0),
        })
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.writes.push((offset, value));
        match offset {
            SCHEDULING_DISABLE => {
                if value != 2 && self.disabled == 2 && self.refuse_remasks != 0 {
                    self.refuse_remasks -= 1;
                    return Err(NvStatus(0x1f));
                }
                self.disabled = value & 0x1fff;
            }
            PREEMPT => {
                assert_eq!(value.count_ones(), 1, "one runlist per write");
                if self.fail_preempt == Some(value) {
                    return Err(NvStatus(0x1f));
                }
                if value == 1 && self.running {
                    self.leaving = self.leaves_after;
                }
            }
            _ => panic!("write to {offset:#x}"),
        }
        Ok(())
    }
}

fn look(card: &mut Card, looks: u64) -> (Quiet, u32) {
    let (mut now, mut pauses) = (0u64, 0u32);
    let q = wait_quiet(
        card,
        looks - 1,
        || {
            now += 1;
            now - 1
        },
        |_| pauses += 1,
    );
    (q, pauses)
}

#[test]
fn the_pause_comes_before_the_preempt_and_the_engine_goes_quiet() {
    let mut card = Card::new(Some(2));
    let stopped = stop_runlists(&mut card, &mut None);
    assert!(stopped.pause.paused);
    assert_eq!((stopped.due, stopped.preempted), (0x1fff, 0x1fff));
    assert_eq!(card.writes[0], (SCHEDULING_DISABLE, 0x1fff));
    let preempts: Vec<_> = (0..13).rev().map(|rl| (PREEMPT, 1 << rl)).collect();
    assert_eq!(card.writes[1..], preempts);
    assert_eq!(
        look(&mut card, 3), // Idle on the last allowed read, exactly at end_ns.
        (
            Quiet {
                at_ns: Some(2),
                status: 0,
                looks: 3
            },
            2
        )
    );
}

#[test]
fn a_later_tick_writes_only_what_another_path_has_undone() {
    let mut card = Card::new(Some(0));
    let mut pending = None;
    stop_runlists(&mut card, &mut pending);
    assert!(look(&mut card, 5).0.at_ns.is_some());
    card.writes.clear();
    let s = stop_runlists(&mut card, &mut pending);
    assert_eq!((s.due, s.preempted), (0, 0));
    assert_eq!(card.writes, []);
    card.disabled &= !1;
    card.running = true;
    let s = stop_runlists(&mut card, &mut pending);
    assert_eq!((s.due, s.preempted), (1, 1));
    assert_eq!(card.writes, [(SCHEDULING_DISABLE, 0x1fff), (PREEMPT, 1)]);
    assert!(look(&mut card, 5).0.at_ns.is_some());
}

#[test]
fn the_first_call_preempts_also_what_was_paused_before() {
    let mut card = Card::new(Some(0));
    card.disabled = 0x1fff;
    let stopped = stop_runlists(&mut card, &mut None);
    assert_eq!(
        (stopped.pause.added, stopped.due, stopped.preempted),
        (Some(0), 0x1fff, 0x1fff)
    );
}

#[test]
fn work_that_does_not_leave_is_reported_busy_at_the_end_of_the_wait() {
    let mut card = Card::new(None);
    stop_runlists(&mut card, &mut None);
    assert_eq!(
        look(&mut card, 7),
        (
            Quiet {
                at_ns: None,
                status: 1,
                looks: 7
            },
            6
        )
    );
}

#[test]
fn pri_fault_or_bus_loss_ends_wait_quiet_at_once() {
    for (res, want) in [
        (Ok(0xbadf_0001), 0xbadf_0001),
        (Err(NvStatus(0x1f)), u32::MAX),
    ] {
        let mut card = Card::new(None);
        card.status_override = Some(res);
        assert_eq!(
            look(&mut card, 10),
            (
                Quiet {
                    at_ns: None,
                    status: want,
                    looks: 1
                },
                0
            )
        );
    }
}

#[test]
fn without_the_device_table_nothing_is_written() {
    let mut card = Card::new(Some(0));
    card.table_lost = true;
    let mut pending = None;
    let stopped = stop_runlists(&mut card, &mut pending);
    assert_eq!(pending, None);
    assert!(!stopped.pause.paused);
    assert_eq!((stopped.due, stopped.preempted), (0, 0));
    assert_eq!(card.writes, []);
}

#[test]
fn refused_preempt_keeps_due_separate_from_preempted() {
    let mut card = Card::new(Some(0));
    card.fail_preempt = Some(1);
    let mut pending = None;
    let stopped = stop_runlists(&mut card, &mut pending);
    assert_eq!((stopped.due, stopped.preempted), (0x1fff, 0x1ffe));
    assert_eq!(look(&mut card, 2).0.at_ns, None);
    card.fail_preempt = None;
    card.writes.clear();
    card.table_lost = true;
    assert_eq!(stop_runlists(&mut card, &mut pending).due, 0);
    assert_eq!(pending, Some(1));
    card.table_lost = false;
    let retry = stop_runlists(&mut card, &mut pending);
    assert_eq!((retry.due, retry.preempted), (1, 1));
    assert_eq!(card.writes, [(PREEMPT, 1)]);
    assert_eq!(look(&mut card, 1).0.at_ns, Some(0));
    assert_eq!(stop_runlists(&mut card, &mut pending).due, 0);
}

#[test]
fn failed_pause_read_preempts_all_known_runlists_even_on_a_later_tick() {
    let mut card = Card::new(None);
    card.disabled = u32::MAX;
    let stopped = stop_runlists(&mut card, &mut Some(0));
    assert_eq!(stopped.pause.added, None);
    assert_eq!((stopped.due, stopped.preempted), (0x1fff, 0x1fff));
}

#[test]
fn an_unconfirmed_release_retries_the_pause_and_refuses_to_open() {
    for (refusals, mask) in [(1, 0x1fff), (3, 2)] {
        let mut card = Card::new(None);
        card.disabled = 0x1fff;
        card.reject_release_readback = true;
        card.refuse_remasks = refusals;
        assert!(!release_runlists(&mut card, 2));
        assert_eq!(card.disabled, mask);

        // Even when all remasks failed, a later release must pause first.
        card.reject_release_readback = false;
        card.writes.clear();
        assert!(release_runlists(&mut card, 2));
        if mask == 2 {
            assert_eq!(
                card.writes,
                [(SCHEDULING_DISABLE, 0x1fff), (SCHEDULING_DISABLE, 2)]
            );
        }
        assert_eq!(card.disabled, 2);
    }
}
