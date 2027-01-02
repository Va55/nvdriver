// SPDX-License-Identifier: MIT
extern crate std;

use super::*;
use std::{cell::RefCell, collections::BTreeMap, rc::Rc, vec, vec::Vec};

/// The boot requests: NDIV 36 in the fixed mode. The upper bits are a stand-in: `find` keeps
/// whatever it reads there and puts it back.
const GPC_BOOT: u32 = 0x0020_024c;
const XBAR_BOOT: u32 = 0x0020_024c;
const SYS_BOOT: u32 = 0x0020_024c;
const RAIL_WORDS: [u32; 4] = [0x0000_00a0, 0x0000_0050, 0x0000_00a0, 0x0000_0048];

const GPC: u32 = REQUESTS[0];
const XBAR: u32 = REQUESTS[1];
const SYS: u32 = REQUESTS[2];

struct Card {
    words: BTreeMap<u32, u32>,
    writes: Vec<(u32, u32)>,
    /// This register drops its writes.
    stuck: Option<u32>,
    /// Writes of this multiplier to this register fail and do not land.
    write_fault: Option<(u32, u16)>,
    /// The write of this multiplier to this register lands, and the next read of it fails.
    break_after_write: Option<(u32, u16)>,
    /// This register's next read fails.
    unread: Option<u32>,
    /// Writes and delays in the order they happen: `Some((register, word))` or `None` for a delay.
    events: Rc<RefCell<Vec<Option<(u32, u32)>>>>,
}

impl Card {
    fn new() -> Self {
        let mut words = BTreeMap::new();
        words.insert(BOOT_0, 0x1340_00a1);
        words.insert(PCI_ID, TESLA_P4);
        words.insert(GPC, GPC_BOOT);
        words.insert(XBAR, XBAR_BOOT);
        words.insert(SYS, SYS_BOOT);
        for (register, word) in RAIL.into_iter().zip(RAIL_WORDS) {
            words.insert(register, word);
        }
        Self {
            words,
            writes: vec![],
            stuck: None,
            write_fault: None,
            break_after_write: None,
            unread: None,
            events: Rc::default(),
        }
    }

    fn multipliers(&self) -> [u16; 3] {
        REQUESTS.map(|request| ndiv(self.words[&request]))
    }

    fn at_boot(&self) -> bool {
        [GPC_BOOT, XBAR_BOOT, SYS_BOOT] == REQUESTS.map(|request| self.words[&request])
    }
}

impl RegisterIo for Card {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        if self.unread == Some(offset) {
            self.unread = None;
            return Err(NvStatus(0x51));
        }
        Ok(self.words[&offset])
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        assert!(
            REQUESTS.contains(&offset),
            "{offset:#x} is not a clock request"
        );
        self.writes.push((offset, value));
        self.events.borrow_mut().push(Some((offset, value)));
        if self.write_fault == Some((offset, ndiv(value))) {
            return Err(NvStatus(0x52));
        }
        if self.stuck != Some(offset) {
            self.words.insert(offset, value);
        }
        if self.break_after_write == Some((offset, ndiv(value))) {
            self.break_after_write = None;
            self.unread = Some(offset);
        }
        Ok(())
    }
}

fn nap(_: u32) {}

fn load(wanted: u16) -> Sample {
    Sample {
        celsius: Some(50),
        busy: true,
        wanted,
        idle_after: None,
    }
}

fn raised(card: &mut Card, wanted: u16) -> OpenLoop {
    let mut clocks = OpenLoop::find(card).unwrap();
    clocks.settle(card, load(wanted), nap).unwrap();
    clocks
}

#[test]
fn the_decode_follows_the_405_over_32_step_of_nafll_clock() {
    use crate::gpu::nafll_clock::decode_nafll_khz;
    // The boot multiplier is the P8 clock (911000 kHz 2x, 455.5 MHz 1x) within one step, and the
    // ceiling is the VBIOS's boost virtual P-state (2227000 kHz 2x, 1113.5 MHz).
    assert_eq!(decode_nafll_khz(0x1340_00a1, GPC_BOOT), Some(455_625));
    assert_eq!(
        decode_nafll_khz(0x1340_00a1, u32::from(MAX_NDIV) << 4),
        Some(1_113_750)
    );
}

#[test]
fn find_writes_nothing_and_keeps_the_words_it_found() {
    let mut card = Card::new();
    let clocks = OpenLoop::find(&mut card).unwrap();
    assert!(card.writes.is_empty());
    assert_eq!(clocks.ndiv(), BOOT_NDIV);
    assert_eq!(clocks.rail(), RAIL_WORDS);
    assert!(!clocks.halted());
}

#[test]
fn another_chip_or_board_or_a_moved_clock_is_refused() {
    let mut card = Card::new();
    card.words.insert(BOOT_0, 0x1320_00a1);
    assert_eq!(OpenLoop::find(&mut card), Err(Error::Chip(0x1320_00a1)));
    let mut card = Card::new();
    card.words.insert(BOOT_0, 0xbadf_1100);
    assert_eq!(OpenLoop::find(&mut card), Err(Error::Chip(0xbadf_1100)));
    // A GTX 1080 is a GP104 too.
    let mut card = Card::new();
    card.words.insert(PCI_ID, 0x1b80_10de);
    assert_eq!(OpenLoop::find(&mut card), Err(Error::Board(0x1b80_10de)));
    for request in REQUESTS {
        // Left elevated by an earlier driver.
        let mut card = Card::new();
        card.words.insert(request, 0x0020_058c);
        assert_eq!(
            OpenLoop::find(&mut card),
            Err(Error::Request(request, 0x0020_058c))
        );
        // Not in the fixed mode: something else drives the loop.
        let mut card = Card::new();
        card.words.insert(request, 0x0020_0245);
        assert_eq!(
            OpenLoop::find(&mut card),
            Err(Error::Request(request, 0x0020_0245))
        );
        let mut card = Card::new();
        card.words.insert(request, 0xbadf_5040);
        assert_eq!(
            OpenLoop::find(&mut card),
            Err(Error::Request(request, 0xbadf_5040))
        );
        assert!(card.writes.is_empty());
    }
    for register in RAIL {
        let mut card = Card::new();
        card.words.insert(register, u32::MAX);
        assert_eq!(
            OpenLoop::find(&mut card),
            Err(Error::Rail(register, u32::MAX))
        );
    }
    let mut card = Card::new();
    card.unread = Some(XBAR);
    assert_eq!(
        OpenLoop::find(&mut card),
        Err(Error::Register(NvStatus(0x51)))
    );
}

#[test]
fn a_load_gets_the_wanted_clock_and_the_followers_keep_their_share() {
    let mut card = Card::new();
    let clocks = raised(&mut card, 80);
    assert_eq!(clocks.ndiv(), 80);
    // 97 % and 90 % of the core, rounded down.
    assert_eq!(card.multipliers(), [80, 77, 72]);
    let mut card = Card::new();
    raised(&mut card, MAX_NDIV);
    assert_eq!(card.multipliers(), [88, 85, 79]);
    // Only the multiplier changes.
    assert_eq!(card.words[&GPC] & !NDIV, GPC_BOOT & !NDIV);
}

#[test]
fn the_wanted_clock_is_limited_to_the_ceiling_and_the_boot_clock() {
    let mut card = Card::new();
    let clocks = raised(&mut card, 500);
    assert_eq!(clocks.ndiv(), MAX_NDIV);
    let mut card = Card::new();
    let clocks = raised(&mut card, 0);
    assert_eq!(clocks.ndiv(), BOOT_NDIV);
    assert!(card.writes.is_empty());
}

#[test]
fn no_move_is_longer_than_a_step_and_the_core_clock_is_last_up_and_first_down() {
    let mut card = Card::new();
    let mut clocks = raised(&mut card, MAX_NDIV);
    let up = card.writes.clone();
    card.writes.clear();
    clocks.stop(&mut card, nap).unwrap();
    let down = card.writes.clone();
    for (writes, start) in [(up, [BOOT_NDIV; 3]), (down, [88, 85, 79])] {
        assert!(!writes.is_empty());
        let mut last = start;
        for (n, &(request, word)) in writes.iter().enumerate() {
            let index = REQUESTS.iter().position(|&r| r == request).unwrap();
            let diff = ndiv(word).abs_diff(last[index]);
            assert!(diff <= STEP, "write {n} of {request:#x}: {diff}");
            last[index] = ndiv(word);
            // After every write the followers are at least at their share of the core: they rise
            // before it and fall after it.
            for follower in 1..3 {
                let share = (u32::from(last[0]) * CLOCKS[follower].percent / 100) as u16;
                assert!(
                    last[follower] >= share.max(BOOT_NDIV),
                    "write {n}: {last:?}"
                );
            }
        }
    }
    assert!(card.at_boot());
}

#[test]
fn every_move_is_followed_by_the_settle_time() {
    let mut card = Card::new();
    let mut clocks = OpenLoop::find(&mut card).unwrap();
    let events = card.events.clone();
    let log = events.clone();
    clocks
        .settle(&mut card, load(MAX_NDIV), |us| {
            assert_eq!(us, SETTLE_US);
            log.borrow_mut().push(None);
        })
        .unwrap();
    // 36 to 88 in 13 moves, each followed by one settle delay before the next move starts. A
    // follower whose share did not change is not written (SYS stays at 36 while 90 % of the
    // core is not above it), so a move has one to three writes, and always the core's.
    let events = events.borrow();
    assert_eq!(events.last(), Some(&None));
    let moves: Vec<&[Option<(u32, u32)>]> = events.split(Option::is_none).collect();
    // `split` gives an empty tail after the last delay.
    assert_eq!(moves.len(), 14);
    assert!(moves[13].is_empty());
    for (n, writes) in moves[..13].iter().enumerate() {
        assert!((1..=3).contains(&writes.len()), "move {n}: {writes:?}");
        assert_eq!(writes.last().unwrap().unwrap().0, GPC, "move {n}");
    }
}

#[test]
fn a_hot_card_goes_back_until_it_is_cool() {
    let mut card = Card::new();
    let mut clocks = raised(&mut card, 80);
    let at = |celsius| Sample {
        celsius,
        ..load(80)
    };
    clocks.settle(&mut card, at(Some(80)), nap).unwrap();
    assert!(card.at_boot());
    // Below the hot limit but not cool: it stays down.
    clocks.settle(&mut card, at(Some(75)), nap).unwrap();
    assert!(card.at_boot());
    clocks.settle(&mut card, at(Some(70)), nap).unwrap();
    assert_eq!(card.multipliers(), [80, 77, 72]);
    // A card that has not been hot since it was cool may be warm.
    clocks.settle(&mut card, at(Some(79)), nap).unwrap();
    assert_eq!(clocks.ndiv(), 80);
    // No temperature counts as hot.
    clocks.settle(&mut card, at(None), nap).unwrap();
    assert!(card.at_boot());
    assert!(!clocks.halted());
}

#[test]
fn an_idle_card_goes_back_and_the_first_load_raises_it_again() {
    let mut card = Card::new();
    let mut clocks = OpenLoop::find(&mut card).unwrap();
    let idle = Sample {
        busy: false,
        idle_after: Some(3),
        ..load(80)
    };
    let busy = Sample { busy: true, ..idle };
    // No load since the start: nothing moves.
    clocks.settle(&mut card, idle, nap).unwrap();
    assert!(card.writes.is_empty());
    clocks.settle(&mut card, busy, nap).unwrap();
    assert_eq!(clocks.ndiv(), 80);
    clocks.settle(&mut card, idle, nap).unwrap();
    clocks.settle(&mut card, idle, nap).unwrap();
    assert_eq!(clocks.ndiv(), 80);
    clocks.settle(&mut card, idle, nap).unwrap();
    assert!(card.at_boot());
    clocks.settle(&mut card, busy, nap).unwrap();
    assert_eq!(clocks.ndiv(), 80);
    // Without an idle limit the clock stays up.
    let mut card = Card::new();
    let mut clocks = raised(&mut card, 80);
    for _ in 0..100 {
        clocks
            .settle(
                &mut card,
                Sample {
                    busy: false,
                    ..load(80)
                },
                nap,
            )
            .unwrap();
    }
    assert_eq!(clocks.ndiv(), 80);
}

#[test]
fn a_lower_wanted_clock_lowers_the_clocks() {
    let mut card = Card::new();
    let mut clocks = raised(&mut card, 80);
    clocks.settle(&mut card, load(50), nap).unwrap();
    assert_eq!(card.multipliers(), [50, 48, 45]);
    clocks.settle(&mut card, load(0), nap).unwrap();
    assert!(card.at_boot());
}

#[test]
fn a_rail_that_moved_puts_the_clocks_back_and_stops_them() {
    for register in RAIL {
        let mut card = Card::new();
        let mut clocks = raised(&mut card, 80);
        card.words.insert(register, 0x0000_0060);
        assert_eq!(
            clocks.settle(&mut card, load(80), nap),
            Err(Error::Rail(register, 0x0000_0060))
        );
        assert!(card.at_boot());
        assert!(clocks.halted());
        // Nothing raises them again, also when the rail is back.
        card.words.insert(
            register,
            RAIL_WORDS[RAIL.iter().position(|&r| r == register).unwrap()],
        );
        card.writes.clear();
        assert_eq!(clocks.settle(&mut card, load(80), nap), Err(Error::Halted));
        assert!(card.writes.is_empty());
    }
}

#[test]
fn a_foreign_word_is_left_alone_and_the_others_go_back() {
    for (index, request) in REQUESTS.into_iter().enumerate() {
        let mut card = Card::new();
        let mut clocks = raised(&mut card, 80);
        card.words.insert(request, 0x0020_064c);
        card.writes.clear();
        assert_eq!(
            clocks.settle(&mut card, load(80), nap),
            Err(Error::Request(request, 0x0020_064c))
        );
        assert!(clocks.halted());
        assert!(!card.writes.iter().any(|&(r, _)| r == request));
        assert_eq!(card.words[&request], 0x0020_064c);
        for (other, r) in REQUESTS.into_iter().enumerate() {
            if other != index {
                assert_eq!(card.words[&r], [GPC_BOOT, XBAR_BOOT, SYS_BOOT][other]);
            }
        }
        assert_eq!(
            clocks.stop(&mut card, nap),
            Err(Error::Request(request, 0x0020_064c))
        );
    }
}

#[test]
fn a_write_that_does_not_land_stops_the_clocks_at_the_vbios_words() {
    let mut card = Card::new();
    card.stuck = Some(XBAR);
    let mut clocks = OpenLoop::find(&mut card).unwrap();
    assert_eq!(
        clocks.settle(&mut card, load(80), nap),
        Err(Error::Request(XBAR, XBAR_BOOT))
    );
    assert!(clocks.halted());
    assert!(card.at_boot());
}

#[test]
fn a_failed_write_is_an_error_and_the_rest_go_back() {
    let mut card = Card::new();
    card.write_fault = Some((GPC, 48));
    let mut clocks = OpenLoop::find(&mut card).unwrap();
    assert_eq!(
        clocks.settle(&mut card, load(80), nap),
        Err(Error::Register(NvStatus(0x52)))
    );
    assert!(card.at_boot());
}

#[test]
fn a_write_whose_readback_failed_is_taken_as_landed_and_put_back() {
    let mut card = Card::new();
    let mut clocks = OpenLoop::find(&mut card).unwrap();
    card.break_after_write = Some((GPC, 40));
    assert_eq!(
        clocks.settle(&mut card, load(80), nap),
        Err(Error::Register(NvStatus(0x51)))
    );
    assert!(clocks.halted());
    // The core held the attempted word, which is this driver's, and it went back.
    assert!(card.at_boot());
}

#[test]
fn stop_puts_back_the_exact_words_it_found() {
    let mut card = Card::new();
    card.words.insert(GPC, 0x1a20_024c);
    card.words.insert(SYS, 0x0030_024f);
    let (gpc, xbar, sys) = (card.words[&GPC], card.words[&XBAR], card.words[&SYS]);
    let mut clocks = raised(&mut card, MAX_NDIV);
    assert_eq!(card.multipliers(), [88, 85, 79]);
    clocks.stop(&mut card, nap).unwrap();
    assert_eq!(
        (card.words[&GPC], card.words[&XBAR], card.words[&SYS]),
        (gpc, xbar, sys)
    );
    // After a stop nothing rises.
    card.writes.clear();
    assert_eq!(clocks.settle(&mut card, load(80), nap), Err(Error::Halted));
    assert!(card.writes.is_empty());
    // A second stop has nothing to write.
    clocks.stop(&mut card, nap).unwrap();
    assert!(card.writes.is_empty());
}

#[test]
fn stop_after_a_failed_stepped_descent_writes_the_vbios_words_at_once() {
    let mut card = Card::new();
    let mut clocks = raised(&mut card, 80);
    // The first step down of the core fails; the direct restore still writes the boot word.
    card.write_fault = Some((GPC, 76));
    clocks.stop(&mut card, nap).unwrap();
    assert!(card.at_boot());
}

#[test]
fn stop_reports_a_clock_that_cannot_be_put_back() {
    let mut card = Card::new();
    let mut clocks = raised(&mut card, 80);
    card.stuck = Some(SYS);
    assert_eq!(
        clocks.stop(&mut card, nap),
        Err(Error::Request(SYS, card.words[&SYS]))
    );
    // The others are back, and the clock is not reported as restored.
    assert_eq!(card.words[&GPC], GPC_BOOT);
    assert_eq!(card.words[&XBAR], XBAR_BOOT);
    assert!(!clocks.restored());
}

#[test]
fn a_foreign_word_at_boot_is_not_restored() {
    let mut card = Card::new();
    let mut clocks = OpenLoop::find(&mut card).unwrap();
    // XBAR was never raised and still holds its VBIOS multiplier, but a foreign word was written.
    card.words.insert(XBAR, 0x0020_064c);
    assert_eq!(
        clocks.stop(&mut card, nap),
        Err(Error::Request(XBAR, 0x0020_064c))
    );
    assert!(!clocks.restored());
    assert_eq!(card.words[&XBAR], 0x0020_064c);
}

#[test]
fn a_descent_never_raises_a_follower_that_sits_at_its_boot_word() {
    let mut card = Card::new();
    let mut clocks = OpenLoop::find(&mut card).unwrap();
    // The core clock is raised and the followers are at their VBIOS words.
    card.words
        .insert(GPC, (GPC_BOOT & !NDIV) | (u32::from(MAX_NDIV) << 4));
    clocks.held[0] = card.words[&GPC];
    card.writes.clear();
    clocks.stop(&mut card, nap).unwrap();
    for &(request, word) in &card.writes {
        if request != GPC {
            assert!(
                ndiv(word) <= BOOT_NDIV,
                "{request:#x} raised to {word:#x} on the way down"
            );
        }
    }
    assert!(card.at_boot());
    assert!(clocks.restored());
}

#[test]
fn a_steady_clock_still_checks_every_request() {
    let mut card = Card::new();
    let mut clocks = raised(&mut card, 80);
    card.writes.clear();
    clocks.settle(&mut card, load(80), nap).unwrap();
    assert!(card.writes.is_empty());
    card.words.insert(SYS, SYS_BOOT);
    assert_eq!(
        clocks.settle(&mut card, load(80), nap),
        Err(Error::Request(SYS, SYS_BOOT))
    );
    assert!(card.at_boot());
}

#[test]
fn a_follower_below_the_core_keeps_its_boot_word_as_a_floor() {
    let mut card = Card::new();
    card.words.insert(SYS, 0x0020_01ec);
    let mut clocks = raised(&mut card, 40);
    // 90 % of 40 is 36, above SYS's 30.
    assert_eq!(card.multipliers(), [40, 38, 36]);
    clocks.settle(&mut card, load(0), nap).unwrap();
    assert_eq!(card.words[&SYS], 0x0020_01ec);
    assert_eq!(card.multipliers(), [36, 36, 30]);
    // An XBAR or SYS above the core's boot multiplier was left raised, and is refused.
    for request in [XBAR, SYS] {
        let mut card = Card::new();
        card.words.insert(request, 0x0020_025c);
        assert_eq!(
            OpenLoop::find(&mut card),
            Err(Error::Request(request, 0x0020_025c))
        );
    }
}

#[test]
fn an_incomplete_rollback_is_retried_at_every_sample_and_never_raises() {
    let mut card = Card::new();
    let mut clocks = raised(&mut card, 80);
    card.words.insert(RAIL[1], 0x0000_0060);
    card.stuck = Some(SYS);
    assert_eq!(
        clocks.settle(&mut card, load(80), nap),
        Err(Error::Rail(RAIL[1], 0x0000_0060))
    );
    assert_eq!(card.multipliers(), [36, 36, 72]);
    assert!(clocks.halted());
    assert!(!clocks.restored());
    // Still stuck: tried again, still not back.
    let hot = Sample {
        celsius: Some(90),
        ..load(80)
    };
    assert_eq!(
        clocks.settle(&mut card, hot, nap),
        Err(Error::Request(SYS, card.words[&SYS]))
    );
    assert!(!clocks.restored());
    // SYS takes writes again: the next sample puts it back, and nothing rises.
    card.stuck = None;
    assert_eq!(clocks.settle(&mut card, load(80), nap), Err(Error::Halted));
    assert!(card.at_boot());
    assert!(clocks.restored());
    card.writes.clear();
    assert_eq!(clocks.settle(&mut card, load(80), nap), Err(Error::Halted));
    assert!(card.writes.is_empty());
}

#[test]
fn a_retry_after_ignored_restore_writes_never_raises_a_clock() {
    let mut card = Card::new();
    let mut clocks = raised(&mut card, 80);
    // The core ignores its writes: the restore leaves it at 80.
    card.stuck = Some(GPC);
    assert!(clocks.stop(&mut card, nap).is_err());
    assert_eq!(card.multipliers()[0], 80);
    // The core takes writes again; a hot sample retries the restore.
    card.stuck = None;
    card.writes.clear();
    let hot = Sample {
        celsius: Some(90),
        ..load(80)
    };
    assert_eq!(clocks.settle(&mut card, hot, nap), Err(Error::Halted));
    assert!(card.at_boot());
    // Every retry write lowers its request: none raises a clock, not only the final words.
    let mut seen = [80, BOOT_NDIV, BOOT_NDIV];
    assert!(!card.writes.is_empty());
    for &(request, word) in &card.writes {
        let index = REQUESTS.iter().position(|&r| r == request).unwrap();
        assert!(
            ndiv(word) <= seen[index],
            "{request:#x} raised to {word:#x}"
        );
        seen[index] = ndiv(word);
    }
}

#[test]
fn a_boot_write_with_a_failed_readback_is_adopted_and_never_raised_over() {
    let mut card = Card::new();
    let mut clocks = raised(&mut card, 80);
    // The first step down of the core fails, so the restore writes the boot word directly and
    // the word lands, but its readback fails.
    card.write_fault = Some((GPC, 76));
    card.break_after_write = Some((GPC, BOOT_NDIV));
    assert!(clocks.stop(&mut card, nap).is_err());
    assert_eq!(ndiv(card.words[&GPC]), BOOT_NDIV);
    assert_eq!(clocks.ndiv(), 80);
    // The retry adopts the boot word the core holds and writes nothing above it.
    card.write_fault = None;
    card.writes.clear();
    let hot = Sample {
        celsius: Some(90),
        ..load(80)
    };
    assert_eq!(clocks.settle(&mut card, hot, nap), Err(Error::Halted));
    assert!(card.writes.is_empty());
    assert!(card.at_boot());
    assert!(clocks.restored());
}

/// The core word of a card that the VBIOS leaves at NDIV 35 (the same stand-in upper bits).
const GPC_BOOT_LOW: u32 = 0x0020_023c;

#[test]
fn a_core_that_boots_at_ndiv_35_is_raised_and_put_back_to_35() {
    let mut card = Card::new();
    card.words.insert(GPC, GPC_BOOT_LOW);
    let mut clocks = OpenLoop::find(&mut card).unwrap();
    assert_eq!(clocks.ndiv(), BOOT_NDIV_LOW);
    assert!(card.writes.is_empty());
    // A raise.
    clocks.settle(&mut card, load(80), nap).unwrap();
    assert_eq!(card.multipliers(), [80, 77, 72]);
    // A hot descent stops at the boot multiplier 35: no write goes above it.
    let hot = Sample {
        celsius: Some(90),
        ..load(80)
    };
    clocks.settle(&mut card, hot, nap).unwrap();
    assert_eq!(card.multipliers(), [35, 36, 36]);
    assert_eq!(card.words[&GPC], GPC_BOOT_LOW);
    // Raised again when cool, then an idle descent to 35.
    clocks.settle(&mut card, load(80), nap).unwrap();
    assert_eq!(clocks.ndiv(), 80);
    let idle = Sample {
        busy: false,
        idle_after: Some(3),
        ..load(80)
    };
    for _ in 0..3 {
        clocks.settle(&mut card, idle, nap).unwrap();
    }
    assert_eq!(card.multipliers(), [35, 36, 36]);
    // A wanted clock at the boot multiplier writes nothing.
    card.writes.clear();
    clocks.settle(&mut card, load(35), nap).unwrap();
    assert!(card.writes.is_empty());
    // Stop puts the words found back, and every write on the way down stays at or below the last.
    clocks.settle(&mut card, load(80), nap).unwrap();
    card.writes.clear();
    clocks.stop(&mut card, nap).unwrap();
    assert_eq!(card.words[&GPC], GPC_BOOT_LOW);
    assert_eq!(card.multipliers(), [35, 36, 36]);
    let mut seen = [80, 77, 72];
    for &(request, word) in &card.writes {
        let index = REQUESTS.iter().position(|&r| r == request).unwrap();
        assert!(
            ndiv(word) <= seen[index],
            "{request:#x} raised to {word:#x}"
        );
        seen[index] = ndiv(word);
    }
    assert!(clocks.restored());
}

#[test]
fn a_restore_that_fails_every_stop_is_finished_by_a_later_resume() {
    let mut card = Card::new();
    let mut clocks = raised(&mut card, 80);
    card.stuck = Some(GPC);
    for _ in 0..5 {
        assert!(clocks.stop(&mut card, nap).is_err());
    }
    assert!(!clocks.restored());
    assert_eq!(card.multipliers(), [80, 36, 36]);
    let retained = clocks.retained();
    assert_eq!(retained.boot, [GPC_BOOT, XBAR_BOOT, SYS_BOOT]);
    // The worker and its controller are gone (only `retained` is kept). The fault clears, and
    // somebody else writes XBAR.
    card.stuck = None;
    card.words.insert(XBAR, 0x0020_064c);
    card.writes.clear();
    // A fresh start would refuse the raised core.
    assert_eq!(
        OpenLoop::find(&mut card),
        Err(Error::Request(GPC, card.words[&GPC]))
    );
    let mut clocks = OpenLoop::resume(&mut card, retained).unwrap();
    // (The old controller is shadowed here: nothing of it is used after `retained`.)
    assert!(clocks.halted());
    assert_eq!(
        clocks.stop(&mut card, nap),
        Err(Error::Request(XBAR, 0x0020_064c))
    );
    assert_eq!(card.words[&GPC], GPC_BOOT);
    assert_eq!(card.words[&XBAR], 0x0020_064c);
    assert!(!card.writes.iter().any(|&(r, _)| r == XBAR));
    // Nothing raises a resumed controller.
    assert_eq!(clocks.settle(&mut card, load(80), nap).ok(), None);
    assert_eq!(card.multipliers()[0], BOOT_NDIV);
    card.words.insert(XBAR, XBAR_BOOT);
    clocks.stop(&mut card, nap).unwrap();
    assert!(clocks.restored());
    assert!(card.at_boot());
}

#[test]
fn a_resumed_restore_that_fails_part_way_keeps_its_updated_record() {
    let mut card = Card::new();
    let mut clocks = raised(&mut card, 80);
    card.stuck = Some(GPC);
    for _ in 0..5 {
        assert!(clocks.stop(&mut card, nap).is_err());
    }
    let first = clocks.retained();
    assert_eq!(ndiv(first.held[0]), 80);
    // At the next start the fault clears, the first descent write lands with a failed readback,
    // and the direct restore of the boot word fails too.
    card.stuck = None;
    card.break_after_write = Some((GPC, 80 - STEP));
    card.write_fault = Some((GPC, BOOT_NDIV));
    let mut resumed = OpenLoop::resume(&mut card, first).unwrap();
    assert!(resumed.stop(&mut card, nap).is_err());
    assert_eq!(card.multipliers(), [80 - STEP, 36, 36]);
    // What the runtime start keeps when this stop fails (`retain_p4_clock(clock.retained())`).
    let updated = resumed.retained();
    assert_eq!(ndiv(updated.held[0]), 80 - STEP);
    // That controller is gone, and the fault clears.
    card.write_fault = None;
    card.writes.clear();
    // The first record would take 76 for a word of somebody else and leave the core raised.
    let mut stale = OpenLoop::resume(&mut card, first).unwrap();
    assert_eq!(
        stale.stop(&mut card, nap),
        Err(Error::Request(GPC, card.words[&GPC]))
    );
    assert!(card.writes.is_empty());
    // The updated record finishes it, and no write on the way raises a clock.
    let mut clocks = OpenLoop::resume(&mut card, updated).unwrap();
    clocks.stop(&mut card, nap).unwrap();
    assert!(clocks.restored());
    assert!(card.at_boot());
    assert!(card
        .writes
        .iter()
        .all(|&(r, w)| r != GPC || ndiv(w) <= 80 - STEP));
    assert!(card
        .writes
        .iter()
        .all(|&(r, w)| r == GPC || ndiv(w) <= BOOT_NDIV));
}

#[test]
fn a_resume_keeps_the_floor_of_a_core_that_booted_at_ndiv_35() {
    let mut card = Card::new();
    let gpc_35 = GPC_BOOT & !NDIV | u32::from(BOOT_NDIV_LOW) << 4;
    card.words.insert(GPC, gpc_35);
    let mut clocks = raised(&mut card, 80);
    card.stuck = Some(GPC);
    assert!(clocks.stop(&mut card, nap).is_err());
    let retained = clocks.retained();
    card.stuck = None;
    let mut clocks = OpenLoop::resume(&mut card, retained).unwrap();
    clocks.stop(&mut card, nap).unwrap();
    assert_eq!(card.words[&GPC], gpc_35);
    assert_eq!(card.words[&XBAR], XBAR_BOOT);
    assert_eq!(card.words[&SYS], SYS_BOOT);
    // Every write on the way back lowered a clock or kept it.
    assert!(clocks.restored());
}
