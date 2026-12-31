//! Expected words: stock 580.178.04 `0x20809014` and `0x2080a079` run offline on a GM107 world.

extern crate std;

use super::*;

const INVALID_ARGUMENT: u32 = 0x1f;

/// A `0x20809014` request of `count` with these `(flags, domain, clock)` entries.
fn domains(count: u32, entries: &[(u32, u32, u32)]) -> [u8; 648] {
    let mut params = [0; 648];
    put(&mut params, 4, count);
    for (i, &(flags, domain, clock)) in entries.iter().enumerate() {
        put(&mut params, 8 + i * 20, flags);
        put(&mut params, 12 + i * 20, domain);
        put(&mut params, 20 + i * 20, clock);
    }
    params
}

#[test]
fn a_domain_gives_the_clock_asked() {
    for clock in [0, 1_234_567, u32::MAX] {
        let mut params = domains(2, &[(0x10f, 0x1000, clock), (0, 0x10, 7)]);
        let mut want = params;
        put(&mut want, 16, clock);
        put(&mut want, 36, 7);
        assert_eq!(clock_of_domain(&mut params), status::OK);
        assert_eq!(params, want);
    }
    // All 32 entries.
    let entries: [(u32, u32, u32); 32] = core::array::from_fn(|i| (0, 0x10, 1000 + i as u32));
    let mut params = domains(32, &entries);
    assert_eq!(clock_of_domain(&mut params), status::OK);
    assert_eq!((get(&params, 16), get(&params, 636)), (1000, 1031));
}

#[test]
fn a_bad_count_or_domain_refuses_the_whole_request() {
    for count in [0, 33, u32::MAX] {
        let mut params = domains(count, &[]);
        let want = params;
        assert_eq!(clock_of_domain(&mut params).0, INVALID_ARGUMENT);
        assert_eq!(params, want);
    }
    // Stock takes these single bits; 0x1 is ours, the graphics clock of `0x20809064`.
    let stock = [0x10, 0x40, 0x1000, 0x4000, 0x8000, 0x10000, 0x80000];
    let taken = (0..32)
        .map(|bit| 1u32 << bit)
        .chain([0, 3, 0x1010])
        .filter(|&d| clock_of_domain(&mut domains(1, &[(0, d, 5)])) == status::OK);
    assert!(taken.eq([0x1].into_iter().chain(stock)));
    // A bad second entry: the first one is not answered either.
    let mut params = domains(2, &[(0, 0x1000, 5000), (0, 0x2, 6)]);
    let want = params;
    assert_eq!(clock_of_domain(&mut params).0, INVALID_ARGUMENT);
    assert_eq!(params, want);
    assert_eq!(clock_of_domain(&mut [0; 647]), status::INVALID_PARAM_STRUCT);
}

/// The reply to a `0x2080a079` request for `ids`, in a buffer with old data.
fn limits(ids: &[u32]) -> std::vec::Vec<u8> {
    let mut params = std::vec![0xa5; 83972];
    put(&mut params, 0, ids.len() as u32);
    for (i, &id) in ids.iter().enumerate() {
        put(&mut params, 4 + i * 0x148, id);
    }
    assert_eq!(limits_status((1, 1_019_500), &mut params), status::OK);
    params
}

/// The words of entry `i`: at 4, 0xc, 0x10, 0x140, 0x144, and the byte at 0x13c.
fn entry(params: &[u8], i: usize) -> [u32; 6] {
    let at = 4 + i * 0x148;
    let mut words = [0x4, 0xc, 0x10, 0x140, 0x144, 0x13c].map(|o| get(params, at + o));
    words[5] &= 0xff;
    words
}

#[test]
fn the_two_limits_of_the_rated_clock_are_set_and_the_others_are_not() {
    let params = limits(&[0x2a, 0x3d, 0x36, 0x43, 0xff]);
    // Stock: virtual P-state 2; and 2039000 kHz of GPC2CLK (0x1000), here GPCCLK, the domain of
    // `0x20809064` without the clock tables.
    assert_eq!(entry(&params, 0), [3, 2, 2, 0, 2, 1]);
    assert_eq!(entry(&params, 1), [2, 1_019_500, 1, 1, 1_019_500, 1]);
    for i in 2..5 {
        assert_eq!(entry(&params, i), [0, 0, 0, 0, u32::MAX, 0]);
    }
    // With them: stock's words.
    let mut params = std::vec![0; 83972];
    put(&mut params, 0, 1);
    put(&mut params, 4, 0x3d);
    assert_eq!(limits_status((0x1000, 2_039_000), &mut params), status::OK);
    let stock = [2, 2_039_000, 0x1000, 0x1000, 2_039_000, 1];
    assert_eq!(entry(&params, 0), stock);
}

#[test]
fn an_id_stock_does_not_have_reads_as_unknown() {
    let ids: std::vec::Vec<u32> = (0..=0x101).chain([u32::MAX]).collect();
    let mut unknown = std::vec::Vec::new();
    for chunk in ids.chunks(128) {
        let params = limits(chunk);
        for (i, &id) in chunk.iter().enumerate() {
            if entry(&params, i)[0] == u32::MAX {
                // Stock, executed offline, writes only the type and leaves the old data.
                let at = 4 + i * 0x148;
                let mut want = [0xa5; 0x148];
                put(&mut want, 0, id);
                put(&mut want, 4, u32::MAX);
                assert_eq!(params[at..at + 0x148], want);
                unknown.push(id);
            }
        }
    }
    let ranges: [(u32, u32); 16] = [
        (0x09, 0x09),
        (0x0c, 0x0f),
        (0x12, 0x14),
        (0x17, 0x18),
        (0x21, 0x22),
        (0x24, 0x24),
        (0x28, 0x29),
        (0x2e, 0x2e),
        (0x30, 0x30),
        (0x32, 0x32),
        (0x34, 0x34),
        (0x3e, 0x3f),
        (0x50, 0x50),
        (0x64, 0x6e),
        (0xcd, 0xcf),
        (0xdb, 0xfe),
    ];
    let want = ranges.into_iter().flat_map(|(a, b)| a..=b);
    assert!(unknown.into_iter().eq(want.chain([0x100, 0x101, u32::MAX])));
}

#[test]
fn a_bad_limit_count_writes_nothing() {
    for (count, status) in [(0, status::OK), (0x100, status::INVALID_ARGUMENT)] {
        let mut params = std::vec![0; 83972];
        put(&mut params, 0, count);
        put(&mut params, 4, 0x3d);
        let want = params.clone();
        assert_eq!(limits_status((1, 1_019_500), &mut params), status);
        assert!(params == want);
    }
    assert_eq!(
        limits_status((1, 1_019_500), &mut [0; 83971]),
        status::INVALID_PARAM_STRUCT
    );
}
