use super::*;
extern crate std;
use std::{cell::RefCell, vec, vec::Vec};

fn at(offset: u64) -> u64 {
    PROM_BASE + offset
}

#[test]
fn a_good_word_is_read_once() {
    let mut buffer = vec![0u8; PromCopy::BYTES];
    let copy = PromCopy::new(&mut buffer).unwrap();
    let asked = RefCell::new(Vec::new());
    let read = |address: u64| {
        asked.borrow_mut().push(address);
        Some(0x1234_0000 | (address as u32 & 0xffff))
    };
    // First, last and two neighbours, whose words are different. Zero is a word like any other.
    let last = u64::from(PROM_BYTES) - 4;
    for _ in 0..3 {
        assert_eq!(copy.read(at(0), read), Some(0x1234_0000));
        assert_eq!(copy.read(at(0x20), read), Some(0x1234_0020));
        assert_eq!(copy.read(at(0x24), read), Some(0x1234_0024));
        assert_eq!(copy.read(at(last), read), Some(0x1234_fffc));
    }
    assert_eq!(*asked.borrow(), [at(0), at(0x20), at(0x24), at(last)]);
    assert_eq!(copy.read(at(0x40), |_| Some(0)), Some(0));
    assert_eq!(copy.read(at(0x40), |_| panic!("held")), Some(0));
    // A second handle is the same copy.
    let other = copy;
    assert_eq!(other.read(at(0x20), |_| panic!("held")), Some(0x1234_0020));
}

#[test]
fn a_failed_or_error_word_is_not_kept() {
    let mut buffer = vec![0u8; PromCopy::BYTES];
    let copy = PromCopy::new(&mut buffer).unwrap();
    assert_eq!(copy.read(at(8), |_| None), None);
    for error in [u32::MAX, 0xbadf_1100, 0xbad0_0200] {
        assert_eq!(copy.read(at(8), |_| Some(error)), Some(error));
    }
    assert_eq!(copy.read(at(8), |_| Some(0x55aa)), Some(0x55aa));
    assert_eq!(copy.read(at(8), |_| None), Some(0x55aa));
}

#[test]
fn other_addresses_are_always_read() {
    let mut buffer = vec![0u8; PromCopy::BYTES];
    let copy = PromCopy::new(&mut buffer).unwrap();
    for address in [
        0,
        0x2_1c1c,
        at(0) - 4,
        at(u64::from(PROM_BYTES)),
        at(2),
        u64::MAX,
    ] {
        for value in [1, 2] {
            assert_eq!(
                copy.read(address, |a| (a == address).then_some(value)),
                Some(value)
            );
        }
    }
}

#[test]
fn a_buffer_of_another_size_is_refused() {
    assert!(PromCopy::new(&mut vec![0u8; PromCopy::BYTES - 1]).is_none());
    assert!(PromCopy::new(&mut vec![0u8; PromCopy::BYTES + 1]).is_none());
}
