//! One copy of the VBIOS words that the readers of an activation share.
//!
//! Each VBIOS reader of `nvml_ctrl` takes a function that reads one 32-bit word, and most of them
//! search the BIT directory again. Without a copy each of those words is a BAR0 read. [`PromCopy`]
//! stands between the readers and BAR0: it keeps each PROM word after the first good read. It never
//! reads a word that no reader asked for.

use super::nvml_ctrl::{PROM_BASE, PROM_BYTES};
use crate::gpu::bar0_poll::is_pri_fault_word;
use core::cell::Cell;

const WORDS: usize = PROM_BYTES as usize / 4;
/// One bit for each word that the copy holds.
const HELD_BYTES: usize = WORDS / 8;

/// The words of the PROM window that were read, over a zeroed buffer of the caller.
#[derive(Clone, Copy)]
pub struct PromCopy<'a> {
    words: &'a [Cell<u8>],
    held: &'a [Cell<u8>],
}

impl<'a> PromCopy<'a> {
    /// Size of the buffer that [`Self::new`] takes.
    pub const BYTES: usize = PROM_BYTES as usize + HELD_BYTES;

    /// An empty copy over `buffer`, which must be zeroed. `None` when its size is not
    /// [`Self::BYTES`].
    pub fn new(buffer: &'a mut [u8]) -> Option<Self> {
        if buffer.len() != Self::BYTES {
            return None;
        }
        let (words, held) = Cell::from_mut(buffer)
            .as_slice_of_cells()
            .split_at_checked(PROM_BYTES as usize)?;
        Some(Self { words, held })
    }

    /// The word at BAR0 address `address`: from the copy, or else from `read`, which is asked again
    /// after a failed read. A word that looks like a register error is given back and not kept, so
    /// that each reader sees the state of the GPU itself, as without a copy. An address that is not
    /// an aligned PROM word goes to `read`.
    pub fn read(&self, address: u64, read: impl FnOnce(u64) -> Option<u32>) -> Option<u32> {
        let index = match address.checked_sub(PROM_BASE) {
            Some(at) if at < u64::from(PROM_BYTES) && at & 3 == 0 => at as usize / 4,
            _ => return read(address),
        };
        let (Some(held), Some([a, b, c, d])) = (
            self.held.get(index / 8),
            self.words.get(index * 4..index * 4 + 4),
        ) else {
            return read(address);
        };
        let bit = 1u8 << (index % 8);
        if held.get() & bit != 0 {
            let half =
                |low: &Cell<u8>, high: &Cell<u8>| u32::from(low.get()) | u32::from(high.get()) << 8;
            return Some(half(a, b) | half(c, d) << 16);
        }
        let value = read(address)?;
        if !is_pri_fault_word(value) {
            a.set(value as u8);
            b.set((value >> 8) as u8);
            c.set((value >> 16) as u8);
            d.set((value >> 24) as u8);
            held.set(held.get() | bit);
        }
        Some(value)
    }
}

#[cfg(test)]
#[path = "prom_copy_tests.rs"]
mod tests;
