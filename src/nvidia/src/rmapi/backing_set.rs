//! A set of video memory backings of one GPU, a hash table in memory that the caller allocates ahead: a walk over
//! everything that refers to video memory passes over what it has seen, in one step and without an allocation.

/// Offset, bytes and scatter ID of a backing: what `memory::backing_shares_resource` compares. Zero bytes: a free slot.
pub type Entry = [u64; 3];

/// The entries to allocate for `backings` of them. Half stay free, so a search is short.
pub const fn entries(backings: usize) -> Option<usize> {
    backings.checked_mul(2)
}

/// The set, empty at first.
pub struct BackingSet<'a> {
    slots: &'a mut [Entry],
    /// How many more backings there is room for.
    room: usize,
}

impl<'a> BackingSet<'a> {
    pub fn new(slots: &'a mut [Entry]) -> Self {
        super::page_set::clear(slots.as_flattened_mut());
        let room = slots.len() / 2;
        Self { slots, room }
    }

    /// Adds a backing. Whether it is new; `None` when it is and there is no room for it.
    pub fn insert(&mut self, offset: u64, bytes: u64, scatter_id: u32) -> Option<bool> {
        let scatter_id = u64::from(scatter_id);
        let mixed = (offset ^ bytes.rotate_left(24) ^ scatter_id.rotate_left(48))
            .wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let start = (mixed >> 32) as usize % self.slots.len().max(1);
        let (before, after) = self.slots.split_at_mut_checked(start)?;
        for slot in after.iter_mut().chain(before) {
            // word by word: a comparison of arrays can be a call of `bcmp`
            if slot[0] == offset && slot[1] == bytes && slot[2] == scatter_id {
                return Some(false);
            }
            if slot[1] == 0 {
                self.room = self.room.checked_sub(1)?;
                *slot = [offset, bytes, scatter_id];
                return Some(true);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use std::vec;

    #[test]
    fn a_backing_is_new_once() {
        let mut slots = vec![[7; 3]; entries(1000).unwrap()];
        let mut set = BackingSet::new(&mut slots);
        // they differ in one of the three each
        let backings = |i: u64| {
            [
                (i << 12, 0x1000, 0),
                (0, 0x2000 + (i << 12), 0),
                (0, 0x1000, 1 + i as u32),
                (i << 12, 0x1000, 0x1000),
            ]
        };
        for new in [true, false, false] {
            for i in 0..250 {
                for (offset, bytes, scatter_id) in backings(i) {
                    assert_eq!(set.insert(offset, bytes, scatter_id), Some(new));
                }
            }
        }
        // no room for another; those in the set are still found
        assert_eq!(set.insert(0, 1, 0), None);
        assert_eq!(set.insert(0, 0x1000, 0), Some(false));
        // the same memory for another walk
        assert_eq!(BackingSet::new(&mut slots).insert(0, 0x1000, 0), Some(true));
        assert_eq!(BackingSet::new(&mut []).insert(0, 0x1000, 0), None);
    }
}
