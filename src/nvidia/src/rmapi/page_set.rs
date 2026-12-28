//! A set of the 4 KiB pages of an address range, one bit each, in words that the caller allocates ahead: however the
//! pages lie, the set needs no more memory later.

/// Bytes of a page.
pub const PAGE: u64 = 0x1000;

/// The words for the pages of a range of `bytes`.
pub const fn words(bytes: u64) -> u64 {
    bytes.div_ceil(PAGE).div_ceil(64)
}

/// Takes all pages out. [`super::backing_set`] empties its slots with it too.
pub fn clear(set: &mut [u64]) {
    for word in set {
        // opaque, as in `insert`
        *word = core::hint::black_box(0);
    }
}

/// Adds the pages `first..=last`. False when they are not all in the range.
#[must_use]
pub fn insert(set: &mut [u64], first: u64, last: u64) -> bool {
    if first > last || last / 64 >= set.len() as u64 {
        return false;
    }
    for w in first / 64..=last / 64 {
        let mut mask = u64::MAX;
        if w == first / 64 {
            mask &= u64::MAX << (first % 64);
        }
        if w == last / 64 {
            mask &= u64::MAX >> (63 - last % 64);
        }
        // opaque: a loop that stores the same word is a call of `memset` to the compiler
        set[w as usize] |= core::hint::black_box(mask);
    }
    true
}

/// How many pages the set has.
pub fn count(set: &[u64]) -> u64 {
    set.iter().map(|w| u64::from(w.count_ones())).sum()
}

/// The first page at or after `from` that is in the set (`member`), or that is not.
fn next(set: &[u64], from: u64, member: bool) -> Option<u64> {
    let mut mask = u64::MAX << (from % 64);
    for w in from / 64..set.len() as u64 {
        let mut bits = set[w as usize];
        if !member {
            bits = !bits;
        }
        bits &= mask;
        if bits != 0 {
            return Some(w * 64 + u64::from(bits.trailing_zeros()));
        }
        mask = u64::MAX;
    }
    None
}

/// The first and last page of the first run of pages of the set at or after `from`.
pub fn next_run(set: &[u64], from: u64) -> Option<(u64, u64)> {
    let first = next(set, from, true)?;
    let end = next(set, first, false).unwrap_or(set.len() as u64 * 64);
    Some((first, end - 1))
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use std::{vec, vec::Vec};

    fn runs(set: &[u64]) -> Vec<(u64, u64)> {
        let mut from = 0;
        core::iter::from_fn(|| {
            let run = next_run(set, from)?;
            from = run.1 + 1;
            Some(run)
        })
        .collect()
    }

    #[test]
    fn runs_come_back_as_they_were_added() {
        assert_eq!([0, 1, 64 * PAGE, 64 * PAGE + 1].map(words), [0, 1, 1, 2]);
        let mut set = vec![0u64; 4];
        assert!(runs(&set).is_empty());
        let added = [(0, 0), (2, 63), (65, 130), (192, 255)];
        for (first, last) in added {
            assert!(insert(&mut set, first, last));
        }
        assert_eq!(runs(&set), added);
        assert_eq!(count(&set), 1 + 62 + 66 + 64);
        // pages between two runs, and pages that are in the set already
        assert!(insert(&mut set, 1, 1) && insert(&mut set, 60, 64));
        assert_eq!(runs(&set), [(0, 130), (192, 255)]);
        assert_eq!(next_run(&set, 100), Some((100, 130)));
        assert_eq!(next_run(&set, 256), None);
        assert!(!insert(&mut set, 255, 256) && !insert(&mut set, 3, 2));
        assert_eq!(count(&set), 131 + 64, "a refused run adds nothing");
        clear(&mut set);
        assert_eq!((count(&set), next_run(&set, 0)), (0, None));
    }
}
