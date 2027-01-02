// SPDX-License-Identifier: LicenseRef-MITNC-1.1
//! Static index for the global fallback control lookup. Class-specific lookup
//! still takes precedence. Derive the index from the actual METHODS array.
use super::control_table::{ControlMethod, METHODS};

const N: usize = METHODS.len();
// Keep at most 2/3 load. Zero is empty; each occupied slot is a method index + 1.
const SLOTS: usize = (N + N / 2 + 1).next_power_of_two();
const MASK: usize = SLOTS - 1;

const fn bucket(cmd: u32) -> usize {
    // Mix the command's class and method bits before reducing to a bucket.
    let x = (cmd ^ (cmd >> 16)).wrapping_mul(0x7feb_352d);
    let x = (x ^ (x >> 15)).wrapping_mul(0x846c_a68b);
    ((x ^ (x >> 16)) as usize) & MASK
}

const fn index_by_id() -> [u16; SLOTS] {
    assert!(N <= u16::MAX as usize);
    let mut slots = [0u16; SLOTS];
    let mut i = 0;
    while i < N {
        let id = METHODS[i].id;
        let mut pos = bucket(id);
        loop {
            let entry = slots[pos];
            if entry == 0 {
                slots[pos] = (i + 1) as u16;
                break;
            }
            // Keep the first entry in METHODS order for duplicate IDs.
            if METHODS[entry as usize - 1].id == id {
                break;
            }
            pos = (pos + 1) & MASK;
        }
        i += 1;
    }
    slots
}

static BY_ID: [u16; SLOTS] = index_by_id();

/// Global first-match fallback, with no runtime allocation.
#[inline]
pub(super) fn first_by_id(cmd: u32) -> Option<&'static ControlMethod> {
    // Preserve the cheapest early-hit path of the old linear search.
    // Keep the first eight entries on a predictable, compact loop.
    let mut i = 0;
    while i < N.min(8) {
        let method = &METHODS[i];
        if method.id == cmd {
            return Some(method);
        }
        i += 1;
    }
    let mut pos = bucket(cmd);
    // The immutable table is never full, so an absent key always finds an empty slot.
    loop {
        let entry = BY_ID[pos];
        if entry == 0 {
            return None;
        }
        let method = &METHODS[usize::from(entry) - 1];
        if method.id == cmd {
            return Some(method);
        }
        pos = (pos + 1) & MASK;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_by_id_matches_linear_first_entry_for_all_methods() {
        const {
            assert!(
                N > 8,
                "METHODS should exercise both fast-path and hash-table entries"
            );
        }
        for (idx, method) in METHODS.iter().enumerate() {
            let linear_first = METHODS
                .iter()
                .find(|entry| entry.id == method.id)
                .expect("method must appear in METHODS");
            let indexed = first_by_id(method.id).expect("indexed lookup must find method");
            assert!(
                core::ptr::eq(indexed, linear_first),
                "first_by_id({:#x}) at index {} did not return the first matching METHODS entry",
                method.id,
                idx
            );
        }
        for &slot in BY_ID.iter() {
            if slot != 0 {
                let idx = usize::from(slot) - 1;
                assert!(idx < N);
                let id = METHODS[idx].id;
                let first_idx = METHODS.iter().position(|m| m.id == id).unwrap();
                assert_eq!(idx, first_idx);
            }
        }
    }

    #[test]
    fn table_has_spare_capacity_and_absent_keys_including_collisions_return_none() {
        // The open-addressing table must retain empty slots so absent probes always terminate.
        let occupied = BY_ID.iter().filter(|&&slot| slot != 0).count();
        assert!(occupied > 0 && occupied < SLOTS);
        assert!(SLOTS.is_power_of_two());
        assert_eq!(MASK, SLOTS - 1);

        // Absent sentinel keys return None.
        for absent in [0u32, u32::MAX, 0xdead_beef, 0x7fff_ffff] {
            if !METHODS.iter().any(|m| m.id == absent) {
                assert!(first_by_id(absent).is_none());
            }
        }

        // Probe synthetic absent keys that hash into occupied buckets (exercising linear probe miss).
        let target_bucket = bucket(METHODS[N - 1].id);
        let mut checked_collision = 0usize;
        for candidate in 0x9000_0000u32..0x9002_0000u32 {
            if bucket(candidate) == target_bucket && !METHODS.iter().any(|m| m.id == candidate) {
                assert!(first_by_id(candidate).is_none());
                checked_collision += 1;
                if checked_collision >= 4 {
                    break;
                }
            }
        }
        assert!(checked_collision >= 1);
    }
}
