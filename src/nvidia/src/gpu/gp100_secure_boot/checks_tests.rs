// SPDX-License-Identifier: LicenseRef-MITNC-1.1
extern crate std;
use super::{super::card::Card, *};
use std::{vec, vec::Vec};

const DEVICE_TABLE: u32 = 0x2_2700;

#[test]
fn both_regions_are_read_and_the_index_is_put_back() {
    let mut card = Card::new();
    card.regions = [0x3fe_1000, 0x3fe_1e00, 0x0fff_ff00, 0];
    card.set(WPR_INFO, 1);
    let bounds = regions(&mut card).unwrap();
    let expected = [(0x3_fe10_0000, 0x3_fe1e_0000), (0xf_ffff_0000, 0)];
    assert_eq!(bounds, expected);
    assert_eq!(bounds.map(protects), [true, false]);
    assert_eq!(card.get(WPR_INFO), 1);
    // One block of 128 KiB, and registers that were never written.
    assert!(protects((0x2_0000, 0x2_0000)));
    assert!(!protects((0, 0)));
}

#[test]
fn a_fault_word_is_no_bound() {
    for bound in 0..4 {
        let mut card = Card::new();
        card.regions[bound] = 0xbadf_1100;
        card.set(WPR_INFO, 1);
        assert_eq!(regions(&mut card), Err(Error::Fault), "{bound}");
        assert_eq!(card.get(WPR_INFO), 1);
    }
}

#[test]
fn a_fault_word_is_no_engine() {
    // In place of the copy engine's runlist, which is busy.
    let mut card = Card::new();
    card.set(DEVICE_TABLE + 4, 0xbadf_1100);
    card.set(0x2294, 1);
    assert_eq!(devices(&mut card), Err(Error::Fault));
    assert_eq!(check_idle(&mut card), Err(Error::Fault));
    assert!(card.writes.is_empty());
}

#[test]
fn the_device_table_names_graphics_and_the_runlists() {
    let table = |change: fn(&mut Card)| {
        let mut card = Card::new();
        change(&mut card);
        let found = devices(&mut card);
        assert!(card.writes.is_empty());
        found
    };
    let expected = Devices {
        graphics: 1 << 12,
        runlists: 0b101,
    };
    assert_eq!(table(|_| {}), Ok(expected));
    // No graphics engine, one without a reset bit, and a table that ends inside an entry.
    let absent = Err(Error::Absent);
    assert_eq!(table(|card| card.set(DEVICE_TABLE + 20, 7)), absent);
    let without_reset = |card: &mut Card| card.set(DEVICE_TABLE + 16, 0x8000_0012);
    assert_eq!(table(without_reset), absent);
    assert_eq!(
        table(|card| card.set(DEVICE_TABLE + 252, 1 << 31 | 1)),
        absent
    );
}

#[test]
fn a_card_in_use_is_refused() {
    let check = |register, value| {
        let mut card = Card::new();
        card.set(register, value);
        let checked = check_idle(&mut card);
        assert!(card.writes.is_empty());
        let notes: Vec<u32> = card.note_values(note::BUSY_RUNLIST);
        (checked, notes)
    };
    // Entries or a pending update, on the graphics and on the copy runlist.
    for (register, value) in [(0x2284, 1), (0x2284, 0x0010_0000), (0x2294, 0x0300_0002)] {
        let refused = (Err(Error::Busy), vec![value]);
        assert_eq!(check(register, value), refused, "{register:#x}");
    }
    // BAR1, then its USERD window.
    for (register, value) in [(0x1704, 0x8001_0000), (0x2254, 0x1000_ff00)] {
        let refused = (Err(Error::Busy), vec![]);
        assert_eq!(check(register, value), refused, "{register:#x}");
    }
    for register in [0x1704, 0x2254, 0x2284] {
        assert_eq!(check(register, 0xbadf_1100).0, Err(Error::Fault));
    }
    // An idle runlist with other bits, one that no engine has, and addresses without the enable.
    for (register, value) in [
        (0x2284, 0x0300_0000),
        (0x228c, 5),
        (0x1704, 0x0001_0000),
        (0x2254, 0x0000_ff00),
    ] {
        assert_eq!(check(register, value), (Ok(()), vec![]));
    }
}
