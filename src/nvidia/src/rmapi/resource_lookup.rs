// SPDX-License-Identifier: LicenseRef-MITNC-1.1
//! Static index for the resource descriptor lookup by external class.
//! Derive the index from the actual RESOURCES array.
use crate::resources::{ResourceDescriptor, RESOURCES};

const N: usize = RESOURCES.len();
// Keep at most 2/3 load. Zero is empty; each occupied slot is a descriptor index + 1.
const SLOTS: usize = (N + N / 2 + 1).next_power_of_two();
const MASK: usize = SLOTS - 1;

const fn bucket(class: u32) -> usize {
    let x = class.wrapping_mul(0x7feb_352d);
    let x = (x ^ (x >> 15)).wrapping_mul(0x846c_a68b);
    ((x ^ (x >> 16)) as usize) & MASK
}

const fn index_by_class() -> [u16; SLOTS] {
    assert!(N <= u16::MAX as usize);
    let mut slots = [0u16; SLOTS];
    let mut i = 0;
    while i < N {
        let class = RESOURCES[i].class;
        let mut pos = bucket(class);
        loop {
            let entry = slots[pos];
            if entry == 0 {
                slots[pos] = (i + 1) as u16;
                break;
            }
            // Keep the first entry in RESOURCES order for duplicate classes.
            if RESOURCES[entry as usize - 1].class == class {
                break;
            }
            pos = (pos + 1) & MASK;
        }
        i += 1;
    }
    slots
}

static BY_CLASS: [u16; SLOTS] = index_by_class();

/// First descriptor of `class` in RESOURCES order, with no runtime allocation. This is the only lookup
/// implementation: `resources::lookup` (generated) and `abi::resource_in` both call it.
#[inline]
pub(crate) fn first_by_class(class: u32) -> Option<&'static ResourceDescriptor> {
    // Keep the old linear search's cost for the first two entries (the root client first).
    let mut i = 0;
    while i < N.min(2) {
        let desc = &RESOURCES[i];
        if desc.class == class {
            return Some(desc);
        }
        i += 1;
    }
    let mut pos = bucket(class);
    // The immutable table is never full, so an absent key always finds an empty slot.
    loop {
        let entry = BY_CLASS[pos];
        if entry == 0 {
            return None;
        }
        let desc = &RESOURCES[usize::from(entry) - 1];
        if desc.class == class {
            return Some(desc);
        }
        pos = (pos + 1) & MASK;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_by_class_matches_linear_first_entry_for_all_resources() {
        const {
            assert!(
                N > 2,
                "RESOURCES should exercise both fast-path and hash-table entries"
            );
        }
        for (idx, desc) in RESOURCES.iter().enumerate() {
            let linear_first = RESOURCES
                .iter()
                .find(|entry| entry.class == desc.class)
                .expect("descriptor must appear in RESOURCES");
            let indexed = first_by_class(desc.class).expect("indexed lookup must find descriptor");
            assert!(
                core::ptr::eq(indexed, linear_first),
                "first_by_class({:#x}) at index {} did not return the first matching RESOURCES entry",
                desc.class,
                idx
            );
        }
        for &slot in BY_CLASS.iter() {
            if slot != 0 {
                let idx = usize::from(slot) - 1;
                assert!(idx < N);
                let class = RESOURCES[idx].class;
                let first_idx = RESOURCES.iter().position(|r| r.class == class).unwrap();
                assert_eq!(idx, first_idx);
            }
        }
    }

    #[test]
    fn table_has_spare_capacity_and_absent_classes_return_none() {
        let occupied = BY_CLASS.iter().filter(|&&slot| slot != 0).count();
        assert!(occupied > 0 && occupied < SLOTS);
        assert!(SLOTS.is_power_of_two());
        assert_eq!(MASK, SLOTS - 1);

        for absent in [u32::MAX, 0xdead_beef, 0x7fff_ffff, 0x0001_0000] {
            if !RESOURCES.iter().any(|r| r.class == absent) {
                assert!(first_by_class(absent).is_none());
            }
        }

        // Every class up to 0x1_0000 (the upper half of a control command) gives the linear answer.
        for class in 0..=0x1_0000u32 {
            let linear = RESOURCES.iter().find(|r| r.class == class);
            let indexed = first_by_class(class);
            assert_eq!(
                linear.map(|r| r as *const _),
                indexed.map(|r| r as *const _),
                "{class:#x}"
            );
        }
    }
}
